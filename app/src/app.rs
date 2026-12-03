//! The Mirrovex window: toolbar, live picture (GPU-rotated, smooth scaling), key overlay,
//! settings and log panels, and all input-to-touch handling.

use std::{
    sync::{atomic::Ordering, mpsc},
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorGrab, Event, FontId, Key, Mesh, Modifiers, Pos2, Rect,
    RichText, Sense, Stroke, TextureHandle, TextureOptions, Vec2, ViewportCommand,
};
use mv_device::{Button, DeviceEvent, DeviceIo};
use mv_keymap::{Engine, Profile};
use mv_touch::{Contact, Orientation, TouchState, ViewPoint};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc as tmpsc;

use crate::{decoder, editor, logbuf};

/// While a finger is held, re-send the report at least this often.
const HOLD_RESEND: Duration = Duration::from_millis(16);
/// Throttle pure move-only HID updates to at most ~250 Hz while sending presses/releases at once.
const MOVE_MIN_INTERVAL: Duration = Duration::from_millis(4);
const BUNDLED_PROFILE: &str = include_str!("../../profiles/freefire.json");
const SETTINGS_KEY: &str = "mirrovex.settings";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Quality {
    Fast,
    Low,
    Medium,
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DeviceKind {
    #[default]
    Iphone,
    Android,
}

impl Quality {
    fn max_height(self) -> Option<u32> {
        match self {
            Quality::Fast => Some(960),
            Quality::Low => Some(1280),
            Quality::Medium => Some(1920),
            Quality::Native => None,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Quality::Fast => "Nhanh (960): ít trễ nhất",
            Quality::Low => "Thấp (1280): máy yếu",
            Quality::Medium => "Vừa (1920)",
            Quality::Native => "Gốc: nét nhất",
        }
    }
}

fn default_one() -> f32 {
    1.0
}

fn default_hw_decode() -> bool {
    cfg!(target_os = "macos")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Bumped when a default changes in a way old saved settings must not keep.
    /// Missing in old saves defaults to 0 (field default, not the struct default).
    #[serde(default)]
    pub version: u32,
    pub camera_scale: f32,
    #[serde(default = "default_one")]
    pub camera_y_scale: f32,
    pub invert_x: bool,
    pub invert_y: bool,
    pub quality: Quality,
    #[serde(default = "default_hw_decode")]
    pub hw_decode: bool,
    pub device: DeviceKind,
    pub overlay: bool,
    /// `None` = bundled Free Fire profile.
    pub profile_path: Option<String>,
}

const SETTINGS_VERSION: u32 = 3;

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            camera_scale: 1.0,
            camera_y_scale: 1.0,
            invert_x: false,
            invert_y: false,
            quality: if cfg!(windows) { Quality::Fast } else { Quality::Medium },
            hw_decode: default_hw_decode(),
            device: DeviceKind::Iphone,
            overlay: true,
            profile_path: None,
        }
    }
}

impl Settings {
    /// v1 shipped with both camera axes inverted by default - wrong; drop that.
    /// v3 defaults Windows to Fast + CPU decode to avoid D3D11VA PCIe readback latency.
    fn migrate(mut self) -> Self {
        if self.version < 2 {
            self.invert_x = false;
            self.invert_y = false;
        }
        if self.version < 3 && cfg!(windows) {
            self.hw_decode = false;
            self.quality = Quality::Fast;
        }
        self.version = SETTINGS_VERSION;
        self
    }
}

pub struct MirrovexApp {
    logs: logbuf::LogLines,
    settings: Settings,
    /// Error that stops the app from working (ffmpeg missing); shown instead of the picture.
    fatal: Option<String>,

    // backend
    events: Option<mpsc::Receiver<DeviceEvent>>,
    touch_tx: Option<tmpsc::UnboundedSender<Vec<Contact>>>,
    button_tx: Option<tmpsc::UnboundedSender<Button>>,
    frames: Option<decoder::SharedFrame>,
    decode_ms: Option<decoder::SharedLatencyMs>,
    _decoder: Option<decoder::Decoder>,
    quality_running: Quality,
    hw_decode_running: bool,
    device_running: DeviceKind,

    // device state
    ready: bool,
    status: String,
    status_is_error: bool,
    orientation: Orientation,
    touches: TouchState,
    last_sent: Instant,

    // picture
    texture: Option<TextureHandle>,
    native_size: [usize; 2],
    video_rect: Option<Rect>,
    fps_count: u32,
    fps: u32,
    fps_t: Instant,

    // input
    mouse_down: bool,
    engine: Engine,
    profile_error: Option<String>,
    game_mode: bool,
    game_mode_at: Instant,
    prev_mods: Modifiers,

    // panels
    show_settings: bool,
    show_log: bool,
    /// Keymap editor open (picture clicks edit the layout instead of touching the phone).
    editor: Option<editor::Editor>,
}

fn load_profile(path: Option<&str>) -> Result<Profile, String> {
    match path {
        Some(p) => {
            let json = std::fs::read_to_string(p).map_err(|e| format!("Không đọc được {p}: {e}"))?;
            Profile::from_json(&json).map_err(|e| format!("{p}: {e}"))
        }
        None => Profile::from_json(BUNDLED_PROFILE),
    }
}

/// Map egui key to profile key name (`Num1` to `1`, `Backtick` to `Backquote`, letters unchanged).
pub(crate) fn key_name(k: Key) -> String {
    let s = format!("{k:?}");
    match s.as_str() {
        "Backtick" => "Backquote".into(),
        _ => s.strip_prefix("Num").map(str::to_string).unwrap_or(s),
    }
}

impl MirrovexApp {
    pub fn new(cc: &eframe::CreationContext<'_>, logs: logbuf::LogLines) -> Self {
        let settings: Settings =
            cc.storage.and_then(|s| eframe::get_value::<Settings>(s, SETTINGS_KEY)).map(Settings::migrate).unwrap_or_default();
        let (profile, profile_error) = match load_profile(settings.profile_path.as_deref()) {
            Ok(p) => (p, None),
            Err(e) => {
                log::warn!("{e} - dùng profile Free Fire mặc định");
                (load_profile(None).expect("bundled profile"), Some(e))
            }
        };
        let mut app = Self {
            logs,
            quality_running: settings.quality,
            hw_decode_running: settings.hw_decode,
            device_running: settings.device,
            settings,
            fatal: None,
            events: None,
            touch_tx: None,
            button_tx: None,
            frames: None,
            decode_ms: None,
            _decoder: None,
            ready: false,
            status: "Đang khởi động…".into(),
            status_is_error: false,
            orientation: Orientation::Portrait,
            touches: TouchState::new(),
            last_sent: Instant::now(),
            texture: None,
            native_size: [0, 0],
            video_rect: None,
            fps_count: 0,
            fps: 0,
            fps_t: Instant::now(),
            mouse_down: false,
            engine: Engine::new(profile),
            profile_error,
            game_mode: false,
            game_mode_at: Instant::now(),
            prev_mods: Modifiers::NONE,
            show_settings: false,
            show_log: false,
            editor: None,
        };
        app.apply_camera_tuning();
        app.start_backend(&cc.egui_ctx);
        app
    }

    fn apply_camera_tuning(&mut self) {
        let sx = self.settings.camera_scale;
        let sy = sx * self.settings.camera_y_scale;
        self.engine.set_camera_tuning_xy(sx, sy, [self.settings.invert_x, self.settings.invert_y]);
    }

    fn start_backend(&mut self, ctx: &egui::Context) {
        if let Err(e) = decoder::check_ffmpeg() {
            self.fatal = Some(e.to_string());
            return;
        }
        self.fatal = None;
        let (video_tx, video_rx) = mpsc::sync_channel::<Vec<u8>>(4);
        let (touch_tx, touch_rx) = tmpsc::unbounded_channel::<Vec<Contact>>();
        let (event_tx, event_rx) = mpsc::channel::<DeviceEvent>();
        let (button_tx, button_rx) = tmpsc::unbounded_channel::<Button>();
        let codec = match self.settings.device { DeviceKind::Iphone => decoder::Codec::Hevc, DeviceKind::Android => decoder::Codec::H264 };
        match decoder::spawn(
            video_rx,
            self.settings.quality.max_height(),
            codec,
            self.settings.hw_decode,
            ctx.clone(),
        ) {
            Ok((d, frames, latency_ms)) => {
                self._decoder = Some(d);
                self.frames = Some(frames);
                self.decode_ms = Some(latency_ms);
            }
            Err(e) => {
                self.fatal = Some(format!("Không chạy được ffmpeg: {e:#}"));
                return;
            }
        }
        self.quality_running = self.settings.quality;
        self.hw_decode_running = self.settings.hw_decode;
        self.device_running = self.settings.device;
        let io = DeviceIo { video: video_tx, touches: touch_rx, buttons: button_rx, events: event_tx };
        let repaint = ctx.clone();
        let _ = thread::Builder::new().name("device".into()).spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio");
            match codec {
                decoder::Codec::Hevc => rt.block_on(mv_device::run(io)),
                decoder::Codec::H264 => crate::android::run(io),
            }
            repaint.request_repaint();
        });
        self.events = Some(event_rx);
        self.touch_tx = Some(touch_tx);
        self.button_tx = Some(button_tx);
    }

    fn restart_backend(&mut self, ctx: &egui::Context) {
        self.set_game_mode(ctx, false);
        self.lift_all();
        self.events = None;
        self.touch_tx = None;
        self.button_tx = None;
        self._decoder = None;
        self.frames = None;
        self.decode_ms = None;
        self.texture = None;
        self.ready = false;
        self.status_is_error = false;
        self.native_size = [0, 0];
        self.video_rect = None;
        self.orientation = Orientation::Portrait;
        self.touches = TouchState::new();
        self.status = "Đang tìm điện thoại...".into();
        self.start_backend(ctx);
    }

    // ---------------------------------------------------------------- device + touches

    fn handle_device_events(&mut self) {
        let Some(rx) = &self.events else { return };
        let evs: Vec<_> = rx.try_iter().collect();
        for ev in evs {
            match ev {
                DeviceEvent::Status(s) => {
                    self.status = translate_status(&s);
                    self.status_is_error = false;
                }
                DeviceEvent::Ready { udid } => {
                    self.ready = true;
                    self.status_is_error = false;
                    let name = match self.device_running { DeviceKind::Iphone => "iPhone", DeviceKind::Android => "Android" };
                    self.status = format!("Đã kết nối {name} {}", &udid[..udid.len().min(8)]);
                }
                DeviceEvent::Rotation(deg) => {
                    let o = Orientation::from_degrees(deg);
                    log::info!("orientation -> {o:?} (device {deg}°)");
                    self.set_orientation(o);
                    continue;
                }
                DeviceEvent::Error(e) | DeviceEvent::Disconnected(e) => {
                    self.engine.release_all(&mut self.touches);
                    self.ready = false;
                    self.touches = TouchState::new();
                    self.mouse_down = false;
                    self.status = format!("{}: đang thử lại…", translate_status(&e));
                    self.status_is_error = true;
                }
            }
            log::info!("device: {}", self.status);
        }
    }

    fn set_orientation(&mut self, o: Orientation) {
        if o == self.orientation {
            return;
        }
        self.lift_all();
        self.orientation = o;
        self.engine.set_orientation(o, &mut self.touches);
        self.update_aspect();
    }

    fn update_aspect(&mut self) {
        let (w, h) = self.view_size();
        if w > 0.0 && h > 0.0 {
            self.engine.set_aspect(w / h);
        }
    }

    fn lift_all(&mut self) {
        self.engine.release_all(&mut self.touches);
        self.mouse_down = false;
        self.flush_touches();
    }

    /// Send the touch state if urgent (press/release), dirty and past the move interval,
    /// or held past the keep-alive interval.
    fn flush_touches(&mut self) {
        let Some(tx) = &self.touch_tx else { return };
        if !self.ready {
            return;
        }
        let elapsed = self.last_sent.elapsed();
        let send = self.touches.is_urgent()
            || (self.touches.is_dirty() && elapsed >= MOVE_MIN_INTERVAL)
            || (self.touches.active_count() > 0 && elapsed >= HOLD_RESEND);
        if send {
            let _ = tx.send(self.touches.frame());
            self.last_sent = Instant::now();
        }
    }

    /// The phone's Home button (a real hardware-button event: works in full-screen games where
    /// the swipe-up gesture is blocked, and in any orientation).
    fn home_swipe(&self) {
        if let Some(tx) = &self.button_tx {
            let _ = tx.send(Button::Home);
        }
    }

    // ---------------------------------------------------------------- game mode

    fn set_game_mode(&mut self, ctx: &egui::Context, on: bool) {
        if on == self.game_mode {
            return;
        }
        self.lift_all();
        self.game_mode = on;
        self.game_mode_at = Instant::now();
        // Windows cannot lock the cursor in place; confining it still delivers raw motion.
        // Hide before grabbing on entry (and ungrab before showing on exit) so Windows clips to the
        // center pixel immediately.
        let grab = if !on {
            CursorGrab::None
        } else if cfg!(target_os = "macos") {
            CursorGrab::Locked
        } else {
            CursorGrab::Confined
        };
        if on {
            ctx.send_viewport_cmd(ViewportCommand::CursorVisible(false));
            ctx.send_viewport_cmd(ViewportCommand::CursorGrab(grab));
        } else {
            ctx.send_viewport_cmd(ViewportCommand::CursorGrab(grab));
            ctx.send_viewport_cmd(ViewportCommand::CursorVisible(true));
        }
        ctx.send_viewport_cmd(ViewportCommand::IMEAllowed(!on));
        log::info!("game mode {}", if on { "ON" } else { "off" });
    }

    fn game_key(&mut self, name: &str, pressed: bool) {
        if !self.ready {
            return;
        }
        let used = self.engine.key(name, pressed, Instant::now(), &mut self.touches);
        if pressed {
            log::debug!("game key {name}{}", if used { "" } else { " (not mapped)" });
        }
        self.flush_touches();
    }

    // ---------------------------------------------------------------- picture

    /// Size of the picture as the player sees it (rotated), in native pixels.
    fn view_size(&self) -> (f32, f32) {
        let [w, h] = self.native_size;
        if self.orientation.is_landscape() { (h as f32, w as f32) } else { (w as f32, h as f32) }
    }

    fn poll_frame(&mut self, ctx: &egui::Context) {
        let Some(frames) = &self.frames else { return };
        let Some(frame) = frames.lock().unwrap().take() else { return };
        let size = frame.image.size;
        match &mut self.texture {
            Some(t) => t.set(frame.image, TextureOptions::LINEAR),
            None => self.texture = Some(ctx.load_texture("iphone", frame.image, TextureOptions::LINEAR)),
        }
        if size != self.native_size {
            self.native_size = size;
            self.update_aspect();
        }
        self.fps_count += 1;
        if self.fps_t.elapsed() >= Duration::from_secs(1) {
            self.fps = self.fps_count;
            self.fps_count = 0;
            self.fps_t = Instant::now();
        }
    }

    fn view_point(&self, pos: Pos2, clamp: bool) -> Option<ViewPoint> {
        let r = self.video_rect?;
        let (u, v) = ((pos.x - r.min.x) / r.width(), (pos.y - r.min.y) / r.height());
        if !clamp && !((0.0..=1.0).contains(&u) && (0.0..=1.0).contains(&v)) {
            return None;
        }
        Some(ViewPoint::new(u, v))
    }

    /// Mouse = finger 0 outside game mode. Raw events, so a press and release in one frame
    /// still become a tap; consecutive moves collapse into a single HID update.
    fn mouse_touch(&mut self, ctx: &egui::Context) {
        if !self.ready || self.game_mode || self.editor.is_some() {
            return;
        }
        let events = ctx.input(|i| i.events.clone());
        let mut moved = false;
        for ev in events {
            match ev {
                Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: true, .. } => {
                    // Only on the picture itself, not on a panel or window above it.
                    let on_picture = ctx.layer_id_at(pos).is_none_or(|l| l.order == egui::Order::Background);
                    if let (true, Some(p)) = (on_picture, self.view_point(pos, false)) {
                        let d = self.orientation.view_to_device(p);
                        log::debug!("touch down ({:.3},{:.3}) -> ({},{})", p.u, p.v, d.x, d.y);
                        let _ = self.touches.set(0, d);
                        self.mouse_down = true;
                        moved = false;
                        self.flush_touches();
                    }
                }
                Event::PointerMoved(pos) if self.mouse_down => {
                    if let Some(p) = self.view_point(pos, true) {
                        let _ = self.touches.set(0, self.orientation.view_to_device(p));
                        moved = true;
                    }
                }
                Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed: false, .. }
                    if self.mouse_down =>
                {
                    if let Some(p) = self.view_point(pos, true) {
                        let _ = self.touches.set(0, self.orientation.view_to_device(p));
                    }
                    let _ = self.touches.release(0);
                    self.mouse_down = false;
                    moved = false;
                    self.flush_touches();
                }
                Event::PointerGone if self.mouse_down => {
                    let _ = self.touches.release(0);
                    self.mouse_down = false;
                    moved = false;
                    self.flush_touches();
                }
                _ => {}
            }
        }
        if moved {
            self.flush_touches();
        }
    }

    fn shortcuts(&mut self, ctx: &egui::Context) {
        if self.game_mode || self.editor.is_some() || ctx.wants_keyboard_input() {
            return;
        }
        let toggle = self.engine.toggle_key().to_string();
        let (f1, game, r, h) = ctx.input(|i| {
            let game = i.events.iter().any(|e| matches!(e, Event::Key { key, pressed: true, repeat: false, physical_key, .. } if key_name(physical_key.unwrap_or(*key)) == toggle));
            (i.key_pressed(Key::F1), game, i.key_pressed(Key::R), i.key_pressed(Key::H))
        });
        if f1 {
            self.settings.overlay = !self.settings.overlay;
        }
        if game && self.ready && self.device_running == DeviceKind::Iphone {
            self.set_game_mode(ctx, true);
        }
        if r && self.device_running == DeviceKind::Iphone {
            let o = self.orientation.next();
            log::info!("orientation -> {o:?} (manual)");
            self.set_orientation(o);
        }
        if h && self.ready && !self.touches.is_down(0) {
            self.home_swipe();
        }
    }

    // ---------------------------------------------------------------- UI

    fn toolbar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let (dot, text) = if self.ready {
                    (crate::GOOD, self.status.clone())
                } else if self.status_is_error || self.fatal.is_some() {
                    (crate::BAD, self.status.clone())
                } else {
                    (crate::WARN, self.status.clone())
                };
                let (r, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 5.0, dot);
                ui.label(RichText::new(text).strong());
                if self.ready {
                    let ms = self.decode_ms.as_ref().map(|a| a.load(Ordering::Relaxed)).unwrap_or(0);
                    let stats = if ms > 0 {
                        format!("{} fps - {} ms", self.fps, ms)
                    } else {
                        format!("{} fps", self.fps)
                    };
                    ui.label(RichText::new(stats).weak());
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.toggle_value(&mut self.show_log, "Nhật ký");
                    ui.toggle_value(&mut self.show_settings, "Cài đặt");
                    let editing = self.editor.is_some();
                    if ui
                        .add(egui::Button::new("Sửa phím").selected(editing))
                        .on_hover_text("Tự đặt nút lên màn hình và gán phím")
                        .clicked()
                    {
                        if editing {
                            self.editor = None;
                        } else {
                            self.set_game_mode(ctx, false);
                            self.lift_all();
                            self.editor = Some(editor::Editor::new(self.engine.profile().clone()));
                        }
                    }
                    ui.separator();
                    if ui.add_enabled(self.ready, egui::Button::new("Home")).on_hover_text("Nút Home (phím H)").clicked() {
                        self.home_swipe();
                    }
                    if ui.add_enabled(self.device_running == DeviceKind::Iphone, egui::Button::new("Xoay")).on_hover_text("Xoay hình iPhone bằng tay (phím R)").clicked() {
                        let o = self.orientation.next();
                        self.set_orientation(o);
                    }
                    ui.toggle_value(&mut self.settings.overlay, "Vị trí phím").on_hover_text("Trong chế độ game: hiện vòng tròn ở vị trí mỗi phím (F1)");
                    let mut game = self.game_mode;
                    let label = RichText::new("Chế độ game").strong();
                    if ui
                        .add_enabled(self.ready && self.device_running == DeviceKind::Iphone, egui::Button::new(label).selected(game))
                        .on_hover_text(format!(
                            "Khoá chuột vào cửa sổ: chuột = camera, bàn phím = các nút trong game.\nBật/tắt: phím {}  ·  Thoát: Esc",
                            mv_keymap::short_label(self.engine.toggle_key())
                        ))
                        .clicked()
                    {
                        game = !game;
                        self.set_game_mode(ctx, game);
                    }
                });
            });
        });
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let mut open = self.show_settings;
        egui::Window::new("Cài đặt").open(&mut open).resizable(false).collapsible(false).default_width(340.0).show(ctx, |ui| {
            ui.heading("Thiết bị");
            egui::ComboBox::from_label("Nền tảng").selected_text(match self.settings.device { DeviceKind::Iphone => "iPhone", DeviceKind::Android => "Android" }).show_ui(ui, |ui| {
                ui.selectable_value(&mut self.settings.device, DeviceKind::Iphone, "iPhone");
                ui.selectable_value(&mut self.settings.device, DeviceKind::Android, "Android");
            });
            if self.settings.device != self.device_running {
                self.restart_backend(ctx);
            }
            if self.settings.device == DeviceKind::Android {
                ui.label("Android dùng ADB: hỗ trợ chạm và vuốt một ngón; chưa hỗ trợ game mode hoặc đa điểm.");
            }
            ui.add_space(8.0);
            ui.heading("Profile phím");
            ui.label(RichText::new(&self.engine.profile().name).strong());
            ui.label(match &self.settings.profile_path {
                Some(p) => format!("File: {p}"),
                None => "Profile có sẵn trong app".into(),
            });
            ui.horizontal(|ui| {
                if ui.button("Mở file JSON…").clicked()
                    && let Some(path) = rfd::FileDialog::new().add_filter("Profile Mirrovex", &["json"]).pick_file()
                {
                    let path = path.display().to_string();
                    self.apply_profile(Some(path));
                }
                if self.settings.profile_path.is_some() && ui.button("Về Free Fire mặc định").clicked() {
                    self.apply_profile(None);
                }
            });
            if let Some(e) = &self.profile_error {
                ui.colored_label(crate::BAD, e);
            }

            ui.add_space(8.0);
            ui.heading("Camera (chuột)");
            let mut changed = ui
                .add(egui::Slider::new(&mut self.settings.camera_scale, 0.1..=8.0).logarithmic(true).text("Độ nhạy"))
                .changed();
            changed |= ui
                .add(egui::Slider::new(&mut self.settings.camera_y_scale, 0.2..=3.0).logarithmic(true).text("Tỉ lệ trục dọc (Y)"))
                .changed();
            ui.horizontal(|ui| {
                changed |= ui.checkbox(&mut self.settings.invert_x, "Đảo trục ngang").changed();
                changed |= ui.checkbox(&mut self.settings.invert_y, "Đảo trục dọc").changed();
            });
            if ui.small_button("Mặc định").clicked() {
                let d = Settings::default();
                (self.settings.camera_scale, self.settings.camera_y_scale, self.settings.invert_x, self.settings.invert_y) =
                    (d.camera_scale, d.camera_y_scale, d.invert_x, d.invert_y);
                changed = true;
            }
            if changed {
                self.apply_camera_tuning();
            }

            ui.add_space(8.0);
            ui.heading("Hình ảnh");
            egui::ComboBox::from_label("Độ nét")
                .selected_text(self.settings.quality.label())
                .show_ui(ui, |ui| {
                    for q in [Quality::Fast, Quality::Low, Quality::Medium, Quality::Native] {
                        ui.selectable_value(&mut self.settings.quality, q, q.label());
                    }
                });
            ui.checkbox(&mut self.settings.hw_decode, "Giải mã bằng GPU (HW)")
                .on_hover_text("Tắt trên Windows để giảm trễ đọc ngược GPU; bật nếu CPU yếu");
            if self.settings.quality != self.quality_running || self.settings.hw_decode != self.hw_decode_running {
                self.restart_backend(ctx);
            }
            if self.native_size[0] > 0 {
                ui.label(RichText::new(format!("Đang giải mã {}×{}", self.native_size[0], self.native_size[1])).weak());
            }

            ui.add_space(8.0);
            ui.heading("Phím tắt");
            egui::Grid::new("keys").num_columns(2).spacing([16.0, 2.0]).show(ui, |ui| {
                let toggle = mv_keymap::short_label(self.engine.toggle_key());
                for (k, v) in [
                    (toggle.as_str(), "Bật/tắt chế độ game"),
                    ("Esc", "Thoát chế độ game"),
                    ("F1", "Hiện/ẩn vị trí phím"),
                    ("R / H", "Xoay hình / Home (ngoài chế độ game)"),
                    ("Click, kéo", "Chạm, vuốt (ngoài chế độ game)"),
                ] {
                    ui.label(RichText::new(k).monospace());
                    ui.label(v);
                    ui.end_row();
                }
            });
        });
        self.show_settings = open;
    }

    fn apply_profile(&mut self, path: Option<String>) {
        match load_profile(path.as_deref()) {
            Ok(p) => {
                log::info!("profile: {}", p.name);
                self.lift_all();
                self.engine = Engine::new(p);
                self.apply_camera_tuning();
                self.engine.set_orientation(self.orientation, &mut self.touches);
                self.update_aspect();
                self.settings.profile_path = path;
                self.profile_error = None;
            }
            Err(e) => self.profile_error = Some(e),
        }
    }

    fn editor_panel(&mut self, ctx: &egui::Context) {
        let Some(ed) = self.editor.as_mut() else { return };
        let mut action = editor::Action::None;
        egui::SidePanel::right("editor").resizable(false).exact_width(300.0).show(ctx, |ui| {
            action = ed.panel(ui);
        });
        match action {
            editor::Action::None => {}
            editor::Action::Cancel => self.editor = None,
            editor::Action::Save(profile) => match editor::save_profile(&profile) {
                Ok(path) => {
                    let path = path.display().to_string();
                    log::info!("profile saved: {path}");
                    self.apply_profile(Some(path));
                    self.editor = None;
                }
                Err(e) => {
                    log::warn!("save profile: {e}");
                    if let Some(ed) = self.editor.as_mut() {
                        ed.set_error(e);
                    }
                }
            },
        }
    }

    fn log_panel(&mut self, ctx: &egui::Context) {
        if !self.show_log {
            return;
        }
        egui::TopBottomPanel::bottom("log").resizable(true).default_height(160.0).show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Nhật ký").strong());
                ui.label(RichText::new(logbuf::log_path().display().to_string()).weak().small());
                if ui.small_button("Chép").on_hover_text("Chép nhật ký để gửi báo lỗi").clicked() {
                    let text: Vec<String> = self.logs.snapshot().into_iter().map(|(_, l)| l).collect();
                    ctx.copy_text(text.join("\n"));
                }
            });
            egui::ScrollArea::vertical().stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                for (level, line) in self.logs.snapshot() {
                    let c = match level {
                        log::Level::Error => crate::BAD,
                        log::Level::Warn => crate::WARN,
                        _ => ui.visuals().text_color(),
                    };
                    ui.label(RichText::new(line).monospace().small().color(c));
                }
            });
        });
    }

    fn picture(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().frame(egui::Frame::new().fill(crate::PAGE)).show(ctx, |ui| {
            let avail = ui.max_rect();
            if let Some(msg) = &self.fatal {
                let msg = msg.clone();
                ui.allocate_new_ui(egui::UiBuilder::new().max_rect(avail.shrink(40.0)), |ui| {
                    ui.vertical_centered(|ui| {
                        ui.add_space(avail.height() * 0.25);
                        ui.label(RichText::new("Chưa chạy được").size(22.0).color(crate::WARN));
                        ui.add_space(8.0);
                        ui.label(RichText::new(msg).size(15.0));
                        ui.add_space(12.0);
                        if ui.button("Thử lại").clicked() {
                            self.start_backend(ctx);
                        }
                    });
                });
                self.video_rect = None;
                return;
            }
            let (vw, vh) = self.view_size();
            let Some(tex) = self.texture.as_ref().filter(|_| vw > 0.0 && self.ready) else {
                if let Some(ed) = self.editor.as_mut() {
                    // No picture yet: edit on an empty landscape frame of the phone's shape.
                    let (vw, vh) = (2622.0, 1206.0);
                    let s = (avail.width() / vw).min(avail.height() / vh);
                    let rect = Rect::from_center_size(avail.center(), Vec2::new(vw * s, vh * s));
                    ui.painter().rect_filled(rect, CornerRadius::same(crate::R_CARD), crate::RAISED);
                    ui.painter().text(rect.center(), Align2::CENTER_CENTER, "Chưa có hình thiết bị - vẫn sửa phím được", FontId::proportional(16.0), Color32::from_gray(120));
                    self.video_rect = Some(rect);
                    ed.picture_input(ui, rect);
                    ed.draw(ui.painter(), rect);
                } else {
                    self.video_rect = None;
                    self.waiting_screen(ui, avail);
                }
                return;
            };
            let s = (avail.width() / vw).min(avail.height() / vh);
            let rect = Rect::from_center_size(avail.center(), Vec2::new(vw * s, vh * s));
            self.video_rect = Some(rect);

            // Rotate on the GPU: each corner of the on-screen rect samples the native pixel
            // the touch mapping would hit there.
            let mut mesh = Mesh::with_texture(tex.id());
            let corners = [rect.left_top(), rect.right_top(), rect.right_bottom(), rect.left_bottom()];
            let uvs = [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)];
            for (pos, (u, v)) in corners.into_iter().zip(uvs) {
                let (x, y) = self.orientation.view_to_native(ViewPoint::new(u, v));
                mesh.vertices.push(egui::epaint::Vertex { pos, uv: Pos2::new(x, y), color: Color32::WHITE });
            }
            mesh.indices.extend_from_slice(&[0, 1, 2, 0, 2, 3]);
            ui.painter().add(egui::Shape::mesh(mesh));

            if let Some(ed) = self.editor.as_mut() {
                ed.picture_input(ui, rect);
                ed.draw(ui.painter(), rect);
            } else if self.settings.overlay && self.game_mode {
                self.draw_markers(ui.painter(), rect);
            }
            if self.game_mode {
                let toggle = mv_keymap::short_label(self.engine.toggle_key());
                let text = format!("Chế độ game: {toggle} hoặc Esc để thả chuột");
                let galley = ui.painter().layout_no_wrap(text, FontId::proportional(14.0), Color32::WHITE);
                let r = Rect::from_center_size(Pos2::new(rect.center().x, rect.top() + 18.0), galley.size() + Vec2::new(18.0, 8.0));
                ui.painter().rect_filled(r, CornerRadius::same(crate::R_SMALL), Color32::from_black_alpha(170));
                ui.painter().galley(r.center() - galley.size() / 2.0, galley, Color32::WHITE);
            }
        });
    }

    fn waiting_screen(&self, ui: &mut egui::Ui, avail: Rect) {
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(avail.shrink(40.0)), |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space(avail.height() * 0.18);
                ui.spinner();
                ui.add_space(8.0);
                ui.label(RichText::new(&self.status).size(18.0));
                ui.add_space(16.0);
                ui.label(RichText::new("Cần có:").strong());
                let requirements = if self.device_running == DeviceKind::Android {
                    ["Cáp USB vào máy tính", "Mở khoá điện thoại và bật Gỡ lỗi USB"]
                } else {
                    ["Cắm cáp USB vào máy tính", "Mở khoá iPhone và bấm Tin cậy"]
                };
                for line in requirements {
                    ui.label(line);
                }
                if cfg!(windows) && self.device_running == DeviceKind::Iphone && self.status.contains("driver USB iPhone") {
                    ui.add_space(10.0);
                    if ui.button("Cài driver USB iPhone").clicked() {
                        spawn_winget_install(&["--id", "9NP83LWLPZ9K", "--source", "msstore"]);
                    }
                } else if cfg!(windows) && self.device_running == DeviceKind::Android && self.status.contains("cài ADB") {
                    ui.add_space(10.0);
                    if ui.button("Cài ADB (Android)").clicked() {
                        spawn_winget_install(&["--id", "Google.PlatformTools"]);
                    }
                }
            });
        });
    }

    fn draw_markers(&self, painter: &egui::Painter, rect: Rect) {
        let scale = rect.width();
        for m in self.engine.markers() {
            let c = Pos2::new(rect.min.x + m.pos[0] * rect.width(), rect.min.y + m.pos[1] * rect.height());
            let (fg, bg) = if m.active {
                (crate::GOOD, Color32::from_rgba_unmultiplied(48, 209, 88, 60))
            } else {
                (Color32::from_rgba_unmultiplied(255, 255, 255, 220), Color32::from_black_alpha(140))
            };
            if m.radius > 0.0 {
                let r = m.radius * scale;
                painter.circle_stroke(c, r, Stroke::new(2.0_f32, Color32::from_black_alpha(120)));
                painter.circle_stroke(c, r, Stroke::new(1.5_f32, fg));
                let g = painter.layout_no_wrap(m.label.clone(), FontId::monospace(12.0), fg);
                let at = Pos2::new(c.x, c.y + r + 12.0);
                painter.rect_filled(Rect::from_center_size(at, g.size() + Vec2::new(10.0, 4.0)), CornerRadius::same(6), bg);
                painter.galley(at - g.size() / 2.0, g, fg);
            } else {
                let g = painter.layout_no_wrap(m.label.clone(), FontId::monospace(12.0), fg);
                let r = (g.size().x / 2.0 + 7.0).max(13.0);
                painter.circle_filled(c, r, bg);
                painter.circle_stroke(c, r, Stroke::new(1.5_f32, fg));
                painter.galley(c - g.size() / 2.0, g, fg);
            }
        }
    }
}

fn spawn_winget_install(pkg_args: &[&str]) {
    let mut args = vec!["/C", "start", "", "winget", "install"];
    args.extend_from_slice(pkg_args);
    args.extend_from_slice(&["--accept-package-agreements", "--accept-source-agreements"]);
    let _ = std::process::Command::new("cmd").args(args).spawn();
}

/// Device-layer status lines (English, technical) to what the player should do.
fn translate_status(s: &str) -> String {
    let l = s.to_lowercase();
    if l.contains("cannot start adb") {
        if cfg!(windows) {
            "Cần cài ADB để kết nối Android (chỉ cài 1 lần)".into()
        } else {
            "Chưa tìm thấy adb - cài Android Platform Tools".into()
        }
    } else if l.contains("unauthorized") {
        "Chưa cấp quyền trên điện thoại - mở khoá máy và bấm Cho phép gỡ lỗi USB".into()
    } else if l.contains("no authorized android device") {
        "Chưa thấy Android - mở khoá máy và bật Gỡ lỗi USB".into()
    } else if l.contains("multiple android devices") {
        "Có nhiều điện thoại Android qua USB - chỉ giữ một thiết bị".into()
    } else if l.contains("android screen stream ended") {
        "Luồng màn hình đã dừng".into()
    } else if l.contains("looking for iphone") || l.contains("looking for android") {
        "Đang tìm điện thoại...".into()
    } else if l.contains("opening coredevice")
        || l.contains("starting screen stream")
        || l.contains("starting android screen stream")
        || l.contains("downloading developer disk image")
        || l.contains("developer disk image mounted")
    {
        "Đang kết nối...".into()
    } else if l.contains("mounting developer disk image") {
        if let (Some(a), Some(b)) = (s.find('('), s.find(')'))
            && a < b
        {
            format!("Đang kết nối ({})...", &s[a + 1..b])
        } else {
            "Đang kết nối...".into()
        }
    } else if l.contains("cannot reach usbmuxd") {
        if cfg!(windows) {
            "Cần cài driver USB iPhone (chỉ cài 1 lần)".into()
        } else {
            "Không kết nối được dịch vụ USB của macOS".into()
        }
    } else if l.contains("no iphone on usb") {
        "Cắm cáp USB, mở khoá iPhone và bấm Tin cậy".into()
    } else if l.contains("coredevice proxy failed")
        || l.contains("no displayservice")
        || l.contains("ddi download failed")
        || l.contains("ddi mount failed")
    {
        "Chưa kết nối được iPhone - mở khoá máy, kiểm tra cáp và mạng".into()
    } else if l.contains("no video for") {
        "Mất hình - kiểm tra iPhone có bị khoá hoặc lỏng cáp không".into()
    } else {
        s.to_string()
    }
}

impl eframe::App for MirrovexApp {
    /// In game mode every keyboard/mouse event belongs to the keymap: take them out before egui
    /// sees them, so no widget reacts (Space would press a focused button, Tab move focus).
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        if let Some(ed) = self.editor.as_mut().filter(|e| e.capturing()) {
            ed.capture_modifiers(self.prev_mods, raw.modifiers);
            self.prev_mods = raw.modifiers;
            let rect = self.video_rect;
            let on_picture = |p: Pos2| rect.is_some_and(|r| r.contains(p));
            raw.events.retain(|ev| !ed.capture_event(ev, on_picture));
            return;
        }
        if !self.game_mode {
            self.prev_mods = raw.modifiers;
            return;
        }
        let toggle = self.engine.toggle_key().to_string();
        let mods = raw.modifiers;
        for (was, now, name) in [
            (self.prev_mods.alt, mods.alt, "AltLeft"),
            (self.prev_mods.shift, mods.shift, "ShiftLeft"),
            (self.prev_mods.ctrl, mods.ctrl, "ControlLeft"),
        ] {
            if was != now {
                self.game_key(name, now);
            }
        }
        self.prev_mods = mods;

        let mut leave = false;
        let now = Instant::now();
        let ready = self.ready;
        if ready {
            self.engine.tick(now, &mut self.touches);
        }
        let ignore_motion = self.game_mode_at.elapsed() < Duration::from_millis(40);
        let touch_tx = self.touch_tx.clone();
        let mut pending_dx = 0.0_f64;
        let mut pending_dy = 0.0_f64;
        let last_sent = &mut self.last_sent;
        let flush_now = |touches: &mut TouchState, ls: &mut Instant| {
            if let Some(tx) = touch_tx.as_ref()
                && ready
                && (touches.is_urgent()
                    || (touches.is_dirty() && now.saturating_duration_since(*ls) >= MOVE_MIN_INTERVAL))
            {
                let _ = tx.send(touches.frame());
                *ls = now;
            }
        };
        flush_now(&mut self.touches, last_sent);
        let flush_pending_mouse =
            |dx: &mut f64, dy: &mut f64, engine: &mut Engine, touches: &mut TouchState, ls: &mut Instant| {
                if (*dx != 0.0 || *dy != 0.0) && ready {
                    engine.mouse_delta(*dx, *dy, now, touches);
                    flush_now(touches, ls);
                }
                *dx = 0.0;
                *dy = 0.0;
            };
        raw.events.retain(|ev| match ev {
            Event::Key { key, physical_key, pressed, repeat, .. } => {
                if !*repeat {
                    flush_pending_mouse(&mut pending_dx, &mut pending_dy, &mut self.engine, &mut self.touches, last_sent);
                    let name = key_name(physical_key.unwrap_or(*key));
                    if *pressed && (name == toggle || *key == Key::Escape) {
                        leave = true;
                    } else if !leave && ready {
                        self.engine.key(&name, *pressed, now, &mut self.touches);
                        flush_now(&mut self.touches, last_sent);
                    }
                }
                false
            }
            Event::PointerButton { button, pressed, .. } => {
                flush_pending_mouse(&mut pending_dx, &mut pending_dy, &mut self.engine, &mut self.touches, last_sent);
                let name = match button {
                    egui::PointerButton::Primary => Some("MouseLeft"),
                    egui::PointerButton::Secondary => Some("MouseRight"),
                    egui::PointerButton::Middle => Some("MouseMiddle"),
                    _ => None,
                };
                if let Some(n) = name
                    && ready
                {
                    self.engine.key(n, *pressed, now, &mut self.touches);
                    flush_now(&mut self.touches, last_sent);
                }
                false
            }
            Event::MouseMoved(d) => {
                if !ignore_motion {
                    pending_dx += d.x as f64;
                    pending_dy += d.y as f64;
                }
                false
            }
            Event::WindowFocused(false) => {
                leave = true;
                true
            }
            Event::Text(_) | Event::Ime(_) | Event::PointerMoved(_) | Event::MouseWheel { .. } | Event::Copy | Event::Cut | Event::Paste(_) => false,
            _ => true,
        });
        flush_pending_mouse(&mut pending_dx, &mut pending_dy, &mut self.engine, &mut self.touches, last_sent);
        if leave {
            self.set_game_mode(ctx, false);
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_device_events();
        self.poll_frame(ctx);
        if !self.ready && self.game_mode {
            self.set_game_mode(ctx, false);
        }
        self.mouse_touch(ctx);
        self.shortcuts(ctx);
        if self.game_mode {
            self.engine.tick(Instant::now(), &mut self.touches);
        }
        self.flush_touches();

        self.toolbar(ctx);
        self.log_panel(ctx);
        self.settings_window(ctx);
        self.editor_panel(ctx);
        self.picture(ctx);
        if self.game_mode {
            ctx.request_repaint_after(Duration::from_millis(4));
        } else {
            ctx.request_repaint_after(Duration::from_millis(16));
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, SETTINGS_KEY, &self.settings);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_names_match_profile_names() {
        assert_eq!(key_name(Key::W), "W");
        assert_eq!(key_name(Key::Num5), "5");
        assert_eq!(key_name(Key::Backtick), "Backquote");
        assert_eq!(key_name(Key::Space), "Space");
        assert_eq!(key_name(Key::Tab), "Tab");
    }

    #[test]
    fn old_settings_lose_the_wrong_inverted_default() {
        let old: Settings = serde_json::from_str(r#"{"camera_scale":0.8,"invert_x":true,"invert_y":true}"#).unwrap();
        let s = old.migrate();
        assert!(!s.invert_x && !s.invert_y);
        assert_eq!(s.camera_scale, 0.8);
        let new: Settings = serde_json::from_str(r#"{"version":2,"invert_y":true}"#).unwrap();
        assert!(new.migrate().invert_y, "a choice made after the fix is kept");
    }

    #[test]
    fn gpu_rotation_uvs_match_touch_mapping() {
        // The mesh samples uv = view_to_native(corner); a tap at that corner must hit the same
        // native point - this is the same function, so check the corners land on corners.
        for o in [Orientation::Portrait, Orientation::Ccw90, Orientation::Cw90, Orientation::Rot180] {
            for (u, v) in [(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)] {
                let (x, y) = o.view_to_native(ViewPoint::new(u, v));
                assert!((x == 0.0_f32 || x == 1.0) && (y == 0.0_f32 || y == 1.0), "{o:?}");
            }
        }
    }
}
