//! Keymap editor: place, move and re-key the profile's controls directly on the live picture,
//! then save the profile as JSON in the user's settings folder.

use std::path::PathBuf;

use eframe::egui::{self, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Stroke, Vec2};
use mv_keymap::{Control, Profile};

/// Pixels around a button marker that count as hitting it.
const HIT: f32 = 18.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// The key of a tap / hold / toggle control.
    Button(usize),
    /// Joystick direction: 0 up, 1 left, 2 down, 3 right.
    Joy(usize, usize),
    JoyWalk(usize),
}

pub enum Action {
    None,
    Save(Profile),
    Cancel,
}

pub struct Editor {
    pub profile: Profile,
    selected: Option<usize>,
    /// Waiting for the next key / mouse button for this slot.
    capture: Option<Slot>,
    dragging: Option<usize>,
    message: Option<(bool, String)>,
    dirty: bool,
}

fn pos_of(c: &Control) -> [f32; 2] {
    match c {
        Control::Joystick { center, .. } => *center,
        Control::Camera { anchor, .. } => *anchor,
        Control::Hold { pos, .. } | Control::Tap { pos, .. } | Control::Toggle { pos, .. } => *pos,
    }
}

fn set_pos(c: &mut Control, p: [f32; 2]) {
    let p = [p[0].clamp(0.0, 1.0), p[1].clamp(0.0, 1.0)];
    match c {
        Control::Joystick { center, .. } => *center = p,
        Control::Camera { anchor, region, .. } => {
            // Keep the drag region around the anchor.
            *anchor = p;
            region[0] = region[0].min(p[0]);
            region[1] = region[1].min(p[1]);
            region[2] = region[2].max(p[0]);
            region[3] = region[3].max(p[1]);
        }
        Control::Hold { pos, .. } | Control::Tap { pos, .. } | Control::Toggle { pos, .. } => *pos = p,
    }
}

fn kind_label(c: &Control) -> &'static str {
    match c {
        Control::Joystick { .. } => "Joystick (di chuyển)",
        Control::Camera { .. } => "Camera (chuột)",
        Control::Tap { .. } => "Chạm nhanh",
        Control::Hold { .. } => "Giữ",
        Control::Toggle { .. } => "Bật / tắt",
    }
}

/// Folder for saved profiles: `%APPDATA%\Mirrovex\profiles`, `~/Library/Application Support/
/// Mirrovex/profiles`, or `~/.config/mirrovex/profiles`.
pub fn profiles_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA").map(PathBuf::from).map(|p| p.join("Mirrovex"))
    } else if cfg!(target_os = "macos") {
        std::env::var_os("HOME").map(PathBuf::from).map(|p| p.join("Library/Application Support/Mirrovex"))
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .map(|p| p.join("mirrovex"))
    };
    base.unwrap_or_else(std::env::temp_dir).join("profiles")
}

fn slug(name: &str) -> String {
    let s: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let s = s.split('-').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("-");
    if s.is_empty() { "profile".into() } else { s }
}

/// Write the profile as pretty JSON; returns the path.
pub fn save_profile(p: &Profile) -> Result<PathBuf, String> {
    p.validate()?;
    let dir = profiles_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Không tạo được {}: {e}", dir.display()))?;
    let path = dir.join(format!("{}.json", slug(&p.name)));
    let json = serde_json_pretty(p)?;
    std::fs::write(&path, json).map_err(|e| format!("Không ghi được {}: {e}", path.display()))?;
    Ok(path)
}

fn serde_json_pretty(p: &Profile) -> Result<String, String> {
    // One control per line keeps hand edits easy.
    let mut out = String::from("{\n");
    let field = |k: &str, v: String| format!("  \"{k}\": {v},\n");
    let js = |v: &dyn erased::Ser| v.json();
    out += &field("name", js(&p.name));
    if let Some(g) = &p.game {
        out += &field("game", js(g));
    }
    out += &field("toggle_key", js(&p.toggle_key));
    out += "  \"controls\": [\n";
    let lines: Vec<String> = p.controls.iter().map(|c| format!("    {}", js(c))).collect();
    out += &lines.join(",\n");
    out += "\n  ]\n}\n";
    Profile::from_json(&out)?; // round-trip check
    Ok(out)
}

mod erased {
    pub trait Ser {
        fn json(&self) -> String;
    }
    impl<T: serde::Serialize> Ser for T {
        fn json(&self) -> String {
            serde_json::to_string(self).unwrap_or_default()
        }
    }
}

impl Editor {
    pub fn new(profile: Profile) -> Self {
        Self { profile, selected: None, capture: None, dragging: None, message: None, dirty: false }
    }

    pub fn set_error(&mut self, e: String) {
        self.message = Some((false, e));
    }

    pub fn capturing(&self) -> bool {
        self.capture.is_some()
    }

    fn slots(&self) -> Vec<Slot> {
        let mut v = Vec::new();
        for (i, c) in self.profile.controls.iter().enumerate() {
            match c {
                Control::Joystick { walk_key, .. } => {
                    v.extend((0..4).map(|d| Slot::Joy(i, d)));
                    if walk_key.is_some() {
                        v.push(Slot::JoyWalk(i));
                    }
                }
                Control::Camera { .. } => {}
                _ => v.push(Slot::Button(i)),
            }
        }
        v
    }

    fn get(&self, s: Slot) -> String {
        match (s, s.control().and_then(|i| self.profile.controls.get(i))) {
            (Slot::Button(_), Some(Control::Tap { key, .. } | Control::Hold { key, .. } | Control::Toggle { key, .. })) => key.clone(),
            (Slot::Joy(_, d), Some(Control::Joystick { up, left, down, right, .. })) => [up, left, down, right][d].clone(),
            (Slot::JoyWalk(_), Some(Control::Joystick { walk_key, .. })) => walk_key.clone().unwrap_or_default(),
            _ => String::new(),
        }
    }

    fn set(&mut self, s: Slot, k: String) {
        let Some(c) = s.control().and_then(|i| self.profile.controls.get_mut(i)) else { return };
        match (s, c) {
            (Slot::Button(_), Control::Tap { key, .. } | Control::Hold { key, .. } | Control::Toggle { key, .. }) => *key = k,
            (Slot::Joy(_, d), Control::Joystick { up, left, down, right, .. }) => {
                *[up, left, down, right].into_iter().nth(d).unwrap() = k;
            }
            (Slot::JoyWalk(_), Control::Joystick { walk_key, .. }) => *walk_key = (!k.is_empty()).then_some(k),
            _ => {}
        }
    }

    /// Give `slot` the key `name`. Whoever had that key gets this slot's old key (swap); a button
    /// left without a key is removed.
    pub fn assign(&mut self, slot: Slot, name: &str) {
        if name == self.profile.toggle_key {
            self.message = Some((false, format!("{} dùng để bật/tắt chế độ game, chọn phím khác.", mv_keymap::short_label(name))));
            return;
        }
        let old = self.get(slot);
        for other in self.slots() {
            if other != slot && self.get(other) == name {
                self.set(other, old.clone());
            }
        }
        self.set(slot, name.to_string());
        self.drop_unassigned(Some(slot));
        self.dirty = true;
        self.message = None;
    }

    /// Remove buttons with no key (except `keep`).
    fn drop_unassigned(&mut self, keep: Option<Slot>) {
        let keep_idx = keep.and_then(|s| s.control());
        let mut i = 0;
        let mut removed_before_keep = 0;
        self.profile.controls.retain(|c| {
            let idx = i;
            i += 1;
            let empty = matches!(c, Control::Tap { key, .. } | Control::Hold { key, .. } | Control::Toggle { key, .. } if key.is_empty());
            let drop = empty && Some(idx) != keep_idx;
            if drop && keep_idx.is_some_and(|k| idx < k) {
                removed_before_keep += 1;
            }
            !drop
        });
        if let Some(sel) = self.selected {
            self.selected = if sel >= self.profile.controls.len() { None } else { Some(sel.saturating_sub(removed_before_keep)) };
        }
    }

    // ------------------------------------------------------------------ input

    /// Called from the raw-input hook while capturing: takes the next key or mouse button.
    /// `on_picture` tells whether a pointer press happened over the picture.
    pub fn capture_event(&mut self, ev: &egui::Event, on_picture: impl Fn(Pos2) -> bool) -> bool {
        let Some(slot) = self.capture else { return false };
        let name = match ev {
            egui::Event::Key { key, physical_key, pressed: true, repeat: false, .. } => {
                if *key == egui::Key::Escape {
                    self.capture = None;
                    self.drop_unassigned(None);
                    return true;
                }
                Some(crate::app::key_name(physical_key.unwrap_or(*key)))
            }
            egui::Event::PointerButton { pos, button, pressed: true, .. } if on_picture(*pos) => match button {
                egui::PointerButton::Primary => Some("MouseLeft".to_string()),
                egui::PointerButton::Secondary => Some("MouseRight".to_string()),
                egui::PointerButton::Middle => Some("MouseMiddle".to_string()),
                _ => None,
            },
            egui::Event::Key { .. } | egui::Event::Text(_) => return true,
            _ => None,
        };
        let Some(name) = name else { return false };
        if name == self.profile.toggle_key {
            // Refused: keep waiting for another key.
            self.message = Some((false, format!("{} dùng để bật/tắt chế độ game — bấm phím khác.", mv_keymap::short_label(&name))));
            return true;
        }
        self.capture = None;
        self.assign(slot, &name);
        true
    }

    /// Modifier keys arrive as modifier state, not key events.
    pub fn capture_modifiers(&mut self, before: egui::Modifiers, now: egui::Modifiers) {
        let Some(slot) = self.capture else { return };
        let name = if !before.alt && now.alt {
            "AltLeft"
        } else if !before.shift && now.shift {
            "ShiftLeft"
        } else if !before.ctrl && now.ctrl {
            "ControlLeft"
        } else {
            return;
        };
        self.capture = None;
        self.assign(slot, name);
    }

    fn hit(&self, rect: Rect, p: Pos2) -> Option<usize> {
        let mut best: Option<(usize, f32)> = None;
        for (i, c) in self.profile.controls.iter().enumerate() {
            let cp = pos_of(c);
            let at = Pos2::new(rect.min.x + cp[0] * rect.width(), rect.min.y + cp[1] * rect.height());
            let d = at.distance(p);
            let reach = match c {
                Control::Joystick { radius, .. } => (radius * rect.width()).max(HIT),
                _ => HIT,
            };
            if d <= reach && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((i, d));
            }
        }
        best.map(|(i, _)| i)
    }

    /// Mouse on the picture: drag moves a control, click selects it, click on empty space adds
    /// a new button and waits for its key.
    pub fn picture_input(&mut self, ui: &mut egui::Ui, rect: Rect) {
        let resp = ui.interact(rect, ui.id().with("editor-picture"), egui::Sense::click_and_drag());
        let to_view = |p: Pos2| [(p.x - rect.min.x) / rect.width(), (p.y - rect.min.y) / rect.height()];
        if resp.drag_started() {
            if let Some(p) = resp.interact_pointer_pos() {
                self.dragging = self.hit(rect, p);
                if self.dragging.is_some() {
                    self.selected = self.dragging;
                }
            }
        }
        if resp.dragged() {
            if let (Some(i), Some(p)) = (self.dragging, resp.interact_pointer_pos()) {
                set_pos(&mut self.profile.controls[i], to_view(p));
                self.dirty = true;
            }
        }
        if resp.drag_stopped() {
            self.dragging = None;
        }
        if resp.clicked() && self.capture.is_none() {
            if let Some(p) = resp.interact_pointer_pos() {
                match self.hit(rect, p) {
                    Some(i) => self.selected = Some(i),
                    None => {
                        self.profile.controls.push(Control::Tap { key: String::new(), pos: to_view(p) });
                        let i = self.profile.controls.len() - 1;
                        self.selected = Some(i);
                        self.capture = Some(Slot::Button(i));
                        self.dirty = true;
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------ drawing

    pub fn draw(&self, painter: &egui::Painter, rect: Rect) {
        for (i, c) in self.profile.controls.iter().enumerate() {
            let p = pos_of(c);
            let at = Pos2::new(rect.min.x + p[0] * rect.width(), rect.min.y + p[1] * rect.height());
            let selected = self.selected == Some(i);
            let fg = if selected { Color32::from_rgb(255, 210, 60) } else { Color32::WHITE };
            let bg = if selected { Color32::from_rgba_unmultiplied(90, 70, 0, 200) } else { Color32::from_black_alpha(160) };
            let stroke = Stroke::new(if selected { 2.5_f32 } else { 1.5_f32 }, fg);
            match c {
                Control::Joystick { radius, up, left, down, right, .. } => {
                    let r = radius * rect.width();
                    painter.circle_stroke(at, r, stroke);
                    painter.circle_filled(at, 4.0, fg);
                    let label = format!("{up} {left} {down} {right}");
                    self.label(painter, Pos2::new(at.x, at.y + r + 12.0), &label, fg, bg);
                }
                Control::Camera { region, .. } => {
                    let reg = Rect::from_min_max(
                        Pos2::new(rect.min.x + region[0] * rect.width(), rect.min.y + region[1] * rect.height()),
                        Pos2::new(rect.min.x + region[2] * rect.width(), rect.min.y + region[3] * rect.height()),
                    );
                    if selected {
                        painter.rect_stroke(reg, CornerRadius::same(4), Stroke::new(1.0_f32, fg.gamma_multiply(0.6)), egui::StrokeKind::Inside);
                    }
                    painter.line_segment([at - Vec2::X * 14.0, at + Vec2::X * 14.0], stroke);
                    painter.line_segment([at - Vec2::Y * 14.0, at + Vec2::Y * 14.0], stroke);
                    self.label(painter, Pos2::new(at.x, at.y + 24.0), "Camera", fg, bg);
                }
                Control::Tap { key, .. } | Control::Hold { key, .. } | Control::Toggle { key, .. } => {
                    let waiting = self.capture == Some(Slot::Button(i));
                    let text = if waiting { "…".into() } else if key.is_empty() { "?".into() } else { mv_keymap::short_label(key) };
                    let g = painter.layout_no_wrap(text, FontId::monospace(12.0), fg);
                    let r = (g.size().x / 2.0 + 7.0).max(14.0);
                    painter.circle_filled(at, r, bg);
                    painter.circle_stroke(at, r, stroke);
                    if matches!(c, Control::Hold { .. }) {
                        painter.circle_stroke(at, r + 3.0, Stroke::new(1.0_f32, fg.gamma_multiply(0.7)));
                    }
                    painter.galley(at - g.size() / 2.0, g, fg);
                }
            }
        }
        let hint = if self.capture.is_some() {
            "Bấm phím hoặc nút chuột (trên hình) để gán · Esc để huỷ"
        } else {
            "Click chỗ trống: thêm nút · Kéo: di chuyển · Click nút: chọn để sửa"
        };
        let g = painter.layout_no_wrap(hint.into(), FontId::proportional(14.0), Color32::WHITE);
        let r = Rect::from_center_size(Pos2::new(rect.center().x, rect.top() + 18.0), g.size() + Vec2::new(18.0, 8.0));
        painter.rect_filled(r, CornerRadius::same(8), Color32::from_rgba_unmultiplied(120, 80, 0, 220));
        painter.galley(r.center() - g.size() / 2.0, g, Color32::WHITE);
    }

    fn label(&self, painter: &egui::Painter, at: Pos2, text: &str, fg: Color32, bg: Color32) {
        let g = painter.layout_no_wrap(text.into(), FontId::monospace(12.0), fg);
        painter.rect_filled(Rect::from_center_size(at, g.size() + Vec2::new(10.0, 4.0)), CornerRadius::same(6), bg);
        painter.galley(at - g.size() / 2.0, g, fg);
    }

    // ------------------------------------------------------------------ side panel

    fn key_button(&mut self, ui: &mut egui::Ui, slot: Slot, label: &str) {
        ui.horizontal(|ui| {
            ui.label(label);
            let k = self.get(slot);
            let text = if self.capture == Some(slot) {
                "Bấm phím…".to_string()
            } else if k.is_empty() {
                "(chưa có)".to_string()
            } else {
                k
            };
            if ui.add(egui::Button::new(RichText::new(text).monospace()).selected(self.capture == Some(slot))).clicked() {
                self.capture = if self.capture == Some(slot) { None } else { Some(slot) };
            }
        });
    }

    pub fn panel(&mut self, ui: &mut egui::Ui) -> Action {
        let mut action = Action::None;
        ui.heading("Sửa phím");
        ui.horizontal(|ui| {
            ui.label("Tên:");
            if ui.text_edit_singleline(&mut self.profile.name).changed() {
                self.dirty = true;
            }
        });
        ui.horizontal(|ui| {
            if ui.add_enabled(self.capture.is_none(), egui::Button::new(RichText::new("Lưu").strong())).clicked() {
                self.drop_unassigned(None);
                let joy_missing = self.slots().into_iter().any(|s| matches!(s, Slot::Joy(..)) && self.get(s).is_empty());
                match if joy_missing { Err("Joystick còn thiếu phím — chọn joystick và gán đủ 4 hướng.".to_string()) } else { self.profile.validate() } {
                    Ok(()) => action = Action::Save(self.profile.clone()),
                    Err(e) => self.message = Some((false, e)),
                }
            }
            if ui.button("Huỷ").clicked() {
                action = Action::Cancel;
            }
            if self.dirty {
                ui.label(RichText::new("chưa lưu").weak());
            }
        });
        if let Some((ok, m)) = &self.message {
            ui.colored_label(if *ok { Color32::from_rgb(70, 220, 120) } else { Color32::from_rgb(240, 90, 80) }, m);
        }
        ui.separator();

        let has_joy = self.profile.controls.iter().any(|c| matches!(c, Control::Joystick { .. }));
        let has_cam = self.profile.controls.iter().any(|c| matches!(c, Control::Camera { .. }));
        ui.horizontal_wrapped(|ui| {
            if !has_joy && ui.button("+ Joystick").clicked() {
                self.profile.controls.push(Control::Joystick {
                    up: String::new(),
                    left: String::new(),
                    down: String::new(),
                    right: String::new(),
                    center: [0.2, 0.75],
                    radius: 0.07,
                    walk_key: None,
                    walk_scale: 0.5,
                });
                let i = self.profile.controls.len() - 1;
                for (d, k) in ["W", "A", "S", "D"].iter().enumerate() {
                    self.assign(Slot::Joy(i, d), k);
                }
                self.selected = Some(i);
            }
            if !has_cam && ui.button("+ Camera").clicked() {
                self.profile.controls.push(Control::Camera {
                    anchor: [0.6, 0.42],
                    region: [0.32, 0.08, 0.96, 0.92],
                    sensitivity: [0.0004, 0.0004],
                });
                self.selected = Some(self.profile.controls.len() - 1);
                self.dirty = true;
            }
        });

        let Some(i) = self.selected.filter(|&i| i < self.profile.controls.len()) else {
            ui.add_space(6.0);
            ui.label(RichText::new("Chọn một nút trên hình để sửa, hoặc click chỗ trống để thêm nút mới.").weak());
            self.list(ui);
            return action;
        };
        ui.add_space(4.0);
        ui.label(RichText::new(kind_label(&self.profile.controls[i])).strong());
        match self.profile.controls[i].clone() {
            Control::Joystick { mut radius, walk_key, .. } => {
                for (d, name) in ["Lên", "Trái", "Xuống", "Phải"].iter().enumerate() {
                    self.key_button(ui, Slot::Joy(i, d), name);
                }
                if walk_key.is_some() {
                    self.key_button(ui, Slot::JoyWalk(i), "Đi chậm (giữ)");
                } else if ui.small_button("+ Phím đi chậm").clicked() {
                    self.assign(Slot::JoyWalk(i), "AltLeft");
                }
                if ui.add(egui::Slider::new(&mut radius, 0.03..=0.18).text("Bán kính")).changed() {
                    if let Control::Joystick { radius: r, .. } = &mut self.profile.controls[i] {
                        *r = radius;
                    }
                    self.dirty = true;
                }
            }
            Control::Camera { .. } => {
                ui.label("Kéo dấu + tới chỗ trống trên màn hình game (không đè lên nút). Độ nhạy chỉnh trong Cài đặt.");
            }
            Control::Tap { key, pos } | Control::Hold { key, pos } | Control::Toggle { key, pos } => {
                self.key_button(ui, Slot::Button(i), "Phím:");
                let mut kind = match &self.profile.controls[i] {
                    Control::Tap { .. } => 0,
                    Control::Hold { .. } => 1,
                    _ => 2,
                };
                let before = kind;
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut kind, 0, "Chạm nhanh").on_hover_text("Bấm phím = chạm 1 cái (nhảy, nạp đạn, …)");
                    ui.selectable_value(&mut kind, 1, "Giữ").on_hover_text("Giữ phím = giữ ngón (bắn, chạy, …)");
                    ui.selectable_value(&mut kind, 2, "Bật/tắt").on_hover_text("Bấm lần 1 giữ ngón, lần 2 nhả");
                });
                if kind != before {
                    self.profile.controls[i] = match kind {
                        0 => Control::Tap { key, pos },
                        1 => Control::Hold { key, pos },
                        _ => Control::Toggle { key, pos },
                    };
                    self.dirty = true;
                }
            }
        }
        if ui.button(RichText::new("Xoá").color(Color32::from_rgb(240, 110, 100))).clicked() {
            self.profile.controls.remove(i);
            self.selected = None;
            self.capture = None;
            self.dirty = true;
        }
        self.list(ui);
        action
    }

    fn list(&mut self, ui: &mut egui::Ui) {
        ui.add_space(8.0);
        ui.separator();
        ui.label(RichText::new("Tất cả nút").strong());
        egui::ScrollArea::vertical().max_height(220.0).show(ui, |ui| {
            for i in 0..self.profile.controls.len() {
                let c = &self.profile.controls[i];
                let keys = match c {
                    Control::Joystick { up, left, down, right, .. } => format!("{up}{left}{down}{right}"),
                    Control::Camera { .. } => "chuột".into(),
                    Control::Tap { key, .. } | Control::Hold { key, .. } | Control::Toggle { key, .. } => key.clone(),
                };
                let text = format!("{:<10} {}", keys, kind_label(c));
                if ui.selectable_label(self.selected == Some(i), RichText::new(text).monospace()).clicked() {
                    self.selected = Some(i);
                }
            }
        });
    }
}

impl Slot {
    fn control(self) -> Option<usize> {
        match self {
            Slot::Button(i) | Slot::Joy(i, _) | Slot::JoyWalk(i) => Some(i),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor() -> Editor {
        Editor::new(Profile::from_json(include_str!("../../profiles/freefire.json")).unwrap())
    }

    fn key_of(e: &Editor, name: &str) -> Option<usize> {
        e.slots().into_iter().find(|s| e.get(*s) == name).and_then(|s| s.control())
    }

    #[test]
    fn assigning_a_used_key_swaps() {
        let mut e = editor();
        let space = key_of(&e, "Space").unwrap();
        let c = key_of(&e, "C").unwrap();
        e.assign(Slot::Button(space), "C");
        assert_eq!(e.get(Slot::Button(space)), "C");
        assert_eq!(e.get(Slot::Button(c)), "Space");
        e.profile.validate().unwrap();
    }

    #[test]
    fn new_button_gets_key_and_profile_stays_valid() {
        let mut e = editor();
        e.profile.controls.push(Control::Tap { key: String::new(), pos: [0.5, 0.5] });
        let i = e.profile.controls.len() - 1;
        e.assign(Slot::Button(i), "F");
        e.profile.validate().unwrap();
        // Taking W from the joystick hands the joystick the new button's old (empty) key...
        e.assign(Slot::Button(i), "W");
        assert_eq!(e.get(Slot::Button(i)), "W");
    }

    #[test]
    fn toggle_key_is_refused() {
        let mut e = editor();
        let space = key_of(&e, "Space").unwrap();
        e.assign(Slot::Button(space), "Backquote");
        assert_eq!(e.get(Slot::Button(space)), "Space");
    }

    #[test]
    fn saved_json_round_trips() {
        let e = editor();
        let json = serde_json_pretty(&e.profile).unwrap();
        assert_eq!(Profile::from_json(&json).unwrap(), e.profile);
        assert_eq!(slug("Free Fire (iPhone 16 Pro)"), "free-fire-iphone-16-pro");
    }
}
