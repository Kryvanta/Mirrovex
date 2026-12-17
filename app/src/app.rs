//! The Mirrovex window: toolbar, live picture (GPU-rotated, smooth scaling), key overlay,
//! settings and log panels, and all input-to-touch handling.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorGrab, Event, FontId, Key, Modifiers, Pos2, Rect,
    RichText, Sense, Stroke, Vec2, ViewportCommand,
};
use mv_device::{
    AudioPacket, Button, DeviceCapabilities, DeviceControl, DeviceEvent, DeviceIo, VideoPacket,
};
use mv_keymap::{Engine, Profile};
use mv_touch::{Contact, Orientation, TouchState, ViewPoint};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc as tmpsc;

use crate::{
    android, audio, continuity, crash, decoder, editor, gamepad, logbuf,
    recorder::{self, Recorder, SharedRecorder},
    renderer,
    update::{self, UpdateState},
};

/// While a finger is held, re-send the report at least this often.
const HOLD_RESEND: Duration = Duration::from_millis(16);
/// Cap move-only HID updates without adding a full UI frame of mouse latency.
const MOVE_MIN_INTERVAL: Duration = Duration::from_millis(2);
const BUNDLED_FREEFIRE: &str = include_str!("../../profiles/freefire.json");
const BUNDLED_PUBG: &str = include_str!("../../profiles/pubg_mobile.json");
const BUNDLED_CODM: &str = include_str!("../../profiles/cod_mobile.json");
const SETTINGS_KEY: &str = "mirrovex.settings";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Quality {
    Fast,
    Low,
    Medium,
    Native,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
enum DeviceKind {
    #[default]
    Iphone,
    Android,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Language {
    #[default]
    English,
    Vietnamese,
}

pub(crate) fn modifier_states(m: &egui::Modifiers) -> [(&'static str, bool); 3] {
    [
        ("AltLeft", m.alt),
        ("ShiftLeft", m.shift),
        ("ControlLeft", m.ctrl),
    ]
}

pub(crate) fn mouse_button_name(button: egui::PointerButton) -> Option<&'static str> {
    match button {
        egui::PointerButton::Primary => Some("MouseLeft"),
        egui::PointerButton::Secondary => Some("MouseRight"),
        egui::PointerButton::Middle => Some("MouseMiddle"),
        _ => None,
    }
}

pub(crate) fn tr(
    language: Language,
    english: &'static str,
    vietnamese: &'static str,
) -> &'static str {
    match language {
        Language::English => english,
        Language::Vietnamese => vietnamese,
    }
}

enum StatusSource {
    Starting,
    Looking,
    Device(String),
    Connected {
        kind: DeviceKind,
        udid: String,
        wifi: bool,
    },
    Retrying(String),
}

impl StatusSource {
    fn text(&self, language: Language) -> String {
        match self {
            Self::Starting => tr(language, "Starting...", "Đang khởi động...").into(),
            Self::Looking => tr(language, "Looking for phone...", "Đang tìm điện thoại...").into(),
            Self::Device(s) => translate_status(s, language),
            Self::Connected {
                kind, udid, wifi, ..
            } => match kind {
                DeviceKind::Iphone => {
                    if *wifi {
                        "iPhone (Wi-Fi)".into()
                    } else {
                        "iPhone (USB)".into()
                    }
                }
                DeviceKind::Android => {
                    if *wifi || android::is_wifi_serial(udid) {
                        "Android (Wi-Fi)".into()
                    } else {
                        "Android (USB)".into()
                    }
                }
            },
            Self::Retrying(s) => format!(
                "{}: {}",
                translate_status(s, language),
                tr(language, "retrying...", "đang thử lại...")
            ),
        }
    }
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
    fn iphone_max_bitrate(self) -> u32 {
        match self {
            Quality::Fast => 3_500_000,
            Quality::Low => 5_000_000,
            Quality::Medium => 8_000_000,
            Quality::Native => mv_device::DEFAULT_SCREEN_VIDEO_BITRATE,
        }
    }
    fn label(self, language: Language) -> &'static str {
        match self {
            Quality::Fast => tr(
                language,
                "Fast (960): lowest latency",
                "Nhanh (960): ít trễ nhất",
            ),
            Quality::Low => tr(
                language,
                "Low (1280): slower computers",
                "Thấp (1280): máy yếu",
            ),
            Quality::Medium => tr(language, "Medium (1920)", "Vừa (1920)"),
            Quality::Native => tr(language, "Native: sharpest", "Gốc: nét nhất"),
        }
    }
}

fn default_one() -> f32 {
    1.0
}

fn default_overlay_opacity() -> f32 {
    0.85
}

fn default_hw_decode() -> bool {
    cfg!(target_os = "macos")
}

fn default_true() -> bool {
    true
}

fn default_continuity_host() -> String {
    "127.0.0.1".into()
}

fn default_continuity_port() -> u16 {
    8080
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct Settings {
    /// Bumped when a default changes in a way old saved settings must not keep.
    /// Missing in old saves defaults to 0 (field default, not the struct default).
    #[serde(default)]
    pub version: u32,
    pub camera_scale: f32,
    #[serde(default = "default_one")]
    pub camera_y_scale: f32,
    #[serde(default = "default_one")]
    pub ads_scale: f32,
    pub invert_x: bool,
    pub invert_y: bool,
    pub quality: Quality,
    #[serde(default = "default_hw_decode")]
    pub hw_decode: bool,
    pub device: DeviceKind,
    #[serde(default)]
    pub iphone_wifi: bool,
    #[serde(default)]
    pub android_wifi: bool,
    #[serde(default)]
    pub android_hevc: bool,
    #[serde(default)]
    pub android_serial: Option<String>,
    #[serde(default = "default_true")]
    pub android_audio: bool,
    #[serde(default = "default_true")]
    pub clipboard_sync: bool,
    pub language: Language,
    pub overlay: bool,
    #[serde(default = "default_overlay_opacity")]
    pub overlay_opacity: f32,
    #[serde(default)]
    pub hide_bar_in_game_mode: bool,
    #[serde(default = "default_true")]
    pub auto_check_updates: bool,
    #[serde(default)]
    pub last_update_check_unix: u64,
    #[serde(default)]
    pub dismissed_update_version: Option<String>,
    /// `None` = bundled Free Fire profile.
    pub profile_path: Option<String>,
    #[serde(default = "default_true")]
    pub auto_switch_profile: bool,
    #[serde(default)]
    pub app_profiles: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub show_hud: bool,
    #[serde(default = "default_continuity_host")]
    pub continuity_host: String,
    #[serde(default = "default_continuity_port")]
    pub continuity_port: u16,
    #[serde(default)]
    pub continuity_pin: String,
}

const SETTINGS_VERSION: u32 = 6;

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            camera_scale: 1.0,
            camera_y_scale: 1.0,
            ads_scale: 1.0,
            invert_x: false,
            invert_y: false,
            quality: if cfg!(windows) {
                Quality::Fast
            } else {
                Quality::Medium
            },
            hw_decode: default_hw_decode(),
            device: DeviceKind::Iphone,
            iphone_wifi: false,
            android_wifi: false,
            android_hevc: false,
            android_serial: None,
            android_audio: true,
            clipboard_sync: true,
            language: Language::English,
            overlay: true,
            overlay_opacity: default_overlay_opacity(),
            hide_bar_in_game_mode: false,
            auto_check_updates: true,
            last_update_check_unix: 0,
            dismissed_update_version: None,
            profile_path: None,
            auto_switch_profile: true,
            app_profiles: BTreeMap::new(),
            show_hud: true,
            continuity_host: default_continuity_host(),
            continuity_port: default_continuity_port(),
            continuity_pin: String::new(),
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

enum BgEvent {
    AndroidDevices(Vec<android::AndroidDevice>),
    AndroidMdns(Result<Vec<android::MdnsService>, String>),
    WifiPairResult(bool, String),
    CaptureNotice(bool, String),
    ContinuityProbe(Result<continuity::ContinuityPeer, String>),
    ContinuityResult(bool, String),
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
    control_tx: Option<tmpsc::UnboundedSender<DeviceControl>>,
    audio_player: Option<audio::AudioPlayer>,
    backend_cancelled: Option<Arc<AtomicBool>>,
    frames: Option<decoder::SharedFrame>,
    decode_ms: Option<decoder::SharedLatencyMs>,
    _decoder: Option<decoder::Decoder>,
    quality_running: Quality,
    hw_decode_running: bool,
    device_running: DeviceKind,
    iphone_wifi_running: bool,
    iphone_clipboard_running: bool,
    android_wifi_running: bool,
    android_hevc_running: bool,
    android_serial_running: Option<String>,
    encode_ms: Option<u16>,

    // device state
    ready: bool,
    capabilities: DeviceCapabilities,
    screen_off: bool,
    status: String,
    status_source: StatusSource,
    status_is_error: bool,
    orientation: Orientation,
    touches: TouchState,
    last_sent: Instant,

    // picture & capture
    yuv_renderer: renderer::SharedYuvRenderer,
    last_frame: Option<Arc<decoder::YuvFrame>>,
    native_size: [usize; 2],
    video_rect: Option<Rect>,
    fps_count: u32,
    fps: u32,
    fps_t: Instant,
    recorder: SharedRecorder,
    recording_started: Option<Instant>,
    capture_notice: Option<(bool, String, Instant)>,

    // input
    mouse_down: bool,
    engine: Engine,
    gamepad: gamepad::GamepadHost,
    gamepad_name: Option<String>,
    last_update_at: Instant,
    profile_error: Option<String>,
    active_android_app: Option<String>,
    game_mode: bool,
    game_mode_at: Instant,
    prev_mods: Modifiers,

    // panels & updates
    show_settings: bool,
    show_log: bool,
    show_continuity: bool,
    continuity_peer: Option<continuity::ContinuityPeer>,
    continuity_busy: bool,
    continuity_status: Option<(bool, String)>,
    continuity_clip_input: String,
    saved_profiles: Vec<(String, String)>,
    android_devices: Vec<android::AndroidDevice>,
    android_mdns: Vec<android::MdnsService>,
    android_pair_addr: String,
    android_pair_code: String,
    android_wifi_busy: bool,
    android_wifi_status: Option<(bool, String)>,
    diag_copied: bool,
    update_state: UpdateState,
    update_rx: Option<mpsc::Receiver<UpdateState>>,
    update_check_was_auto: bool,
    pending_crash_report: Option<String>,
    bg_tx: mpsc::Sender<BgEvent>,
    bg_rx: mpsc::Receiver<BgEvent>,
    /// Keymap editor open (picture clicks edit the layout instead of touching the phone).
    editor: Option<editor::Editor>,
}

fn list_saved_profiles() -> Vec<(String, String)> {
    let Ok(entries) = std::fs::read_dir(editor::profiles_dir()) else {
        return Vec::new();
    };
    let mut items = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Ok(json) = std::fs::read_to_string(&path) else {
            continue;
        };
        if let Ok(profile) = Profile::from_json(&json) {
            items.push((profile.name, path.display().to_string()));
        }
    }
    items.sort_by_key(|a| a.0.to_lowercase());
    items
}

fn load_profile(path: Option<&str>, language: Language) -> Result<Profile, String> {
    match path {
        None | Some("builtin:freefire") => Profile::from_json(BUNDLED_FREEFIRE),
        Some("builtin:pubg") => Profile::from_json(BUNDLED_PUBG),
        Some("builtin:codm") => Profile::from_json(BUNDLED_CODM),
        Some(p) => {
            let json = std::fs::read_to_string(p).map_err(|e| {
                format!(
                    "{} {p}: {e}",
                    tr(language, "Could not read", "Không đọc được")
                )
            })?;
            Profile::from_json(&json).map_err(|e| format!("{p}: {e}"))
        }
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

fn resolve_auto_profile(
    pkg: &str,
    custom_map: &BTreeMap<String, String>,
) -> Option<Option<String>> {
    if let Some(mapped) = custom_map.get(pkg) {
        return Some(if mapped.is_empty() || mapped == "builtin:freefire" {
            None
        } else {
            Some(mapped.clone())
        });
    }
    match pkg {
        "com.dts.freefireth" | "com.dts.freefiremax" => Some(None),
        "com.tencent.ig" | "com.vng.pubgmobile" | "com.pubg.krmobile" | "com.rekoo.pubgm" => {
            Some(Some("builtin:pubg".into()))
        }
        "com.activision.callofduty.shooter" | "com.garena.game.codm" | "com.vng.codmvn" => {
            Some(Some("builtin:codm".into()))
        }
        _ => None,
    }
}

fn short_package_label(pkg: &str) -> &str {
    pkg.rsplit('.').next().unwrap_or(pkg)
}
fn should_send_touch(touches: &TouchState, last_sent: Instant, now: Instant) -> bool {
    let elapsed = now.saturating_duration_since(last_sent);
    touches.is_urgent()
        || (touches.is_dirty() && elapsed >= MOVE_MIN_INTERVAL)
        || (touches.active_count() > 0 && elapsed >= HOLD_RESEND)
}

impl MirrovexApp {
    pub fn new(cc: &eframe::CreationContext<'_>, logs: logbuf::LogLines) -> Self {
        let settings: Settings = cc
            .storage
            .and_then(|s| eframe::get_value::<Settings>(s, SETTINGS_KEY))
            .map(Settings::migrate)
            .unwrap_or_default();
        let (profile, profile_error) =
            match load_profile(settings.profile_path.as_deref(), settings.language) {
                Ok(p) => (p, None),
                Err(e) => {
                    log::warn!("{e} - falling back to bundled Free Fire profile");
                    (
                        load_profile(None, settings.language).expect("bundled profile"),
                        Some(e),
                    )
                }
            };
        let language = settings.language;
        let (bg_tx, bg_rx) = mpsc::channel();
        let saved_profiles = list_saved_profiles();
        let mut app = Self {
            logs,
            quality_running: settings.quality,
            hw_decode_running: settings.hw_decode,
            device_running: settings.device,
            iphone_wifi_running: settings.iphone_wifi,
            iphone_clipboard_running: settings.clipboard_sync,
            android_wifi_running: settings.android_wifi,
            android_hevc_running: settings.android_hevc,
            android_serial_running: settings.android_serial.clone(),
            encode_ms: None,
            settings,
            fatal: None,
            events: None,
            touch_tx: None,
            button_tx: None,
            control_tx: None,
            audio_player: None,
            backend_cancelled: None,
            frames: None,
            decode_ms: None,
            _decoder: None,
            ready: false,
            capabilities: DeviceCapabilities::default(),
            screen_off: false,
            status: tr(language, "Starting...", "Đang khởi động...").into(),
            status_source: StatusSource::Starting,
            status_is_error: false,
            orientation: Orientation::Portrait,
            touches: TouchState::new(),
            last_sent: Instant::now(),
            yuv_renderer: renderer::new_shared_renderer(),
            last_frame: None,
            native_size: [0, 0],
            video_rect: None,
            fps_count: 0,
            fps: 0,
            fps_t: Instant::now(),
            recorder: Arc::new(Mutex::new(None)),
            recording_started: None,
            capture_notice: None,
            mouse_down: false,
            engine: Engine::new(profile),
            gamepad: gamepad::GamepadHost::new(),
            gamepad_name: None,
            last_update_at: Instant::now(),
            profile_error,
            active_android_app: None,
            game_mode: false,
            game_mode_at: Instant::now(),
            prev_mods: Modifiers::NONE,
            show_settings: false,
            show_log: false,
            show_continuity: false,
            continuity_peer: None,
            continuity_busy: false,
            continuity_status: None,
            continuity_clip_input: String::new(),
            saved_profiles,
            android_devices: Vec::new(),
            android_mdns: Vec::new(),
            android_pair_addr: String::new(),
            android_pair_code: String::new(),
            android_wifi_busy: false,
            android_wifi_status: None,
            diag_copied: false,
            update_state: UpdateState::Idle,
            update_rx: None,
            update_check_was_auto: false,
            pending_crash_report: crash::take_last_report(),
            bg_tx,
            bg_rx,
            editor: None,
        };
        app.engine
            .set_orientation(app.orientation, &mut app.touches);
        app.apply_camera_tuning();
        if app.settings.auto_check_updates
            && update::unix_now_secs().saturating_sub(app.settings.last_update_check_unix) >= 3600
        {
            app.update_state = UpdateState::Checking;
            app.update_check_was_auto = true;
            app.update_rx = Some(update::check_latest(cc.egui_ctx.clone()));
        }
        app.refresh_android_devices(&cc.egui_ctx);
        app.start_backend(&cc.egui_ctx);
        app
    }

    fn apply_camera_tuning(&mut self) {
        let sx = self.settings.camera_scale;
        let sy = sx * self.settings.camera_y_scale;
        self.engine
            .set_camera_tuning_xy(sx, sy, [self.settings.invert_x, self.settings.invert_y]);
        self.engine.set_camera_ads_scale(self.settings.ads_scale);
    }

    fn refresh_saved_profiles(&mut self) {
        self.saved_profiles = list_saved_profiles();
    }

    fn refresh_android_devices(&self, ctx: &egui::Context) {
        let include_wifi = self.settings.android_wifi;
        let tx = self.bg_tx.clone();
        let repaint = ctx.clone();
        let _ = thread::Builder::new()
            .name("adb-list".into())
            .spawn(move || match android::list_devices(include_wifi) {
                Ok(list) => {
                    let _ = tx.send(BgEvent::AndroidDevices(list));
                    repaint.request_repaint();
                }
                Err(e) => log::debug!("adb devices refresh failed: {e}"),
            });
    }

    fn scan_android_mdns(&mut self, ctx: &egui::Context) {
        self.android_wifi_busy = true;
        let tx = self.bg_tx.clone();
        let repaint = ctx.clone();
        let _ = thread::Builder::new()
            .name("adb-mdns".into())
            .spawn(move || {
                let res = android::discover_wifi_services();
                let _ = tx.send(BgEvent::AndroidMdns(res));
                repaint.request_repaint();
            });
    }

    fn pair_android_wifi(&mut self, ctx: &egui::Context, addr: String, code: String) {
        self.android_wifi_busy = true;
        self.android_wifi_status = None;
        let tx = self.bg_tx.clone();
        let repaint = ctx.clone();
        let _ = thread::Builder::new()
            .name("adb-pair".into())
            .spawn(move || {
                let ev = match android::pair_wifi(&addr, &code) {
                    Ok(msg) => BgEvent::WifiPairResult(true, msg),
                    Err(e) => BgEvent::WifiPairResult(false, e),
                };
                let _ = tx.send(ev);
                repaint.request_repaint();
            });
    }

    fn connect_android_wifi(&mut self, ctx: &egui::Context, addr: String) {
        self.android_wifi_busy = true;
        self.android_wifi_status = None;
        let tx = self.bg_tx.clone();
        let repaint = ctx.clone();
        let _ = thread::Builder::new()
            .name("adb-connect".into())
            .spawn(move || {
                let ev = match android::connect_wifi(&addr) {
                    Ok(msg) => BgEvent::WifiPairResult(true, msg),
                    Err(e) => BgEvent::WifiPairResult(false, e),
                };
                let _ = tx.send(ev);
                repaint.request_repaint();
            });
    }

    fn switch_android_usb_to_wifi(&mut self, ctx: &egui::Context) {
        self.android_wifi_busy = true;
        self.android_wifi_status = None;
        let serial = self.settings.android_serial.clone();
        let tx = self.bg_tx.clone();
        let repaint = ctx.clone();
        let _ = thread::Builder::new()
            .name("adb-tcpip".into())
            .spawn(move || {
                let ev = match android::enable_tcpip_over_usb(serial.as_deref()) {
                    Ok(msg) => BgEvent::WifiPairResult(true, msg),
                    Err(e) => BgEvent::WifiPairResult(false, e),
                };
                let _ = tx.send(ev);
                repaint.request_repaint();
            });
    }

    fn start_backend(&mut self, ctx: &egui::Context) {
        if let Err(e) = decoder::check_ffmpeg(self.settings.language) {
            self.fatal = Some(e.to_string());
            return;
        }
        self.fatal = None;
        let (video_tx, video_rx) = mpsc::sync_channel::<VideoPacket>(8);
        let (audio_tx, audio_rx) = mpsc::sync_channel::<AudioPacket>(64);
        let (touch_tx, touch_rx) = tmpsc::unbounded_channel::<Vec<Contact>>();
        let (event_tx, event_rx) = mpsc::channel::<DeviceEvent>();
        let (button_tx, button_rx) = tmpsc::unbounded_channel::<Button>();
        let (control_tx, control_rx) = tmpsc::unbounded_channel::<DeviceControl>();
        let device_kind = self.settings.device;
        let codec = match device_kind {
            DeviceKind::Iphone => decoder::Codec::Hevc,
            DeviceKind::Android => {
                if self.settings.android_hevc {
                    decoder::Codec::Hevc
                } else {
                    decoder::Codec::H264
                }
            }
        };
        let auto_stop_tx = self.bg_tx.clone();
        let auto_stop_lang = self.settings.language;
        let on_record_auto_stop: Arc<dyn Fn(anyhow::Result<PathBuf>) + Send + Sync> =
            Arc::new(move |res| {
                let notice = match res {
                    Ok(path) => (
                        true,
                        format!(
                            "{}: {}",
                            tr(
                                auto_stop_lang,
                                "Saved video (orientation changed)",
                                "Đã lưu video (đổi hướng màn hình)"
                            ),
                            path.file_name().unwrap_or_default().to_string_lossy()
                        ),
                    ),
                    Err(e) => (
                        false,
                        format!(
                            "{}: {e}",
                            tr(auto_stop_lang, "Recording stopped", "Đã dừng quay")
                        ),
                    ),
                };
                let _ = auto_stop_tx.send(BgEvent::CaptureNotice(notice.0, notice.1));
            });
        match decoder::spawn(
            video_rx,
            self.settings.quality.max_height(),
            codec,
            self.settings.hw_decode,
            self.recorder.clone(),
            on_record_auto_stop,
            ctx.clone(),
        ) {
            Ok((d, frames, latency_ms)) => {
                self._decoder = Some(d);
                self.frames = Some(frames);
                self.decode_ms = Some(latency_ms);
            }
            Err(e) => {
                self.fatal = Some(format!(
                    "{}: {e:#}",
                    tr(
                        self.settings.language,
                        "Could not start ffmpeg",
                        "Không chạy được ffmpeg"
                    )
                ));
                return;
            }
        }
        self.quality_running = self.settings.quality;
        self.hw_decode_running = self.settings.hw_decode;
        self.device_running = self.settings.device;
        self.iphone_wifi_running = self.settings.iphone_wifi;
        self.iphone_clipboard_running = self.settings.clipboard_sync;
        self.android_wifi_running = self.settings.android_wifi;
        self.android_hevc_running = self.settings.android_hevc;
        self.android_serial_running = self.settings.android_serial.clone();
        self.encode_ms = None;
        let iphone_cfg = mv_device::IphoneConfig {
            include_wifi: self.settings.iphone_wifi,
            max_bitrate: self.settings.quality.iphone_max_bitrate(),
            enable_clipboard: self.settings.clipboard_sync,
        };
        let android_cfg = android::AndroidConfig {
            max_height: self.settings.quality.max_height(),
            include_wifi: self.settings.android_wifi,
            selected_serial: self.settings.android_serial.clone(),
            enable_audio: self.settings.android_audio,
            prefer_hevc: self.settings.android_hevc,
        };
        let audio_player = if device_kind == DeviceKind::Android {
            Some(audio::AudioPlayer::spawn(
                audio_rx,
                self.recorder.clone(),
                !self.settings.android_audio,
            ))
        } else {
            drop(audio_rx);
            None
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let io = DeviceIo {
            video: video_tx,
            audio: if device_kind == DeviceKind::Android {
                Some(audio_tx)
            } else {
                None
            },
            touches: touch_rx,
            buttons: button_rx,
            controls: control_rx,
            events: event_tx,
            cancelled: cancelled.clone(),
        };
        let repaint = ctx.clone();
        if let Err(e) = thread::Builder::new().name("device".into()).spawn(move || {
            match device_kind {
                DeviceKind::Iphone => {
                    match tokio::runtime::Builder::new_multi_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(rt) => rt.block_on(mv_device::run_with_config(io, iphone_cfg)),
                        Err(e) => {
                            let _ = io
                                .events
                                .send(DeviceEvent::Error(format!("tokio runtime failed: {e}")));
                        }
                    }
                }
                DeviceKind::Android => android::run(io, android_cfg),
            }
            repaint.request_repaint();
        }) {
            self.fatal = Some(format!("cannot start device thread: {e}"));
            return;
        }
        self.backend_cancelled = Some(cancelled);
        self.events = Some(event_rx);
        self.touch_tx = Some(touch_tx);
        self.button_tx = Some(button_tx);
        self.control_tx = Some(control_tx);
        self.audio_player = audio_player;
        self.screen_off = false;
    }

    fn restart_backend(&mut self, ctx: &egui::Context) {
        self.stop_recording(Some(ctx));
        self.set_game_mode(ctx, false);
        self.lift_all();
        if self.screen_off {
            self.send_control(DeviceControl::SetScreenPower(true));
            self.screen_off = false;
        }
        if let Some(flag) = self.backend_cancelled.take() {
            flag.store(true, Ordering::Relaxed);
        }
        self.events = None;
        self.touch_tx = None;
        self.button_tx = None;
        self.control_tx = None;
        self.audio_player = None;
        self._decoder = None;
        self.frames = None;
        self.decode_ms = None;
        self.encode_ms = None;
        self.last_frame = None;
        self.active_android_app = None;
        self.ready = false;
        self.capabilities = DeviceCapabilities::default();
        self.status_is_error = false;
        self.native_size = [0, 0];
        self.video_rect = None;
        self.orientation = Orientation::Portrait;
        self.touches = TouchState::new();
        self.engine
            .set_orientation(self.orientation, &mut self.touches);
        self.set_status(StatusSource::Looking);
        self.start_backend(ctx);
    }

    fn set_status(&mut self, source: StatusSource) {
        self.status = source.text(self.settings.language);
        self.status_source = source;
    }

    // device + touches
    fn handle_device_events(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.events else { return };
        let evs: Vec<_> = rx.try_iter().collect();
        for ev in evs {
            match ev {
                DeviceEvent::Status(s) => {
                    self.set_status(StatusSource::Device(s));
                    self.status_is_error = false;
                }
                DeviceEvent::Ready { udid, capabilities } => {
                    self.ready = true;
                    self.capabilities = capabilities;
                    self.screen_off = false;
                    self.status_is_error = false;
                    self.set_status(StatusSource::Connected {
                        kind: self.device_running,
                        udid,
                        wifi: capabilities.wifi,
                    });
                }
                DeviceEvent::Rotation(deg) => {
                    let o = Orientation::from_degrees(deg);
                    log::info!("orientation -> {o:?} (device {deg}°)");
                    self.set_orientation(o);
                    continue;
                }
                DeviceEvent::Clipboard(text) => {
                    if self.settings.clipboard_sync {
                        ctx.copy_text(text);
                        self.capture_notice = Some((
                            true,
                            tr(
                                self.settings.language,
                                "Synced clipboard from phone",
                                "Đã đồng bộ clipboard từ điện thoại",
                            )
                            .into(),
                            Instant::now(),
                        ));
                    }
                    continue;
                }
                DeviceEvent::ActiveApp(pkg) => {
                    let changed = self.active_android_app.as_deref() != Some(pkg.as_str());
                    self.active_android_app = Some(pkg.clone());
                    if changed
                        && self.settings.auto_switch_profile
                        && self.editor.is_none()
                        && let Some(target_profile) =
                            resolve_auto_profile(&pkg, &self.settings.app_profiles)
                        && target_profile != self.settings.profile_path
                    {
                        self.apply_profile(target_profile);
                        let profile_name = self.engine.profile().name.clone();
                        self.capture_notice = Some((
                            true,
                            format!(
                                "{}: {profile_name} ({})",
                                tr(self.settings.language, "Auto-profile", "Tự đổi profile"),
                                short_package_label(&pkg)
                            ),
                            Instant::now(),
                        ));
                    }
                    continue;
                }
                DeviceEvent::EncodeLatencyMs(ms) => {
                    self.encode_ms = Some(ms);
                    continue;
                }
                DeviceEvent::Error(e) | DeviceEvent::Disconnected(e) => {
                    self.stop_recording(None);
                    self.engine.release_all(&mut self.touches);
                    self.ready = false;
                    self.encode_ms = None;
                    self.capabilities = DeviceCapabilities::default();
                    self.screen_off = false;
                    self.touches = TouchState::new();
                    self.mouse_down = false;
                    self.set_status(StatusSource::Retrying(e));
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
        let now = Instant::now();
        if should_send_touch(&self.touches, self.last_sent, now) {
            let _ = tx.send(self.touches.frame());
            self.last_sent = now;
        }
    }

    /// Press a hardware or navigation button on the phone.
    fn send_button(&self, button: Button) {
        if let Some(tx) = &self.button_tx {
            let _ = tx.send(button);
        }
    }

    fn send_control(&self, ctrl: DeviceControl) {
        if let Some(tx) = &self.control_tx {
            let _ = tx.send(ctrl);
        }
    }

    fn apply_android_audio(&mut self, enable: bool) {
        self.settings.android_audio = enable;
        if let Some(player) = self.audio_player.as_ref() {
            player.set_muted(!enable);
        }
        if self.ready && self.capabilities.audio {
            self.send_control(DeviceControl::SetAudio(enable));
        }
    }

    fn take_screenshot(&mut self, ctx: &egui::Context) {
        let lang = self.settings.language;
        let Some(yuv) = self.last_frame.as_ref().map(Arc::clone) else {
            return;
        };
        let orientation = self.orientation;
        let path =
            recorder::default_capture_dir().join(recorder::capture_filename("Mirrovex", "png"));
        let tx = self.bg_tx.clone();
        let repaint = ctx.clone();
        let _ = thread::Builder::new()
            .name("screenshot".into())
            .spawn(move || {
                let image = yuv.to_color_image();
                let notice = match recorder::save_screenshot_png(&image, orientation, &path) {
                    Ok(()) => {
                        let msg = format!(
                            "{}: {}",
                            tr(lang, "Saved screenshot", "Đã lưu ảnh"),
                            path.file_name().unwrap_or_default().to_string_lossy()
                        );
                        log::info!("screenshot saved: {}", path.display());
                        (true, msg)
                    }
                    Err(e) => {
                        log::warn!("screenshot failed: {e:#}");
                        (false, format!("{e}"))
                    }
                };
                let _ = tx.send(BgEvent::CaptureNotice(notice.0, notice.1));
                repaint.request_repaint();
            });
    }

    fn toggle_recording(&mut self, ctx: &egui::Context) {
        if self.recording_started.is_some() {
            self.stop_recording(Some(ctx));
            return;
        }
        let lang = self.settings.language;
        let codec = match self.device_running {
            DeviceKind::Iphone => decoder::Codec::Hevc,
            DeviceKind::Android => {
                if self.android_hevc_running {
                    decoder::Codec::Hevc
                } else {
                    decoder::Codec::H264
                }
            }
        };
        let path =
            recorder::default_capture_dir().join(recorder::capture_filename("Mirrovex", "mp4"));
        let rec_orientation = match self.device_running {
            DeviceKind::Iphone => self.orientation,
            DeviceKind::Android => Orientation::Portrait,
        };
        let audio_format = if self.settings.android_audio {
            self.audio_player.as_ref().and_then(|p| p.active_format())
        } else {
            None
        };
        match Recorder::start(path, codec, rec_orientation, audio_format) {
            Ok(rec) => {
                *self.recorder.lock().unwrap_or_else(|e| e.into_inner()) = Some(rec);
                self.recording_started = Some(Instant::now());
            }
            Err(e) => {
                log::warn!("cannot start recording: {e:#}");
                self.capture_notice = Some((
                    false,
                    format!("{}: {e}", tr(lang, "Record failed", "Lỗi quay")),
                    Instant::now(),
                ));
            }
        }
    }

    fn stop_recording(&mut self, ctx: Option<&egui::Context>) {
        self.recording_started = None;
        let Some(rec) = self
            .recorder
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        else {
            return;
        };
        let lang = self.settings.language;
        let tx = self.bg_tx.clone();
        let repaint = ctx.cloned();
        let _ = thread::Builder::new()
            .name("record-stop".into())
            .spawn(move || {
                let notice = match rec.stop() {
                    Ok(path) => {
                        let msg = format!(
                            "{}: {}",
                            tr(lang, "Saved video", "Đã lưu video"),
                            path.file_name().unwrap_or_default().to_string_lossy()
                        );
                        log::info!("recording saved: {}", path.display());
                        (true, msg)
                    }
                    Err(e) => {
                        log::warn!("recording stop failed: {e:#}");
                        (false, format!("{e}"))
                    }
                };
                let _ = tx.send(BgEvent::CaptureNotice(notice.0, notice.1));
                if let Some(r) = repaint {
                    r.request_repaint();
                }
            });
    }

    // game mode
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
        let now = Instant::now();
        let used = self.engine.key(name, pressed, now, &mut self.touches);
        self.engine.tick(now, &mut self.touches);
        if pressed {
            log::debug!("game key {name}{}", if used { "" } else { " (not mapped)" });
        }
        self.flush_touches();
    }

    // picture
    /// Size of the picture as the player sees it (rotated), in native pixels.
    fn view_size(&self) -> (f32, f32) {
        let [w, h] = self.native_size;
        if self.orientation.is_landscape() {
            (h as f32, w as f32)
        } else {
            (w as f32, h as f32)
        }
    }

    fn poll_frame(&mut self) {
        let Some(frames) = &self.frames else { return };
        let Some(frame) = frames.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let size = [frame.yuv.width, frame.yuv.height];
        self.last_frame = Some(frame.yuv);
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
        let (u, v) = (
            (pos.x - r.min.x) / r.width(),
            (pos.y - r.min.y) / r.height(),
        );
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
                Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    ..
                } => {
                    // Only on the picture itself, not on a panel or window above it.
                    let on_picture = ctx
                        .layer_id_at(pos)
                        .is_none_or(|l| l.order == egui::Order::Background);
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
                Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    ..
                } if self.mouse_down => {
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
        let toggle = self.engine.toggle_key();
        let (f1, game, r, h) = ctx.input(|i| {
            let game = i.events.iter().any(|e| matches!(e, Event::Key { key, pressed: true, repeat: false, physical_key, .. } if key_name(physical_key.unwrap_or(*key)) == toggle));
            let bare = !i.modifiers.any();
            (
                i.key_pressed(Key::F1),
                game,
                bare && i.key_pressed(Key::R),
                bare && i.key_pressed(Key::H),
            )
        });
        if f1 {
            self.settings.overlay = !self.settings.overlay;
        }
        if game && self.ready && self.capabilities.multi_touch {
            self.set_game_mode(ctx, true);
        }
        if r && self.capabilities.manual_rotate {
            let o = self.orientation.next();
            log::info!("orientation -> {o:?} (manual)");
            self.set_orientation(o);
        }
        if h && self.ready && !self.touches.is_down(0) {
            self.send_button(Button::Home);
        }
    }

    // UI
    fn toolbar(&mut self, ctx: &egui::Context) {
        let lang = self.settings.language;
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                let (dot, text) = if self.ready {
                    (crate::GOOD, self.status.clone())
                } else if self.status_is_error || self.fatal.is_some() {
                    (crate::BAD, self.status.clone())
                } else {
                    (crate::WARN, self.status.clone())
                };
                let (r, _) = ui.allocate_exact_size(Vec2::splat(12.0), Sense::hover());
                ui.painter().circle_filled(r.center(), 5.0, dot);
                let status_label = ui.label(RichText::new(text).strong());
                if let StatusSource::Connected { udid, .. } = &self.status_source {
                    status_label.on_hover_text(format!("ID: {udid}"));
                }
                if self.ready {
                    let ms = self
                        .decode_ms
                        .as_ref()
                        .map(|a| a.load(Ordering::Relaxed))
                        .unwrap_or(0);
                    let [w, h] = self.native_size;
                    let res = if w > 0 && h > 0 {
                        format!("{w}x{h} - ")
                    } else {
                        String::new()
                    };
                    let stats = if ms > 0 {
                        format!("{res}{} fps - {ms} ms", self.fps)
                    } else {
                        format!("{res}{} fps", self.fps)
                    };
                    ui.label(RichText::new(stats).weak());
                }

                let mut switch_target: Option<(DeviceKind, Option<String>)> = None;
                ui.separator();
                let iphone_selected = self.settings.device == DeviceKind::Iphone;
                if ui
                    .add(egui::Button::new("iPhone").selected(iphone_selected))
                    .on_hover_text(tr(lang, "Switch to USB iPhone", "Chuyển sang iPhone USB"))
                    .clicked()
                    && !iphone_selected
                {
                    switch_target = Some((DeviceKind::Iphone, None));
                }
                if self.android_devices.is_empty() {
                    let android_selected = self.settings.device == DeviceKind::Android;
                    if ui
                        .add(egui::Button::new("Android").selected(android_selected))
                        .on_hover_text(tr(lang, "Switch to Android ADB", "Chuyển sang Android ADB"))
                        .clicked()
                        && !android_selected
                    {
                        switch_target = Some((DeviceKind::Android, None));
                    }
                } else {
                    for dev in &self.android_devices {
                        let selected = self.settings.device == DeviceKind::Android
                            && (self.settings.android_serial.as_deref()
                                == Some(dev.serial.as_str())
                                || (self.settings.android_serial.is_none()
                                    && self.android_devices.first().map(|d| d.serial.as_str())
                                        == Some(dev.serial.as_str())));
                        let label = dev.model.as_deref().unwrap_or(&dev.serial);
                        if ui
                            .add(egui::Button::new(label).selected(selected))
                            .on_hover_text(format!("Android: {}", dev.serial))
                            .clicked()
                            && !selected
                        {
                            switch_target = Some((DeviceKind::Android, Some(dev.serial.clone())));
                        }
                    }
                }
                if ui
                    .small_button(tr(lang, "Scan", "Quét"))
                    .on_hover_text(tr(
                        lang,
                        "Refresh connected Android devices",
                        "Làm mới danh sách máy Android",
                    ))
                    .clicked()
                {
                    self.refresh_android_devices(ctx);
                }
                if let Some((kind, serial)) = switch_target {
                    self.settings.device = kind;
                    if kind == DeviceKind::Android {
                        self.settings.android_serial = serial;
                    }
                    self.restart_backend(ctx);
                }

                ui.separator();
                ui.toggle_value(
                    &mut self.show_continuity,
                    tr(lang, "Continuity", "Continuity"),
                )
                .on_hover_text(tr(
                    lang,
                    "Kryvanta Continuity: Drop files, sync clipboard, or open Olyvexis/Lunixis/iDesk",
                    "Kryvanta Continuity: Gửi tệp, đồng bộ clipboard hoặc mở Olyvexis/Lunixis/iDesk",
                ));

                let mut next_profile: Option<Option<String>> = None;
                egui::ComboBox::from_id_salt("toolbar_profile")
                    .selected_text(&self.engine.profile().name)
                    .width(150.0)
                    .show_ui(ui, |ui| {
                        let is_default = self.settings.profile_path.is_none();
                        if ui
                            .selectable_label(
                                is_default,
                                tr(lang, "Free Fire (Default)", "Free Fire (Mặc định)"),
                            )
                            .clicked()
                        {
                            next_profile = Some(None);
                        }
                        for (id, label) in [
                            ("builtin:pubg", "PUBG Mobile"),
                            ("builtin:codm", "Call of Duty: Mobile"),
                        ] {
                            let active = self.settings.profile_path.as_deref() == Some(id);
                            if ui.selectable_label(active, label).clicked() {
                                next_profile = Some(Some(id.into()));
                            }
                        }
                        for (name, path) in &self.saved_profiles {
                            let active =
                                self.settings.profile_path.as_deref() == Some(path.as_str());
                            if ui.selectable_label(active, name).clicked() {
                                next_profile = Some(Some(path.clone()));
                            }
                        }
                    });
                if let Some(p) = next_profile {
                    self.apply_profile(p);
                }

                if self.status_is_error || self.fatal.is_some() {
                    ui.toggle_value(
                        &mut self.show_log,
                        RichText::new(tr(lang, "Log", "Nhật ký")).color(crate::WARN),
                    );
                }
                let settings_before = self.show_settings;
                ui.toggle_value(&mut self.show_settings, tr(lang, "Settings", "Cài đặt"));
                if !settings_before && self.show_settings {
                    self.refresh_saved_profiles();
                }
                if let UpdateState::Available { version, url } = &self.update_state
                    && self.settings.dismissed_update_version.as_deref() != Some(version.as_str())
                {
                    let version = version.clone();
                    let url = url.clone();
                    let label = format!("{} v{version}", tr(lang, "Update", "Cập nhật"));
                    if ui
                        .add(
                            egui::Button::new(RichText::new(label).color(Color32::WHITE).strong())
                                .fill(crate::ACCENT),
                        )
                        .clicked()
                    {
                        ctx.open_url(egui::OpenUrl::new_tab(&url));
                    }
                    if ui
                        .small_button("x")
                        .on_hover_text(tr(lang, "Dismiss", "Ẩn thông báo"))
                        .clicked()
                    {
                        self.settings.dismissed_update_version = Some(version);
                    }
                }
                let editing = self.editor.is_some();
                if ui
                    .add(egui::Button::new(tr(lang, "Edit keys", "Sửa phím")).selected(editing))
                    .on_hover_text(tr(
                        lang,
                        "Place buttons on the screen and assign keys",
                        "Tự đặt nút lên màn hình và gán phím",
                    ))
                    .clicked()
                {
                    if editing {
                        self.editor = None;
                    } else {
                        self.set_game_mode(ctx, false);
                        self.lift_all();
                        self.editor =
                            Some(editor::Editor::new(self.engine.profile().clone(), lang));
                    }
                }
                ui.separator();
                if ui
                    .add_enabled(self.ready, egui::Button::new("Home"))
                    .on_hover_text(tr(lang, "Home button (H)", "Nút Home (phím H)"))
                    .clicked()
                {
                    self.send_button(Button::Home);
                }
                if self.capabilities.hardware_buttons {
                    if ui
                        .add_enabled(self.ready, egui::Button::new(tr(lang, "Lock", "Khoá")))
                        .on_hover_text(tr(lang, "Lock / Power button", "Nút Khoá / Nguồn"))
                        .clicked()
                    {
                        self.send_button(Button::Lock);
                    }
                    if ui
                        .add_enabled(self.ready, egui::Button::new("Vol+"))
                        .on_hover_text(tr(lang, "Volume Up", "Tăng âm lượng"))
                        .clicked()
                    {
                        self.send_button(Button::VolumeUp);
                    }
                    if ui
                        .add_enabled(self.ready, egui::Button::new("Vol-"))
                        .on_hover_text(tr(lang, "Volume Down", "Giảm âm lượng"))
                        .clicked()
                    {
                        self.send_button(Button::VolumeDown);
                    }
                }
                if self.capabilities.android_nav {
                    if ui
                        .add_enabled(self.ready, egui::Button::new(tr(lang, "Back", "Quay lại")))
                        .on_hover_text(tr(lang, "Android Back button", "Nút Quay lại Android"))
                        .clicked()
                    {
                        self.send_button(Button::Back);
                    }
                    if ui
                        .add_enabled(
                            self.ready,
                            egui::Button::new(tr(lang, "Recents", "Đa nhiệm")),
                        )
                        .on_hover_text(tr(
                            lang,
                            "Android Recents / App switcher",
                            "Nút Đa nhiệm Android",
                        ))
                        .clicked()
                    {
                        self.send_button(Button::Recents);
                    }
                }
                if self.capabilities.audio {
                    let audio_on = self.settings.android_audio;
                    if ui
                        .add_enabled(
                            self.ready,
                            egui::Button::new(tr(
                                lang,
                                if audio_on { "Audio" } else { "Muted" },
                                if audio_on { "Âm thanh" } else { "Tắt tiếng" },
                            ))
                            .selected(audio_on),
                        )
                        .on_hover_text(tr(
                            lang,
                            "Stream Android audio over USB (and include in MP4 recordings)",
                            "Truyền âm thanh Android qua USB (và thu vào video MP4)",
                        ))
                        .clicked()
                    {
                        self.apply_android_audio(!audio_on);
                    }
                }
                if self.capabilities.screen_power
                    && ui
                        .add_enabled(
                            self.ready,
                            egui::Button::new(tr(
                                lang,
                                if self.screen_off {
                                    "Screen on"
                                } else {
                                    "Screen off"
                                },
                                if self.screen_off {
                                    "Bật màn hình"
                                } else {
                                    "Tắt màn hình"
                                },
                            ))
                            .selected(self.screen_off),
                        )
                        .on_hover_text(tr(
                            lang,
                            "Turn phone display off while mirroring (automatically turns back on on disconnect)",
                            "Tắt màn hình điện thoại khi đang mirror (tự bật lại khi ngắt kết nối)",
                        ))
                        .clicked()
                {
                    self.screen_off = !self.screen_off;
                    self.send_control(DeviceControl::SetScreenPower(!self.screen_off));
                }
                if self.capabilities.manual_rotate
                    && ui
                        .add_enabled(self.ready, egui::Button::new(tr(lang, "Rotate", "Xoay")))
                        .on_hover_text(tr(
                            lang,
                            "Rotate the iPhone picture (R)",
                            "Xoay hình iPhone bằng tay (phím R)",
                        ))
                        .clicked()
                {
                    let o = self.orientation.next();
                    self.set_orientation(o);
                }
                if ui
                    .add_enabled(
                        self.ready && self.last_frame.is_some(),
                        egui::Button::new(tr(lang, "Shot", "Chụp")),
                    )
                    .on_hover_text(tr(
                        lang,
                        "Save PNG screenshot to Pictures/Mirrovex",
                        "Lưu ảnh PNG vào Pictures/Mirrovex",
                    ))
                    .clicked()
                {
                    self.take_screenshot(ctx);
                }
                let rec_label = if let Some(started) = self.recording_started {
                    let secs = started.elapsed().as_secs();
                    RichText::new(format!(
                        "{} {:02}:{:02}",
                        tr(lang, "Stop", "Dừng"),
                        secs / 60,
                        secs % 60
                    ))
                    .color(crate::BAD)
                    .strong()
                } else {
                    RichText::new(tr(lang, "Rec", "Quay"))
                };
                if ui
                    .add_enabled(
                        self.ready || self.recording_started.is_some(),
                        egui::Button::new(rec_label).selected(self.recording_started.is_some()),
                    )
                    .on_hover_text(tr(
                        lang,
                        "Record MP4 video to Pictures/Mirrovex",
                        "Quay video MP4 vào Pictures/Mirrovex",
                    ))
                    .clicked()
                {
                    self.toggle_recording(ctx);
                }
                ui.toggle_value(
                    &mut self.settings.overlay,
                    tr(lang, "Key positions", "Vị trí phím"),
                )
                .on_hover_text(tr(
                    lang,
                    "Show mapped key positions in game mode (F1)",
                    "Trong chế độ game: hiện vòng tròn ở vị trí mỗi phím (F1)",
                ));
                let mut game = self.game_mode;
                let label = RichText::new(tr(lang, "Game mode", "Chế độ game")).strong();
                let toggle = mv_keymap::short_label(self.engine.toggle_key());
                let game_btn = ui
                    .add_enabled(
                        self.ready && self.capabilities.multi_touch,
                        egui::Button::new(label).selected(game),
                    )
                    .on_hover_text(format!(
                        "{}\n{} {toggle}; {} Esc",
                        tr(
                            lang,
                            "Capture mouse: mouse moves camera, keys press game buttons.",
                            "Khoá chuột vào cửa sổ: chuột điều khiển camera, bàn phím bấm nút game."
                        ),
                        tr(lang, "Toggle:", "Bật/tắt:"),
                        tr(lang, "Exit:", "Thoát:")
                    ));
                if game_btn.clicked() {
                    game = !game;
                    self.set_game_mode(ctx, game);
                }
                if let Some((ok, msg, _)) = &self.capture_notice {
                    let color = if *ok { crate::GOOD } else { crate::BAD };
                    ui.label(RichText::new(msg).small().color(color));
                }
            });
        });
    }

    fn settings_window(&mut self, ctx: &egui::Context) {
        let lang = self.settings.language;
        let mut open = self.show_settings;
        egui::Window::new(tr(lang, "Settings", "Cài đặt"))
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_width(340.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical()
                    .max_height(460.0)
                    .show(ui, |ui| {
                        egui::ComboBox::from_label("Language / Ngôn ngữ")
                    .selected_text(match self.settings.language {
                        Language::English => "English",
                        Language::Vietnamese => "Tiếng Việt",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.settings.language,
                            Language::English,
                            "English",
                        );
                        ui.selectable_value(
                            &mut self.settings.language,
                            Language::Vietnamese,
                            "Tiếng Việt",
                        );
                    });
                if self.settings.language != lang {
                    self.status = self.status_source.text(self.settings.language);
                    if let Some(editor) = self.editor.as_mut() {
                        editor.set_language(self.settings.language);
                    }
                }
                ui.heading(tr(lang, "Device", "Thiết bị"));
                let prev_device = self.settings.device;
                egui::ComboBox::from_label(tr(lang, "Platform", "Nền tảng"))
                    .selected_text(match self.settings.device {
                        DeviceKind::Iphone => "iPhone",
                        DeviceKind::Android => "Android",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.settings.device,
                            DeviceKind::Iphone,
                            "iPhone",
                        );
                        ui.selectable_value(
                            &mut self.settings.device,
                            DeviceKind::Android,
                            "Android",
                        );
                    });
                if self.settings.device == DeviceKind::Android && prev_device != DeviceKind::Android {
                    self.refresh_android_devices(ctx);
                }
                if self.settings.device == DeviceKind::Iphone {
                    ui.checkbox(
                        &mut self.settings.iphone_wifi,
                        tr(
                            lang,
                            "Allow iPhone over Wi-Fi (plug USB once to enable)",
                            "Cho phép iPhone qua Wi-Fi (cắm USB 1 lần để bật)",
                        ),
                    );
                    ui.checkbox(
                        &mut self.settings.clipboard_sync,
                        tr(
                            lang,
                            "Sync clipboard (iPhone <-> PC)",
                            "Đồng bộ clipboard (iPhone <-> PC)",
                        ),
                    );
                    ui.label(
                        RichText::new(tr(
                            lang,
                            "iOS 27+ Engine 3.1: 60 fps HEVC with RTCP Frame ACK/RCTL anti-smearing, Wi-Fi, 2-way clipboard, and 5-finger HID.",
                            "iOS 27+ Engine 3.1: HEVC 60 fps có RTCP Frame ACK/RCTL chống vỡ hình, Wi-Fi, clipboard 2 chiều và HID 5 ngón.",
                        ))
                        .small()
                        .weak(),
                    );
                }
                if self.settings.device == DeviceKind::Android {
                    let wifi_before = self.settings.android_wifi;
                    ui.checkbox(
                        &mut self.settings.android_wifi,
                        tr(lang, "Allow ADB over Wi-Fi", "Cho phép ADB qua Wi-Fi"),
                    );
                    if self.settings.android_wifi != wifi_before {
                        self.refresh_android_devices(ctx);
                        if self.settings.android_wifi {
                            self.scan_android_mdns(ctx);
                        }
                    }
                    if self.settings.android_wifi {
                        ui.indent("android_wifi_pair", |ui| {
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.android_pair_addr)
                                        .hint_text("IP:Port")
                                        .desired_width(135.0),
                                );
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.android_pair_code)
                                        .hint_text("Code")
                                        .desired_width(60.0),
                                );
                                if ui
                                    .add_enabled(
                                        !self.android_wifi_busy,
                                        egui::Button::new(tr(lang, "Pair", "Ghép")).small(),
                                    )
                                    .clicked()
                                {
                                    let addr = self.android_pair_addr.clone();
                                    let code = self.android_pair_code.clone();
                                    self.pair_android_wifi(ctx, addr, code);
                                }
                                if ui
                                    .add_enabled(
                                        !self.android_wifi_busy,
                                        egui::Button::new(tr(lang, "Connect", "Nối")).small(),
                                    )
                                    .clicked()
                                {
                                    let addr = self.android_pair_addr.clone();
                                    self.connect_android_wifi(ctx, addr);
                                }
                            });
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        !self.android_wifi_busy,
                                        egui::Button::new(tr(lang, "Scan LAN", "Quét LAN")).small(),
                                    )
                                    .clicked()
                                {
                                    self.scan_android_mdns(ctx);
                                }
                                if ui
                                    .add_enabled(
                                        !self.android_wifi_busy,
                                        egui::Button::new(tr(
                                            lang,
                                            "USB -> Wi-Fi (5555)",
                                            "USB -> Wi-Fi (5555)",
                                        ))
                                        .small(),
                                    )
                                    .on_hover_text(tr(
                                        lang,
                                        "Enable ADB TCP/IP 5555 on the plugged USB Android and connect over Wi-Fi",
                                        "Bật ADB TCP/IP 5555 trên máy Android đang cắm USB và tự nối qua Wi-Fi",
                                    ))
                                    .clicked()
                                {
                                    self.switch_android_usb_to_wifi(ctx);
                                }
                            });
                            let mut click_connect: Option<String> = None;
                            let mut click_fill: Option<String> = None;
                            for svc in &self.android_mdns {
                                ui.horizontal(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "{} ({})",
                                            svc.address,
                                            if svc.is_pairing() { "pair" } else { "connect" }
                                        ))
                                        .monospace()
                                        .small(),
                                    );
                                    if svc.is_pairing() {
                                        if ui
                                            .small_button(tr(lang, "Use", "Chọn"))
                                            .clicked()
                                        {
                                            click_fill = Some(svc.address.clone());
                                        }
                                    } else if ui
                                        .add_enabled(
                                            !self.android_wifi_busy,
                                            egui::Button::new(tr(lang, "Connect", "Nối")).small(),
                                        )
                                        .clicked()
                                    {
                                        click_connect = Some(svc.address.clone());
                                    }
                                });
                            }
                            if let Some(addr) = click_fill {
                                self.android_pair_addr = addr;
                            }
                            if let Some(addr) = click_connect {
                                self.connect_android_wifi(ctx, addr);
                            }
                            if let Some((ok, msg)) = &self.android_wifi_status {
                                ui.label(
                                    RichText::new(msg)
                                        .small()
                                        .color(if *ok { crate::GOOD } else { crate::BAD }),
                                );
                            }
                        });
                    }
                    ui.checkbox(
                        &mut self.settings.android_hevc,
                        tr(
                            lang,
                            "Use H.265 (HEVC) video codec (lower Wi-Fi bitrate)",
                            "Dùng codec video H.265 (HEVC - nhẹ mạng Wi-Fi hơn)",
                        ),
                    );
                    let mut audio_on = self.settings.android_audio;
                    if ui
                        .checkbox(
                            &mut audio_on,
                            tr(
                                lang,
                                "Stream Android audio over USB",
                                "Truyền âm thanh Android qua USB",
                            ),
                        )
                        .changed()
                    {
                        self.apply_android_audio(audio_on);
                    }
                    ui.checkbox(
                        &mut self.settings.clipboard_sync,
                        tr(
                            lang,
                            "Sync clipboard (Android <-> PC)",
                            "Đồng bộ clipboard (Android <-> PC)",
                        ),
                    );
                    let selected_label = match self.settings.android_serial.as_deref() {
                        None => {
                            tr(lang, "Auto (first available)", "Tự động (máy đầu tiên)").to_string()
                        }
                        Some(serial) => self
                            .android_devices
                            .iter()
                            .find(|d| d.serial == serial)
                            .map(|d| {
                                if let Some(m) = &d.model {
                                    format!("{m} ({})", d.serial)
                                } else {
                                    d.serial.clone()
                                }
                            })
                            .unwrap_or_else(|| serial.to_string()),
                    };
                    ui.horizontal(|ui| {
                        egui::ComboBox::from_label(tr(lang, "Android device", "Máy Android"))
                            .selected_text(selected_label)
                            .width(180.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.settings.android_serial,
                                    None,
                                    tr(lang, "Auto (first available)", "Tự động (máy đầu tiên)"),
                                );
                                for dev in &self.android_devices {
                                    let label = match &dev.model {
                                        Some(m) => format!(
                                            "{m} ({}{})",
                                            dev.serial,
                                            if dev.is_wifi { ", Wi-Fi" } else { "" }
                                        ),
                                        None => dev.serial.clone(),
                                    };
                                    ui.selectable_value(
                                        &mut self.settings.android_serial,
                                        Some(dev.serial.clone()),
                                        label,
                                    );
                                }
                            });
                        if ui.small_button(tr(lang, "Refresh", "Làm mới")).clicked() {
                            self.refresh_android_devices(ctx);
                        }
                    });
                    ui.label(
                        RichText::new(tr(
                            lang,
                            "Engine 3.1 streams 60 fps H.264/H.265 with GPU YUV420p shader, USB audio, Wireless Debugging, and 5-finger multi-touch.",
                            "Engine 3.1 truyền H.264/H.265 60 fps với shader GPU YUV420p, âm thanh USB, Wireless Debugging và đa điểm 5 ngón.",
                        ))
                        .small()
                        .weak(),
                    );
                }
                if self.settings.device != self.device_running
                    || self.settings.iphone_wifi != self.iphone_wifi_running
                    || (self.settings.device == DeviceKind::Iphone
                        && self.settings.clipboard_sync != self.iphone_clipboard_running)
                    || self.settings.android_wifi != self.android_wifi_running
                    || self.settings.android_hevc != self.android_hevc_running
                    || self.settings.android_serial != self.android_serial_running
                {
                    self.restart_backend(ctx);
                }
                if let Some(pad) = &self.gamepad_name {
                    ui.label(
                        RichText::new(format!(
                            "{}: {pad}",
                            tr(lang, "Gamepad connected", "Tay cầm đã kết nối")
                        ))
                        .small()
                        .color(crate::GOOD),
                    );
                }
                ui.add_space(8.0);
                ui.heading(tr(lang, "Key profile", "Profile phím"));
                ui.label(RichText::new(&self.engine.profile().name).strong());
                ui.label(match self.settings.profile_path.as_deref() {
                    Some(p) if !p.starts_with("builtin:") => format!("File: {p}"),
                    _ => tr(lang, "Bundled profile", "Profile có sẵn trong app").into(),
                });
                ui.horizontal_wrapped(|ui| {
                    if ui.button(tr(lang, "Open JSON...", "Mở JSON...")).clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("Profile Mirrovex", &["json"])
                            .pick_file()
                    {
                        let path = path.display().to_string();
                        self.apply_profile(Some(path));
                    }
                    if ui
                        .button(tr(lang, "Export JSON...", "Xuất JSON..."))
                        .clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("Profile Mirrovex", &["json"])
                            .set_file_name("profile.json")
                            .save_file()
                    {
                        match editor::export_profile(self.engine.profile(), &path, lang) {
                            Ok(()) => self.profile_error = None,
                            Err(e) => self.profile_error = Some(e),
                        }
                    }
                    if ui.button(tr(lang, "Duplicate", "Nhân bản")).clicked() {
                        match editor::duplicate_profile(self.engine.profile(), lang) {
                            Ok(path) => {
                                self.refresh_saved_profiles();
                                self.apply_profile(Some(path.display().to_string()));
                            }
                            Err(e) => self.profile_error = Some(e),
                        }
                    }
                    if let Some(p) = self.settings.profile_path.clone()
                        && !p.starts_with("builtin:")
                        && ui
                            .button(RichText::new(tr(lang, "Delete", "Xoá")).color(crate::BAD))
                            .clicked()
                    {
                        match editor::delete_saved_profile(&PathBuf::from(&p)) {
                            Ok(()) => {
                                self.refresh_saved_profiles();
                                self.apply_profile(None);
                            }
                            Err(e) => self.profile_error = Some(e),
                        }
                    }
                    if self.settings.profile_path.is_some()
                        && ui.button(tr(lang, "Default", "Mặc định")).clicked()
                    {
                        self.apply_profile(None);
                    }
                });
                if let Some(e) = &self.profile_error {
                    ui.colored_label(crate::BAD, e);
                }
                ui.checkbox(
                    &mut self.settings.auto_switch_profile,
                    tr(
                        lang,
                        "Auto-switch profile per foreground Android app",
                        "Tự đổi profile theo ứng dụng Android đang mở",
                    ),
                );
                if let Some(pkg) = self.active_android_app.clone() {
                    ui.horizontal(|ui| {
                        ui.label(
                            RichText::new(format!(
                                "{}: {}",
                                tr(lang, "Active app", "App đang mở"),
                                short_package_label(&pkg)
                            ))
                            .small()
                            .weak(),
                        );
                        if ui
                            .small_button(tr(lang, "Bind to current profile", "Gắn profile này"))
                            .clicked()
                        {
                            let target = self
                                .settings
                                .profile_path
                                .clone()
                                .unwrap_or_else(|| "builtin:freefire".into());
                            self.settings.app_profiles.insert(pkg, target);
                        }
                    });
                }

                ui.add_space(8.0);
                ui.heading(tr(lang, "Camera (mouse)", "Camera (chuột)"));
                let mut changed = ui
                    .add(
                        egui::Slider::new(&mut self.settings.camera_scale, 0.1..=8.0)
                            .logarithmic(true)
                            .text(tr(lang, "Sensitivity", "Độ nhạy")),
                    )
                    .changed();
                changed |= ui
                    .add(
                        egui::Slider::new(&mut self.settings.camera_y_scale, 0.2..=3.0)
                            .logarithmic(true)
                            .text(tr(lang, "Vertical scale (Y)", "Tỉ lệ trục dọc (Y)")),
                    )
                    .changed();
                changed |= ui
                    .add(
                        egui::Slider::new(&mut self.settings.ads_scale, 0.2..=2.0)
                            .logarithmic(true)
                            .text(tr(lang, "ADS sensitivity", "Độ nhạy khi ngắm (ADS)")),
                    )
                    .changed();
                ui.horizontal(|ui| {
                    changed |= ui
                        .checkbox(
                            &mut self.settings.invert_x,
                            tr(lang, "Invert horizontal", "Đảo trục ngang"),
                        )
                        .changed();
                    changed |= ui
                        .checkbox(
                            &mut self.settings.invert_y,
                            tr(lang, "Invert vertical", "Đảo trục dọc"),
                        )
                        .changed();
                });
                if ui.small_button(tr(lang, "Defaults", "Mặc định")).clicked() {
                    let d = Settings::default();
                    (
                        self.settings.camera_scale,
                        self.settings.camera_y_scale,
                        self.settings.ads_scale,
                        self.settings.invert_x,
                        self.settings.invert_y,
                    ) = (
                        d.camera_scale,
                        d.camera_y_scale,
                        d.ads_scale,
                        d.invert_x,
                        d.invert_y,
                    );
                    changed = true;
                }
                if changed {
                    self.apply_camera_tuning();
                }

                ui.add_space(8.0);
                ui.heading(tr(lang, "Picture", "Hình ảnh"));
                egui::ComboBox::from_label(tr(lang, "Quality", "Độ nét"))
                    .selected_text(self.settings.quality.label(lang))
                    .show_ui(ui, |ui| {
                        for q in [
                            Quality::Fast,
                            Quality::Low,
                            Quality::Medium,
                            Quality::Native,
                        ] {
                            ui.selectable_value(&mut self.settings.quality, q, q.label(lang));
                        }
                    });
                ui.checkbox(
                    &mut self.settings.hw_decode,
                    tr(lang, "GPU decoding (HW)", "Giải mã bằng GPU (HW)"),
                )
                .on_hover_text(tr(
                    lang,
                    "Turn off on Windows to reduce GPU readback latency; turn on for slower CPUs",
                    "Tắt trên Windows để giảm trễ đọc ngược GPU; bật nếu CPU yếu",
                ));
                if self.settings.quality != self.quality_running
                    || self.settings.hw_decode != self.hw_decode_running
                {
                    self.restart_backend(ctx);
                }
                if self.native_size[0] > 0 {
                    ui.label(
                        RichText::new(format!(
                            "{} {}×{}",
                            tr(lang, "Decoding", "Đang giải mã"),
                            self.native_size[0],
                            self.native_size[1]
                        ))
                        .weak(),
                    );
                }
                ui.add(
                    egui::Slider::new(&mut self.settings.overlay_opacity, 0.2_f32..=1.0_f32)
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                        .text(tr(lang, "Overlay opacity", "Độ rõ nút bấm")),
                );
                ui.checkbox(
                    &mut self.settings.hide_bar_in_game_mode,
                    tr(
                        lang,
                        "Hide top bar in game mode",
                        "Ẩn toolbar khi vào Game mode",
                    ),
                );
                ui.checkbox(
                    &mut self.settings.show_hud,
                    tr(
                        lang,
                        "Show Engine 3.0 Telemetry HUD overlay",
                        "Hiện HUD thông số Engine 3.0",
                    ),
                );

                ui.add_space(8.0);
                ui.heading(tr(lang, "Shortcuts", "Phím tắt"));
                egui::Grid::new("keys")
                    .num_columns(2)
                    .spacing([16.0, 2.0])
                    .show(ui, |ui| {
                        let toggle = mv_keymap::short_label(self.engine.toggle_key());
                        for (k, v) in [
                            (
                                toggle.as_str(),
                                tr(lang, "Toggle game mode", "Bật/tắt chế độ game"),
                            ),
                            ("Esc", tr(lang, "Leave game mode", "Thoát chế độ game")),
                            (
                                "F1",
                                tr(lang, "Show/hide key positions", "Hiện/ẩn vị trí phím"),
                            ),
                            (
                                "R / H",
                                tr(
                                    lang,
                                    "Rotate / Home (outside game mode)",
                                    "Xoay hình / Home (ngoài chế độ game)",
                                ),
                            ),
                            (
                                tr(lang, "Click, drag", "Click, kéo"),
                                tr(
                                    lang,
                                    "Tap, swipe (outside game mode)",
                                    "Chạm, vuốt (ngoài chế độ game)",
                                ),
                            ),
                        ] {
                            ui.label(RichText::new(k).monospace());
                            ui.label(v);
                            ui.end_row();
                        }
                    });

                ui.add_space(8.0);
                ui.heading(tr(lang, "Updates", "Cập nhật"));
                ui.horizontal(|ui| {
                    ui.label(format!(
                        "{} v{}",
                        tr(lang, "Current:", "Hiện tại:"),
                        env!("CARGO_PKG_VERSION")
                    ));
                    let checking = matches!(self.update_state, UpdateState::Checking);
                    if ui
                        .add_enabled(
                            !checking,
                            egui::Button::new(tr(lang, "Check for updates", "Kiểm tra cập nhật")),
                        )
                        .clicked()
                    {
                        self.update_state = UpdateState::Checking;
                        self.update_check_was_auto = false;
                        self.update_rx = Some(update::check_latest(ctx.clone()));
                    }
                });
                ui.checkbox(
                    &mut self.settings.auto_check_updates,
                    tr(
                        lang,
                        "Check automatically on launch (hourly)",
                        "Tự động kiểm tra khi mở app (mỗi giờ)",
                    ),
                );
                match &self.update_state {
                    UpdateState::Idle => {}
                    UpdateState::Checking => {
                        ui.label(tr(
                            lang,
                            "Checking GitHub Releases...",
                            "Đang kiểm tra GitHub Releases...",
                        ));
                    }
                    UpdateState::UpToDate => {
                        ui.colored_label(
                            crate::GOOD,
                            tr(
                                lang,
                                "You are on the latest version.",
                                "Bạn đang dùng bản mới nhất.",
                            ),
                        );
                    }
                    UpdateState::Available { version, url } => {
                        let link_label = format!(
                            "{} v{version}",
                            tr(lang, "New version available:", "Có bản mới:")
                        );
                        if ui
                            .link(RichText::new(link_label).color(crate::ACCENT_LIGHT))
                            .clicked()
                        {
                            ctx.open_url(egui::OpenUrl::new_tab(url));
                        }
                    }
                    UpdateState::Error(e) => {
                        ui.colored_label(
                            crate::WARN,
                            format!("{}: {e}", tr(lang, "Check failed", "Kiểm tra lỗi")),
                        );
                    }
                }
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.checkbox(
                        &mut self.show_log,
                        tr(lang, "Show diagnostic log", "Hiện log diagnostics"),
                    );
                    if ui
                        .button(tr(lang, "Copy diagnostics", "Sao chép diagnostics"))
                        .clicked()
                    {
                        let report = self.build_diagnostics_report();
                        ctx.copy_text(report);
                        self.diag_copied = true;
                    }
                    if ui
                        .button(tr(lang, "Report a bug on GitHub", "Báo bug trên GitHub"))
                        .clicked()
                    {
                        ctx.open_url(egui::OpenUrl::new_tab(crash::bug_report_url()));
                    }
                });
                if self.diag_copied {
                    ui.colored_label(
                        crate::GOOD,
                        tr(lang, "Diagnostics copied.", "Đã sao chép diagnostics."),
                    );
                }
                ui.add_space(6.0);
                ui.separator();
                ui.vertical_centered(|ui| {
                    ui.small(
                        RichText::new(format!("Mirrovex {} - Kryvanta", env!("CARGO_PKG_VERSION")))
                            .color(crate::DIM),
                    );
                });
                    });
            });
        self.show_settings = open;
    }

    fn build_diagnostics_report(&self) -> String {
        let recent_logs: Vec<String> = self
            .logs
            .snapshot()
            .into_iter()
            .rev()
            .take(25)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|(_, line)| line)
            .collect();
        format!(
            "Mirrovex: v{}\nHost: {} ({})\nDevice mode: {:?} (Wi-Fi ADB: {})\nStatus: {}\nVideo: {}x{}, {} fps, quality={:?}, hw_decode={}\nMulti-touch: {}\n\nRecent log:\n{}",
            env!("CARGO_PKG_VERSION"),
            std::env::consts::OS,
            std::env::consts::ARCH,
            self.device_running,
            self.android_wifi_running,
            self.status,
            self.native_size[0],
            self.native_size[1],
            self.fps,
            self.quality_running,
            self.hw_decode_running,
            self.capabilities.multi_touch,
            recent_logs.join("\n")
        )
    }

    fn apply_profile(&mut self, path: Option<String>) {
        match load_profile(path.as_deref(), self.settings.language) {
            Ok(p) => {
                log::info!("profile: {}", p.name);
                self.lift_all();
                self.engine = Engine::new(p);
                self.apply_camera_tuning();
                self.engine
                    .set_orientation(self.orientation, &mut self.touches);
                self.update_aspect();
                self.settings.profile_path = path;
                self.profile_error = None;
            }
            Err(e) => self.profile_error = Some(e),
        }
    }

    fn editor_panel(&mut self, ctx: &egui::Context) {
        let Some(ed) = self.editor.as_mut() else {
            return;
        };
        ed.set_language(self.settings.language);
        let mut action = editor::Action::None;
        egui::SidePanel::right("editor")
            .resizable(false)
            .exact_width(300.0)
            .show(ctx, |ui| {
                action = ed.panel(ui);
            });
        match action {
            editor::Action::None => {}
            editor::Action::Cancel => self.editor = None,
            editor::Action::Save(profile) => {
                match editor::save_profile(&profile, self.settings.language) {
                    Ok(path) => {
                        let path = path.display().to_string();
                        log::info!("profile saved: {path}");
                        self.refresh_saved_profiles();
                        self.apply_profile(Some(path));
                        self.editor = None;
                    }
                    Err(e) => {
                        log::warn!("save profile: {e}");
                        if let Some(ed) = self.editor.as_mut() {
                            ed.set_error(e);
                        }
                    }
                }
            }
        }
    }

    fn log_panel(&mut self, ctx: &egui::Context) {
        if !self.show_log {
            return;
        }
        egui::TopBottomPanel::bottom("log")
            .resizable(true)
            .default_height(160.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(tr(self.settings.language, "Log", "Nhật ký")).strong());
                    ui.label(
                        RichText::new(logbuf::log_path().display().to_string())
                            .weak()
                            .small(),
                    );
                    if ui
                        .small_button(tr(self.settings.language, "Copy", "Chép"))
                        .on_hover_text(tr(
                            self.settings.language,
                            "Copy log for a bug report",
                            "Chép nhật ký để gửi báo lỗi",
                        ))
                        .clicked()
                    {
                        let text: Vec<String> =
                            self.logs.snapshot().into_iter().map(|(_, l)| l).collect();
                        ctx.copy_text(text.join("\n"));
                    }
                });
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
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

    fn continuity_window(&mut self, ctx: &egui::Context) {
        if !self.show_continuity {
            return;
        }
        let lang = self.settings.language;
        let mut open = self.show_continuity;
        egui::Window::new("Kryvanta Continuity")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .default_width(360.0)
            .show(ctx, |ui| {
                ui.label(
                    RichText::new(tr(
                        lang,
                        "Connect to Olyvexis, Lunixis, or iDesk on your LAN or USB tunnel.",
                        "Kết nối tới Olyvexis, Lunixis hoặc iDesk qua mạng LAN hoặc USB.",
                    ))
                    .small()
                    .weak(),
                );
                ui.add_space(6.0);
                egui::Grid::new("continuity_grid")
                    .num_columns(2)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        ui.label(tr(lang, "Host / IP", "Địa chỉ IP"));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings.continuity_host)
                                .desired_width(190.0),
                        );
                        ui.end_row();

                        ui.label(tr(lang, "Port", "Cổng"));
                        ui.horizontal(|ui| {
                            ui.add(
                                egui::DragValue::new(&mut self.settings.continuity_port)
                                    .range(1..=65535),
                            );
                            if ui.small_button("8080").clicked() {
                                self.settings.continuity_port = 8080;
                            }
                            if ui.small_button("8443").clicked() {
                                self.settings.continuity_port = 8443;
                            }
                        });
                        ui.end_row();

                        ui.label(tr(lang, "Session PIN", "Mã PIN"));
                        ui.add(
                            egui::TextEdit::singleline(&mut self.settings.continuity_pin)
                                .hint_text("6-digit PIN")
                                .desired_width(120.0),
                        );
                        ui.end_row();
                    });

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !self.continuity_busy,
                            egui::Button::new(tr(lang, "Probe Peer", "Tìm thiết bị")),
                        )
                        .clicked()
                    {
                        self.probe_continuity_peer(ctx);
                    }
                    if ui
                        .add_enabled(
                            !self.continuity_busy,
                            egui::Button::new(tr(lang, "Drop File...", "Gửi tệp...")),
                        )
                        .clicked()
                        && let Some(path) = rfd::FileDialog::new().pick_file()
                    {
                        self.drop_continuity_file(ctx, path);
                    }
                    if let Some(peer) = self.continuity_peer.clone()
                        && ui.button(tr(lang, "Open Desktop", "Mở Desktop")).clicked()
                    {
                        ctx.open_url(egui::OpenUrl::new_tab(
                            peer.web_url(&self.settings.continuity_pin),
                        ));
                    }
                });

                if let Some(peer) = &self.continuity_peer {
                    ui.add_space(8.0);
                    egui::Frame::new()
                        .fill(crate::RAISED)
                        .corner_radius(crate::R_SMALL)
                        .inner_margin(10.0)
                        .show(ui, |ui| {
                            ui.label(
                                RichText::new(format!(
                                    "{} v{} - {}",
                                    peer.app, peer.version, peer.device
                                ))
                                .strong()
                                .color(crate::GOOD),
                            );
                            if !peer.capabilities.is_empty() {
                                ui.label(
                                    RichText::new(peer.capabilities.join(" / ")).small().weak(),
                                );
                            }
                        });
                }

                ui.add_space(8.0);
                ui.label(tr(lang, "Push clipboard text", "Gửi văn bản clipboard"));
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.continuity_clip_input)
                            .hint_text(tr(
                                lang,
                                "Paste or type text...",
                                "Dán hoặc nhập văn bản...",
                            ))
                            .desired_width(220.0),
                    );
                    if ui
                        .add_enabled(
                            !self.continuity_busy && !self.continuity_clip_input.is_empty(),
                            egui::Button::new(tr(lang, "Send", "Gửi")),
                        )
                        .clicked()
                    {
                        let text = self.continuity_clip_input.clone();
                        self.push_continuity_clipboard(ctx, text);
                    }
                });

                if let Some((ok, msg)) = &self.continuity_status {
                    ui.add_space(6.0);
                    let color = if *ok { crate::GOOD } else { crate::BAD };
                    ui.label(RichText::new(msg).small().color(color));
                }
            });
        self.show_continuity = open;
    }

    fn probe_continuity_peer(&mut self, ctx: &egui::Context) {
        self.continuity_busy = true;
        self.continuity_status = Some((
            true,
            tr(
                self.settings.language,
                "Probing peer...",
                "Đang tìm thiết bị...",
            )
            .into(),
        ));
        let host = self.settings.continuity_host.clone();
        let port = self.settings.continuity_port;
        let tx = self.bg_tx.clone();
        let repaint = ctx.clone();
        let _ = thread::Builder::new()
            .name("continuity-probe".into())
            .spawn(move || {
                let res = continuity::probe_peer(&host, port).map_err(|e| format!("{e:#}"));
                let _ = tx.send(BgEvent::ContinuityProbe(res));
                repaint.request_repaint();
            });
    }

    fn drop_continuity_file(&mut self, ctx: &egui::Context, path: PathBuf) {
        self.continuity_busy = true;
        self.continuity_status = Some((
            true,
            tr(self.settings.language, "Sending file...", "Đang gửi tệp...").into(),
        ));
        let host = self.settings.continuity_host.clone();
        let port = self.settings.continuity_port;
        let pin = self.settings.continuity_pin.clone();
        let lang = self.settings.language;
        let tx = self.bg_tx.clone();
        let repaint = ctx.clone();
        let _ = thread::Builder::new()
            .name("continuity-drop".into())
            .spawn(move || {
                let res = match continuity::drop_file(&host, port, &pin, &path) {
                    Ok(name) => (
                        true,
                        format!("{}: {name}", tr(lang, "Dropped file", "Đã gửi tệp")),
                    ),
                    Err(e) => (false, format!("{e:#}")),
                };
                let _ = tx.send(BgEvent::ContinuityResult(res.0, res.1));
                repaint.request_repaint();
            });
    }

    fn push_continuity_clipboard(&mut self, ctx: &egui::Context, text: String) {
        self.continuity_busy = true;
        self.continuity_status = Some((
            true,
            tr(
                self.settings.language,
                "Pushing clipboard...",
                "Đang gửi clipboard...",
            )
            .into(),
        ));
        let host = self.settings.continuity_host.clone();
        let port = self.settings.continuity_port;
        let pin = self.settings.continuity_pin.clone();
        let lang = self.settings.language;
        let tx = self.bg_tx.clone();
        let repaint = ctx.clone();
        let _ = thread::Builder::new()
            .name("continuity-clip".into())
            .spawn(move || {
                let res = match continuity::push_clipboard(&host, port, &pin, &text) {
                    Ok(()) => (
                        true,
                        tr(lang, "Clipboard synced to peer", "Đã đồng bộ clipboard").into(),
                    ),
                    Err(e) => (false, format!("{e:#}")),
                };
                let _ = tx.send(BgEvent::ContinuityResult(res.0, res.1));
                repaint.request_repaint();
            });
    }

    fn picture(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(crate::PAGE))
            .show(ctx, |ui| {
                let avail = ui.max_rect();
                if let Some(msg) = &self.fatal {
                    let msg = msg.clone();
                    ui.allocate_new_ui(egui::UiBuilder::new().max_rect(avail.shrink(40.0)), |ui| {
                        ui.vertical_centered(|ui| {
                            ui.add_space(avail.height() * 0.25);
                            ui.label(
                                RichText::new(tr(
                                    self.settings.language,
                                    "Could not start",
                                    "Chưa chạy được",
                                ))
                                .size(22.0)
                                .color(crate::WARN),
                            );
                            ui.add_space(8.0);
                            ui.label(RichText::new(msg).size(15.0));
                            ui.add_space(12.0);
                            if ui
                                .button(tr(self.settings.language, "Retry", "Thử lại"))
                                .clicked()
                            {
                                self.start_backend(ctx);
                            }
                        });
                    });
                    self.video_rect = None;
                    return;
                }
                let (vw, vh) = self.view_size();
                let Some(frame) = self
                    .last_frame
                    .as_ref()
                    .filter(|_| vw > 0.0 && self.ready)
                    .map(Arc::clone)
                else {
                    if let Some(ed) = self.editor.as_mut() {
                        // No picture yet: edit on an empty landscape frame of the phone's shape.
                        let (vw, vh) = (2622.0, 1206.0);
                        let s = (avail.width() / vw).min(avail.height() / vh);
                        let rect =
                            Rect::from_center_size(avail.center(), Vec2::new(vw * s, vh * s));
                        ui.painter().rect_filled(
                            rect,
                            CornerRadius::same(crate::R_CARD),
                            crate::RAISED,
                        );
                        ui.painter().text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            tr(
                                self.settings.language,
                                "No device picture yet - you can still edit keys",
                                "Chưa có hình thiết bị - vẫn sửa phím được",
                            ),
                            FontId::proportional(16.0),
                            Color32::from_gray(120),
                        );
                        self.video_rect = Some(rect);
                        ed.picture_input(ui, rect);
                        ed.draw(ui.painter(), rect);
                    } else {
                        self.video_rect = None;
                        self.waiting_screen(ui, avail);
                    }
                    self.paint_drop_overlay(ctx, ui, avail);
                    return;
                };
                let s = (avail.width() / vw).min(avail.height() / vh);
                let rect = Rect::from_center_size(avail.center(), Vec2::new(vw * s, vh * s));
                self.video_rect = Some(rect);

                // Engine 3.0: GPU YUV420p -> RGB BT.709 shader + native orientation rotation.
                renderer::paint_yuv_frame(
                    ui.painter(),
                    rect,
                    Arc::clone(&self.yuv_renderer),
                    frame,
                    self.orientation,
                );

                if self.settings.show_hud && self.editor.is_none() {
                    let dec_ms = self
                        .decode_ms
                        .as_ref()
                        .map(|a| a.load(Ordering::Relaxed))
                        .unwrap_or(0);
                    let codec_tag = match self.device_running {
                        DeviceKind::Iphone => "HEVC",
                        DeviceKind::Android if self.android_hevc_running => "HEVC",
                        DeviceKind::Android => "H.264",
                    };
                    let mut parts = vec![
                        format!("Engine 3.1 {codec_tag}"),
                        format!("{} fps", self.fps),
                    ];
                    if let Some(enc) = self.encode_ms {
                        parts.push(format!("enc {enc} ms"));
                    }
                    if dec_ms > 0 {
                        parts.push(format!("dec {dec_ms} ms"));
                    }
                    if self.gamepad_name.is_some() {
                        parts.push("Pad".into());
                    }
                    if self.capabilities.audio && self.settings.android_audio {
                        parts.push("Audio".into());
                    }
                    if let Some(pkg) = self.active_android_app.as_deref() {
                        parts.push(short_package_label(pkg).into());
                    }
                    let hud_text = parts.join("  |  ");
                    let galley = ui.painter().layout_no_wrap(
                        hud_text,
                        FontId::monospace(11.5),
                        Color32::from_rgb(0xE8, 0xEE, 0xF8),
                    );
                    let pad = Vec2::new(14.0, 8.0);
                    let hud_rect = Rect::from_min_size(
                        Pos2::new(rect.left() + 10.0, rect.top() + 10.0),
                        galley.size() + pad,
                    );
                    ui.painter().rect_filled(
                        hud_rect,
                        CornerRadius::same(crate::R_SMALL),
                        crate::GLASS_BG,
                    );
                    ui.painter().rect_stroke(
                        hud_rect,
                        CornerRadius::same(crate::R_SMALL),
                        Stroke::new(1.0_f32, crate::GLASS_BORDER),
                        egui::StrokeKind::Inside,
                    );
                    ui.painter().galley(
                        hud_rect.min + pad / 2.0,
                        galley,
                        Color32::from_rgb(0xE8, 0xEE, 0xF8),
                    );
                }

                if let Some(ed) = self.editor.as_mut() {
                    ed.picture_input(ui, rect);
                    ed.draw(ui.painter(), rect);
                } else if self.settings.overlay && self.game_mode {
                    self.draw_markers(ui.painter(), rect);
                }
                if self.game_mode {
                    let toggle = mv_keymap::short_label(self.engine.toggle_key());
                    let text = format!(
                        "{} {toggle} {}",
                        tr(self.settings.language, "Game mode:", "Chế độ game:"),
                        tr(
                            self.settings.language,
                            "or Esc to release mouse",
                            "hoặc Esc để thả chuột"
                        )
                    );
                    let galley = ui.painter().layout_no_wrap(
                        text,
                        FontId::proportional(14.0),
                        Color32::WHITE,
                    );
                    let r = Rect::from_center_size(
                        Pos2::new(rect.center().x, rect.top() + 18.0),
                        galley.size() + Vec2::new(18.0, 8.0),
                    );
                    ui.painter().rect_filled(
                        r,
                        CornerRadius::same(crate::R_SMALL),
                        Color32::from_black_alpha(170),
                    );
                    ui.painter()
                        .galley(r.center() - galley.size() / 2.0, galley, Color32::WHITE);
                }
                self.paint_drop_overlay(ctx, ui, avail);
            });
    }

    fn paint_drop_overlay(&self, ctx: &egui::Context, ui: &mut egui::Ui, avail: Rect) {
        if self.device_running != DeviceKind::Android
            || ctx.input(|i| i.raw.hovered_files.is_empty())
        {
            return;
        }
        let box_rect = avail.shrink(24.0);
        ui.painter().rect_filled(
            box_rect,
            CornerRadius::same(crate::R_CARD),
            Color32::from_black_alpha(190),
        );
        ui.painter().rect_stroke(
            box_rect,
            CornerRadius::same(crate::R_CARD),
            Stroke::new(2.0_f32, crate::ACCENT),
            egui::StrokeKind::Inside,
        );
        ui.painter().text(
            box_rect.center(),
            Align2::CENTER_CENTER,
            tr(
                self.settings.language,
                "Drop .apk to install or files to push to /sdcard/Download",
                "Thả tệp .apk để cài hoặc tệp bất kỳ để chép vào /sdcard/Download",
            ),
            FontId::proportional(17.0),
            Color32::WHITE,
        );
    }

    fn handle_android_drop_and_paste(&mut self, ctx: &egui::Context) {
        let lang = self.settings.language;
        let serial = self
            .android_serial_running
            .clone()
            .or_else(|| self.settings.android_serial.clone());

        if self.device_running == DeviceKind::Android {
            let dropped = ctx.input(|i| i.raw.dropped_files.clone());
            for item in dropped {
                let Some(path) = item.path else {
                    continue;
                };
                let name = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("file")
                    .to_owned();
                let action = android::classify_dropped_path(&path);
                let pending_msg = match action {
                    android::DroppedAction::ApkInstall => {
                        format!("{} {name}...", tr(lang, "Installing", "Đang cài"))
                    }
                    android::DroppedAction::FilePush => {
                        format!("{} {name}...", tr(lang, "Pushing", "Đang gửi"))
                    }
                };
                self.capture_notice = Some((true, pending_msg, Instant::now()));

                let tx = self.bg_tx.clone();
                let repaint = ctx.clone();
                let serial_arg = serial.clone();
                let _ = thread::Builder::new()
                    .name("adb-drop".into())
                    .spawn(move || {
                        let notice =
                            match android::transfer_dropped_file(serial_arg.as_deref(), &path) {
                                Ok((android::DroppedAction::ApkInstall, file_name)) => (
                                    true,
                                    format!(
                                        "{}: {file_name}",
                                        tr(lang, "Installed APK", "Đã cài APK")
                                    ),
                                ),
                                Ok((android::DroppedAction::FilePush, file_name)) => (
                                    true,
                                    format!(
                                        "{}: /sdcard/Download/{file_name}",
                                        tr(lang, "Pushed file", "Đã chép tệp")
                                    ),
                                ),
                                Err(e) => (false, e),
                            };
                        let _ = tx.send(BgEvent::CaptureNotice(notice.0, notice.1));
                        repaint.request_repaint();
                    });
            }
        }

        if self.ready && !self.game_mode && self.editor.is_none() && !ctx.wants_keyboard_input() {
            let pasted = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    Event::Paste(s) if !s.is_empty() => Some(s.clone()),
                    _ => None,
                })
            });
            if let Some(text) = pasted {
                if self.capabilities.clipboard {
                    let chars = text.chars().count();
                    self.send_control(DeviceControl::SetClipboard { text, paste: true });
                    self.capture_notice = Some((
                        true,
                        format!(
                            "{} ({chars})",
                            tr(lang, "Pasted text to phone", "Đã dán chữ sang điện thoại")
                        ),
                        Instant::now(),
                    ));
                } else if self.device_running == DeviceKind::Android {
                    let tx = self.bg_tx.clone();
                    let repaint = ctx.clone();
                    let serial_arg = serial;
                    let _ = thread::Builder::new()
                        .name("adb-paste".into())
                        .spawn(move || {
                            let notice = match android::send_text(serial_arg.as_deref(), &text) {
                                Ok(chars) => (
                                    true,
                                    format!(
                                        "{} ({chars})",
                                        tr(
                                            lang,
                                            "Pasted text to Android",
                                            "Đã dán chữ sang Android"
                                        )
                                    ),
                                ),
                                Err(e) => (false, e),
                            };
                            let _ = tx.send(BgEvent::CaptureNotice(notice.0, notice.1));
                            repaint.request_repaint();
                        });
                }
            }
        }
    }

    fn waiting_screen(&mut self, ui: &mut egui::Ui, avail: Rect) {
        let lang = self.settings.language;
        let device = self.device_running;
        let status_text = self.status.clone();
        ui.allocate_new_ui(egui::UiBuilder::new().max_rect(avail.shrink(40.0)), |ui| {
            ui.vertical_centered(|ui| {
                ui.add_space((avail.height() * 0.14).max(12.0));
                ui.spinner();
                ui.add_space(8.0);
                ui.label(RichText::new(&status_text).size(18.0));
                ui.add_space(16.0);
                let steps = setup_steps(device, lang);
                egui::Frame::new()
                    .fill(crate::RAISED)
                    .corner_radius(crate::R_CARD)
                    .inner_margin(18.0)
                    .show(ui, |ui| {
                        ui.set_max_width(480.0);
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.label(
                                RichText::new(tr(lang, "First-time setup:", "Hướng dẫn kết nối:"))
                                    .strong(),
                            );
                            ui.add_space(6.0);
                            for step in steps {
                                ui.label(step);
                            }
                        });
                    });
                if cfg!(windows)
                    && device == DeviceKind::Iphone
                    && (status_text.contains("driver USB iPhone")
                        || status_text.contains("iPhone USB driver"))
                {
                    ui.add_space(10.0);
                    if ui
                        .button(tr(
                            lang,
                            "Install iPhone USB driver",
                            "Cài driver USB iPhone",
                        ))
                        .clicked()
                    {
                        spawn_winget_install(&["--id", "9NP83LWLPZ9K", "--source", "msstore"]);
                    }
                } else if cfg!(windows)
                    && device == DeviceKind::Android
                    && (status_text.contains("cài ADB") || status_text.contains("Install ADB"))
                {
                    ui.add_space(10.0);
                    if ui
                        .button(tr(lang, "Install ADB (Android)", "Cài ADB (Android)"))
                        .clicked()
                    {
                        spawn_winget_install(&["--id", "Google.PlatformTools"]);
                    }
                }
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if ui.button(tr(lang, "Open Settings", "Mở Cài đặt")).clicked() {
                        self.show_settings = true;
                    }
                    if ui.button(tr(lang, "Show Log", "Xem log")).clicked() {
                        self.show_log = !self.show_log;
                    }
                });
            });
        });
    }

    fn draw_markers(&self, painter: &egui::Painter, rect: Rect) {
        let scale = rect.width();
        let opacity = self.settings.overlay_opacity.clamp(0.2_f32, 1.0_f32);
        for m in self.engine.markers() {
            let c = Pos2::new(
                rect.min.x + m.pos[0] * rect.width(),
                rect.min.y + m.pos[1] * rect.height(),
            );
            let (raw_fg, raw_bg) = if m.active {
                (
                    crate::GOOD,
                    Color32::from_rgba_unmultiplied(48, 209, 88, 60),
                )
            } else {
                (
                    Color32::from_rgba_unmultiplied(255, 255, 255, 220),
                    Color32::from_black_alpha(140),
                )
            };
            let fg = scale_alpha(raw_fg, opacity);
            let bg = scale_alpha(raw_bg, opacity);
            if m.radius > 0.0 {
                let r = m.radius * scale;
                painter.circle_stroke(
                    c,
                    r,
                    Stroke::new(
                        2.0_f32,
                        scale_alpha(Color32::from_black_alpha(120), opacity),
                    ),
                );
                painter.circle_stroke(c, r, Stroke::new(1.5_f32, fg));
                let g = painter.layout_no_wrap(m.label.clone(), FontId::monospace(12.0), fg);
                let at = Pos2::new(c.x, c.y + r + 12.0);
                painter.rect_filled(
                    Rect::from_center_size(at, g.size() + Vec2::new(10.0, 4.0)),
                    CornerRadius::same(6),
                    bg,
                );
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

fn scale_alpha(c: Color32, opacity: f32) -> Color32 {
    let a = ((c.a() as f32) * opacity).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgba_unmultiplied(c.r(), c.g(), c.b(), a)
}

fn spawn_winget_install(pkg_args: &[&str]) {
    let mut args = vec!["/C", "start", "", "winget", "install"];
    args.extend_from_slice(pkg_args);
    args.extend_from_slice(&["--accept-package-agreements", "--accept-source-agreements"]);
    let _ = std::process::Command::new("cmd").args(args).spawn();
}

/// Device-layer status lines (English, technical) to what the player should do.
fn translate_status(s: &str, language: Language) -> String {
    let l = s.to_lowercase();
    if l.contains("cannot start adb") {
        if cfg!(windows) {
            tr(
                language,
                "Install ADB to connect Android (one-time setup)",
                "Cần cài ADB để kết nối Android (chỉ cài 1 lần)",
            )
            .into()
        } else {
            tr(
                language,
                "ADB not found - install Android Platform Tools",
                "Chưa tìm thấy adb - cài Android Platform Tools",
            )
            .into()
        }
    } else if l.contains("unauthorized") {
        tr(
            language,
            "Unlock phone and allow USB debugging",
            "Chưa cấp quyền trên điện thoại - mở khoá máy và bấm Cho phép gỡ lỗi USB",
        )
        .into()
    } else if l.contains("no authorized android device") {
        tr(
            language,
            "No Android device - unlock it and enable USB debugging",
            "Chưa thấy Android - mở khoá máy và bật Gỡ lỗi USB",
        )
        .into()
    } else if l.contains("android screen stream ended") {
        tr(language, "Screen stream ended", "Luồng màn hình đã dừng").into()
    } else if l.contains("looking for iphone") || l.contains("looking for android") {
        tr(language, "Looking for phone...", "Đang tìm điện thoại...").into()
    } else if l.contains("opening coredevice")
        || l.contains("starting screen stream")
        || l.contains("starting android screen stream")
        || l.contains("downloading developer disk image")
        || l.contains("developer disk image mounted")
    {
        tr(language, "Connecting...", "Đang kết nối...").into()
    } else if l.contains("mounting developer disk image") {
        if let (Some(a), Some(b)) = (s.find('('), s.find(')'))
            && a < b
        {
            format!(
                "{} ({})...",
                tr(language, "Connecting", "Đang kết nối"),
                &s[a + 1..b]
            )
        } else {
            tr(language, "Connecting...", "Đang kết nối...").into()
        }
    } else if l.contains("cannot reach usbmuxd") {
        if cfg!(windows) {
            tr(
                language,
                "Install iPhone USB driver (one-time setup)",
                "Cần cài driver USB iPhone (chỉ cài 1 lần)",
            )
            .into()
        } else {
            tr(
                language,
                "Cannot connect to the macOS USB service",
                "Không kết nối được dịch vụ USB của macOS",
            )
            .into()
        }
    } else if l.contains("no iphone on usb or wi-fi") {
        tr(
            language,
            "Connect USB (or same Wi-Fi), unlock iPhone and tap Trust",
            "Cắm cáp USB (hoặc cùng mạng Wi-Fi), mở khoá iPhone và bấm Tin cậy",
        )
        .into()
    } else if l.contains("no iphone on usb") {
        tr(
            language,
            "Connect USB, unlock iPhone and tap Trust",
            "Cắm cáp USB, mở khoá iPhone và bấm Tin cậy",
        )
        .into()
    } else if l.contains("coredevice proxy failed")
        || l.contains("no displayservice")
        || l.contains("ddi download failed")
        || l.contains("ddi mount failed")
    {
        tr(
            language,
            "Cannot connect to iPhone - unlock it and check cable and network",
            "Chưa kết nối được iPhone - mở khoá máy, kiểm tra cáp và mạng",
        )
        .into()
    } else if l.contains("no video for") {
        tr(
            language,
            "No video - check whether iPhone is locked or the cable is loose",
            "Mất hình - kiểm tra iPhone có bị khoá hoặc lỏng cáp không",
        )
        .into()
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
        let mods = raw.modifiers;
        for ((name, now), (_, was)) in crate::app::modifier_states(&mods)
            .into_iter()
            .zip(crate::app::modifier_states(&self.prev_mods))
        {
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
            let sent_at = Instant::now();
            if let Some(tx) = touch_tx.as_ref()
                && ready
                && should_send_touch(touches, *ls, sent_at)
            {
                let _ = tx.send(touches.frame());
                *ls = sent_at;
            }
        };
        flush_now(&mut self.touches, last_sent);
        let flush_pending_mouse = |dx: &mut f64,
                                   dy: &mut f64,
                                   engine: &mut Engine,
                                   touches: &mut TouchState,
                                   ls: &mut Instant| {
            if (*dx != 0.0 || *dy != 0.0) && ready {
                engine.mouse_delta(*dx, *dy, now, touches);
                flush_now(touches, ls);
            }
            *dx = 0.0;
            *dy = 0.0;
        };
        raw.events.retain(|ev| match ev {
            Event::Key {
                key,
                physical_key,
                pressed,
                repeat,
                ..
            } => {
                if !*repeat {
                    flush_pending_mouse(
                        &mut pending_dx,
                        &mut pending_dy,
                        &mut self.engine,
                        &mut self.touches,
                        last_sent,
                    );
                    let name = key_name(physical_key.unwrap_or(*key));
                    if *pressed && (self.engine.toggle_key() == name || *key == Key::Escape) {
                        leave = true;
                    } else if !leave && ready {
                        self.engine.key(&name, *pressed, now, &mut self.touches);
                        self.engine.tick(now, &mut self.touches);
                        flush_now(&mut self.touches, last_sent);
                    }
                }
                false
            }
            Event::PointerButton {
                button, pressed, ..
            } => {
                flush_pending_mouse(
                    &mut pending_dx,
                    &mut pending_dy,
                    &mut self.engine,
                    &mut self.touches,
                    last_sent,
                );
                let name = mouse_button_name(*button);
                if let Some(n) = name
                    && ready
                {
                    self.engine.key(n, *pressed, now, &mut self.touches);
                    self.engine.tick(now, &mut self.touches);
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
            Event::Text(_)
            | Event::Ime(_)
            | Event::PointerMoved(_)
            | Event::MouseWheel { .. }
            | Event::Copy
            | Event::Cut
            | Event::Paste(_) => false,
            _ => true,
        });
        flush_pending_mouse(
            &mut pending_dx,
            &mut pending_dy,
            &mut self.engine,
            &mut self.touches,
            last_sent,
        );
        if leave {
            self.set_game_mode(ctx, false);
        }
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(ev) = self.bg_rx.try_recv() {
            match ev {
                BgEvent::AndroidDevices(list) => self.android_devices = list,
                BgEvent::AndroidMdns(res) => {
                    self.android_wifi_busy = false;
                    match res {
                        Ok(list) => {
                            if list.is_empty() {
                                self.android_wifi_status = Some((
                                    false,
                                    tr(
                                        self.settings.language,
                                        "No Wireless Debugging devices found on LAN",
                                        "Không thấy máy Android bật Wireless Debugging trong LAN",
                                    )
                                    .into(),
                                ));
                            } else {
                                self.android_wifi_status = None;
                            }
                            self.android_mdns = list;
                        }
                        Err(e) => {
                            self.android_wifi_status = Some((false, e));
                        }
                    }
                }
                BgEvent::WifiPairResult(ok, msg) => {
                    self.android_wifi_busy = false;
                    self.android_wifi_status = Some((ok, msg.clone()));
                    if ok {
                        self.android_pair_code.clear();
                        self.capture_notice = Some((true, msg, Instant::now()));
                        self.refresh_android_devices(ctx);
                        self.scan_android_mdns(ctx);
                    }
                }
                BgEvent::CaptureNotice(ok, msg) => {
                    self.capture_notice = Some((ok, msg, Instant::now()));
                }
                BgEvent::ContinuityProbe(res) => {
                    self.continuity_busy = false;
                    match res {
                        Ok(peer) => {
                            self.continuity_status =
                                Some((true, format!("Connected: {} v{}", peer.app, peer.version)));
                            self.continuity_peer = Some(peer);
                        }
                        Err(e) => {
                            self.continuity_peer = None;
                            self.continuity_status = Some((false, e));
                        }
                    }
                }
                BgEvent::ContinuityResult(ok, msg) => {
                    self.continuity_busy = false;
                    self.continuity_status = Some((ok, msg.clone()));
                    if ok {
                        self.capture_notice = Some((true, msg, Instant::now()));
                    }
                }
            }
        }
        self.handle_device_events(ctx);
        if self.recording_started.is_some() && self.recorder.lock().is_ok_and(|rec| rec.is_none()) {
            self.recording_started = None;
        }
        if let Some(rx) = &self.update_rx {
            match rx.try_recv() {
                Ok(state) => {
                    let was_auto = self.update_check_was_auto;
                    self.update_check_was_auto = false;
                    match &state {
                        UpdateState::UpToDate | UpdateState::Available { .. } => {
                            self.settings.last_update_check_unix = update::unix_now_secs();
                            self.update_state = state;
                        }
                        UpdateState::Error(_) if was_auto => {
                            self.update_state = UpdateState::Idle;
                        }
                        _ => {
                            self.update_state = state;
                        }
                    }
                    self.update_rx = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.update_state = if self.update_check_was_auto {
                        UpdateState::Idle
                    } else {
                        UpdateState::Error("update check aborted".into())
                    };
                    self.update_check_was_auto = false;
                    self.update_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((_, _, at)) = &self.capture_notice
            && at.elapsed() >= Duration::from_secs(4)
        {
            self.capture_notice = None;
        }
        self.poll_frame();
        if !self.ready && self.game_mode {
            self.set_game_mode(ctx, false);
        }
        self.mouse_touch(ctx);
        self.handle_android_drop_and_paste(ctx);
        self.shortcuts(ctx);

        let now = Instant::now();
        let dt_secs = now
            .saturating_duration_since(self.last_update_at)
            .as_secs_f32();
        self.last_update_at = now;
        let gp = self.gamepad.poll(dt_secs);
        self.gamepad_name = gp.active_name;
        if let Some(ed) = self.editor.as_mut() {
            if ed.capturing() {
                for &(name, pressed) in &gp.buttons {
                    if pressed && ed.feed_captured_key(name) {
                        break;
                    }
                }
            }
        } else {
            if gp.toggle_game_mode && self.ready {
                self.set_game_mode(ctx, !self.game_mode);
            }
            if self.game_mode && self.ready {
                for &(name, pressed) in &gp.buttons {
                    self.engine.key(name, pressed, now, &mut self.touches);
                }
                self.engine.set_analog_joystick(
                    gp.left_stick[0],
                    gp.left_stick[1],
                    now,
                    &mut self.touches,
                );
                if gp.right_stick_delta[0] != 0.0 || gp.right_stick_delta[1] != 0.0 {
                    self.engine.mouse_delta(
                        gp.right_stick_delta[0],
                        gp.right_stick_delta[1],
                        now,
                        &mut self.touches,
                    );
                }
            }
        }

        if self.game_mode {
            self.engine.tick(now, &mut self.touches);
        }
        self.flush_touches();

        if !(self.game_mode && self.settings.hide_bar_in_game_mode) {
            self.toolbar(ctx);
        }
        self.log_panel(ctx);
        self.settings_window(ctx);
        self.continuity_window(ctx);
        self.editor_panel(ctx);
        self.crash_dialog(ctx);
        self.picture(ctx);
        let tick_ms = if self.game_mode && (self.engine.needs_fast_tick() || gp.has_active_input) {
            4
        } else if self.touches.active_count() > 0
            || self.recording_started.is_some()
            || self.gamepad_name.is_some()
        {
            16
        } else {
            250
        };
        ctx.request_repaint_after(Duration::from_millis(tick_ms));
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, SETTINGS_KEY, &self.settings);
    }
}

impl MirrovexApp {
    fn crash_dialog(&mut self, ctx: &egui::Context) {
        let Some(report) = self.pending_crash_report.clone() else {
            return;
        };
        let lang = self.settings.language;
        let mut action: Option<bool> = None;
        egui::Window::new("Mirrovex")
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
            .default_width(420.0)
            .show(ctx, |ui| {
                ui.label(tr(
                    lang,
                    "Mirrovex closed unexpectedly last time. Send the report on GitHub so it can be fixed? You can review it before submitting.",
                    "Mirrovex đã đóng đột ngột ở lần chạy trước. Gửi báo cáo lỗi lên GitHub để khắc phục? Bạn có thể xem lại trước khi gửi.",
                ));
                ui.add_space(10.0);
                ui.horizontal(|ui| {
                    if ui
                        .add(
                            egui::Button::new(
                                RichText::new(tr(lang, "Send report", "Gửi báo cáo"))
                                    .color(Color32::WHITE)
                                    .strong(),
                            )
                            .fill(crate::ACCENT),
                        )
                        .clicked()
                    {
                        ctx.open_url(egui::OpenUrl::new_tab(crash::issue_url(&report)));
                        action = Some(true);
                    }
                    if ui
                        .button(tr(lang, "Copy error", "Sao chép lỗi"))
                        .clicked()
                    {
                        ctx.copy_text(report.clone());
                        action = Some(true);
                    }
                    if ui.button(tr(lang, "Dismiss", "Đóng")).clicked() {
                        action = Some(true);
                    }
                });
            });
        if action == Some(true) {
            self.pending_crash_report = None;
        }
    }
}

fn setup_steps(kind: DeviceKind, lang: Language) -> Vec<&'static str> {
    let mut steps = match (kind, lang) {
        (DeviceKind::Iphone, Language::English) => vec![
            "1. Turn on Developer Mode: Settings > Privacy & Security > Developer Mode.",
            "2. Connect a USB cable, unlock iPhone, and tap Trust.",
            "3. Keep internet on for first run to download Apple's Developer Disk Image.",
        ],
        (DeviceKind::Iphone, Language::Vietnamese) => vec![
            "1. Bật Chế độ nhà phát triển: Cài đặt > Quyền riêng tư & Bảo mật > Chế độ nhà phát triển.",
            "2. Cắm cáp USB, mở khóa iPhone và bấm Tin cậy.",
            "3. Giữ kết nối mạng lần đầu để tự tải Developer Disk Image.",
        ],
        (DeviceKind::Android, Language::English) => vec![
            "1. Enable USB Debugging in Developer Options on your phone.",
            "2. Connect a USB cable (or pair ADB Wi-Fi), unlock the phone, and allow debugging.",
            "3. Engine 3.0 enables 60 fps GPU YUV mirroring, USB audio, 5-finger multi-touch, and Game mode.",
        ],
        (DeviceKind::Android, Language::Vietnamese) => vec![
            "1. Bật Gỡ lỗi USB trong Tùy chọn nhà phát triển trên điện thoại.",
            "2. Cắm cáp USB (hoặc kết nối ADB Wi-Fi), mở khóa điện thoại và cho phép gỡ lỗi.",
            "3. Engine 3.0 hỗ trợ phản chiếu 60 fps bằng shader GPU YUV, âm thanh USB và Chế độ game.",
        ],
    };
    if cfg!(windows) && kind == DeviceKind::Iphone {
        steps.push(tr(
            lang,
            "4. Install the Apple Devices app (or iTunes) for the USB driver.",
            "4. Cài ứng dụng Apple Devices (hoặc iTunes) để có driver USB.",
        ));
    }
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_profile_resolves_builtin_and_custom_packages() {
        let mut custom = BTreeMap::new();
        custom.insert("com.example.game".into(), "/tmp/custom.json".into());
        assert_eq!(
            resolve_auto_profile("com.dts.freefireth", &custom),
            Some(None)
        );
        assert_eq!(
            resolve_auto_profile("com.tencent.ig", &custom),
            Some(Some("builtin:pubg".into()))
        );
        assert_eq!(
            resolve_auto_profile("com.garena.game.codm", &custom),
            Some(Some("builtin:codm".into()))
        );
        assert_eq!(
            resolve_auto_profile("com.example.game", &custom),
            Some(Some("/tmp/custom.json".into()))
        );
        assert_eq!(resolve_auto_profile("com.android.settings", &custom), None);
    }
}
