//! Keymap editor: place, move and re-key the profile's controls directly on the live picture,
//! then save the profile as JSON in the user's settings folder.

use std::path::{Path, PathBuf};

use crate::app::{Language, tr};
use eframe::egui::{self, Color32, CornerRadius, FontId, Pos2, Rect, RichText, Stroke, Vec2};
use mv_keymap::{Control, MacroStep, Profile};

/// Pixels around a button marker that count as hitting it.
const HIT: f32 = 18.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Slot {
    /// The key of a tap / hold / toggle control.
    Button(usize),
    /// Joystick direction: 0 up, 1 left, 2 down, 3 right.
    Joy(usize, usize),
    JoyWalk(usize),
    /// Optional ADS (aim-down-sights) key on a Camera control; may share a key with another control.
    CamAds(usize),
}

pub enum Action {
    None,
    Save(Profile),
    Cancel,
}

pub struct Editor {
    profile: Profile,
    language: Language,
    selected: Option<usize>,
    /// Waiting for the next key / mouse button for this slot.
    capture: Option<Slot>,
    /// Next click on the picture sets this macro step's position.
    place_step: Option<(usize, usize)>,
    dragging: Option<usize>,
    message: Option<String>,
    dirty: bool,
}

fn pos_of(c: &Control) -> [f32; 2] {
    match c {
        Control::Joystick { center, .. } => *center,
        Control::Camera { anchor, .. } => *anchor,
        Control::Hold { pos, .. } | Control::Tap { pos, .. } | Control::Toggle { pos, .. } => *pos,
        Control::Macro { steps, .. } => steps.first().map_or([0.5, 0.5], |s| s.pos),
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
        Control::Hold { pos, .. } | Control::Tap { pos, .. } | Control::Toggle { pos, .. } => {
            *pos = p
        }
        Control::Macro { steps, .. } => {
            if let Some(first) = steps.first_mut() {
                first.pos = p;
            }
        }
    }
}

fn kind_label(c: &Control, language: Language) -> &'static str {
    match c {
        Control::Joystick { .. } => tr(language, "Joystick (movement)", "Joystick (di chuyển)"),
        Control::Camera { .. } => tr(language, "Camera (mouse)", "Camera (chuột)"),
        Control::Tap { .. } => tr(language, "Tap", "Chạm nhanh"),
        Control::Hold { .. } => tr(language, "Hold", "Giữ"),
        Control::Toggle { .. } => tr(language, "Toggle", "Bật / tắt"),
        Control::Macro { .. } => "Macro",
    }
}

/// Folder for saved profiles: `%APPDATA%\Mirrovex\profiles`, `~/Library/Application Support/
/// Mirrovex/profiles`, or `~/.config/mirrovex/profiles`.
pub fn profiles_dir() -> PathBuf {
    mv_device::app_data_dir("profiles")
}

fn fold_vietnamese(c: char) -> char {
    match c {
        'à' | 'á' | 'ạ' | 'ả' | 'ã' | 'â' | 'ầ' | 'ấ' | 'ậ' | 'ẩ' | 'ẫ' | 'ă' | 'ằ' | 'ắ' | 'ặ'
        | 'ẳ' | 'ẵ' | 'À' | 'Á' | 'Ạ' | 'Ả' | 'Ã' | 'Â' | 'Ầ' | 'Ấ' | 'Ậ' | 'Ẩ' | 'Ẫ' | 'Ă'
        | 'Ằ' | 'Ắ' | 'Ặ' | 'Ẳ' | 'Ẵ' => 'a',
        'è' | 'é' | 'ẹ' | 'ẻ' | 'ẽ' | 'ê' | 'ề' | 'ế' | 'ệ' | 'ể' | 'ễ' | 'È' | 'É' | 'Ẹ' | 'Ẻ'
        | 'Ẽ' | 'Ê' | 'Ề' | 'Ế' | 'Ệ' | 'Ể' | 'Ễ' => 'e',
        'ì' | 'í' | 'ị' | 'ỉ' | 'ĩ' | 'Ì' | 'Í' | 'Ị' | 'Ỉ' | 'Ĩ' => 'i',
        'ò' | 'ó' | 'ọ' | 'ỏ' | 'õ' | 'ô' | 'ồ' | 'ố' | 'ộ' | 'ổ' | 'ỗ' | 'ơ' | 'ờ' | 'ớ' | 'ợ'
        | 'ở' | 'ỡ' | 'Ò' | 'Ó' | 'Ọ' | 'Ỏ' | 'Õ' | 'Ô' | 'Ồ' | 'Ố' | 'Ộ' | 'Ổ' | 'Ỗ' | 'Ơ'
        | 'Ờ' | 'Ớ' | 'Ợ' | 'Ở' | 'Ỡ' => 'o',
        'ù' | 'ú' | 'ụ' | 'ủ' | 'ũ' | 'ư' | 'ừ' | 'ứ' | 'ự' | 'ử' | 'ữ' | 'Ù' | 'Ú' | 'Ụ' | 'Ủ'
        | 'Ũ' | 'Ư' | 'Ừ' | 'Ứ' | 'Ự' | 'Ử' | 'Ữ' => 'u',
        'ỳ' | 'ý' | 'ỵ' | 'ỷ' | 'ỹ' | 'Ỳ' | 'Ý' | 'Ỵ' | 'Ỷ' | 'Ỹ' => 'y',
        'đ' | 'Đ' => 'd',
        other => other,
    }
}

fn slug(name: &str) -> String {
    let has_non_ascii = !name.is_ascii();
    let s: String = name
        .chars()
        .map(fold_vietnamese)
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let base = s
        .split('-')
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let base = if base.is_empty() {
        "profile".to_string()
    } else {
        base
    };
    if has_non_ascii {
        let mut h: u32 = 0x811c_9dc5;
        for b in name.as_bytes() {
            h ^= u32::from(*b);
            h = h.wrapping_mul(0x0100_0193);
        }
        format!("{base}-{:04x}", h & 0xFFFF)
    } else {
        base
    }
}

/// Write the profile as pretty JSON; returns the path.
pub fn save_profile(p: &Profile, language: Language) -> Result<PathBuf, String> {
    p.validate()?;
    let dir = profiles_dir();
    std::fs::create_dir_all(&dir).map_err(|e| {
        format!(
            "{} {}: {e}",
            tr(language, "Could not create", "Không tạo được"),
            dir.display()
        )
    })?;
    let path = dir.join(format!("{}.json", slug(&p.name)));
    export_profile(p, &path, language)?;
    Ok(path)
}

/// Write a profile as pretty JSON to an arbitrary destination file.
pub fn export_profile(p: &Profile, dest: &Path, language: Language) -> Result<(), String> {
    p.validate()?;
    let json = serde_json_pretty(p)?;
    std::fs::write(dest, json).map_err(|e| {
        format!(
            "{} {}: {e}",
            tr(language, "Could not write", "Không ghi được"),
            dest.display()
        )
    })
}

/// Duplicate a profile into `profiles_dir()` with a unique name and return the saved path.
pub fn duplicate_profile(p: &Profile, language: Language) -> Result<PathBuf, String> {
    let mut copy = p.clone();
    let dir = profiles_dir();
    let mut idx = 1u32;
    loop {
        let candidate_name = if idx == 1 {
            format!("{} (Copy)", p.name)
        } else {
            format!("{} (Copy {idx})", p.name)
        };
        let candidate_path = dir.join(format!("{}.json", slug(&candidate_name)));
        if !candidate_path.exists() {
            copy.name = candidate_name;
            return save_profile(&copy, language);
        }
        idx += 1;
    }
}

/// Delete a custom saved profile only if it resides inside [`profiles_dir`].
pub fn delete_saved_profile(path: &Path) -> Result<(), String> {
    let dir = profiles_dir();
    let canonical_dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    let canonical_file = std::fs::canonicalize(path)
        .map_err(|e| format!("cannot locate {}: {e}", path.display()))?;
    if !canonical_file.starts_with(&canonical_dir) {
        return Err("refusing to delete profile outside profiles directory".into());
    }
    std::fs::remove_file(&canonical_file)
        .map_err(|e| format!("cannot delete {}: {e}", canonical_file.display()))
}

fn js<T: serde::Serialize>(v: &T) -> Result<String, String> {
    serde_json::to_string(v).map_err(|e| format!("profile JSON: {e}"))
}

fn serde_json_pretty(p: &Profile) -> Result<String, String> {
    // One control per line keeps hand edits easy.
    let mut out = String::from("{\n");
    let field = |k: &str, v: String| format!("  \"{k}\": {v},\n");
    out += &field("name", js(&p.name)?);
    if let Some(g) = &p.game {
        out += &field("game", js(g)?);
    }
    if let Some(ra) = p.reference_aspect {
        out += &field("reference_aspect", js(&ra)?);
    }
    out += &field("toggle_key", js(&p.toggle_key)?);
    out += "  \"controls\": [\n";
    let mut lines = Vec::with_capacity(p.controls.len());
    for c in &p.controls {
        lines.push(format!("    {}", js(c)?));
    }
    out += &lines.join(",\n");
    out += "\n  ]\n}\n";
    Profile::from_json(&out)?; // round-trip check
    Ok(out)
}

impl Editor {
    pub fn new(profile: Profile, language: Language) -> Self {
        Self {
            profile,
            language,
            selected: None,
            capture: None,
            place_step: None,
            dragging: None,
            message: None,
            dirty: false,
        }
    }

    pub fn set_language(&mut self, language: Language) {
        self.language = language;
    }

    pub fn set_error(&mut self, e: String) {
        self.message = Some(e);
    }

    pub fn capturing(&self) -> bool {
        self.capture.is_some()
    }

    /// Assigns an externally captured key (such as a physical gamepad button) to the active
    /// capture slot, if any.
    pub fn feed_captured_key(&mut self, name: &str) -> bool {
        let Some(slot) = self.capture.take() else {
            return false;
        };
        self.selected = self.assign(slot, name);
        true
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
            (
                Slot::Button(_),
                Some(
                    Control::Tap { key, .. }
                    | Control::Hold { key, .. }
                    | Control::Toggle { key, .. }
                    | Control::Macro { key, .. },
                ),
            ) => key.clone(),
            (
                Slot::Joy(_, d),
                Some(Control::Joystick {
                    up,
                    left,
                    down,
                    right,
                    ..
                }),
            ) => [up, left, down, right]
                .get(d)
                .map(|s| (*s).clone())
                .unwrap_or_default(),
            (Slot::JoyWalk(_), Some(Control::Joystick { walk_key, .. })) => {
                walk_key.clone().unwrap_or_default()
            }
            (Slot::CamAds(_), Some(Control::Camera { ads_key, .. })) => {
                ads_key.clone().unwrap_or_default()
            }
            _ => String::new(),
        }
    }

    fn set(&mut self, s: Slot, k: String) {
        let Some(c) = s.control().and_then(|i| self.profile.controls.get_mut(i)) else {
            return;
        };
        match (s, c) {
            (
                Slot::Button(_),
                Control::Tap { key, .. }
                | Control::Hold { key, .. }
                | Control::Toggle { key, .. }
                | Control::Macro { key, .. },
            ) => *key = k,
            (
                Slot::Joy(_, d),
                Control::Joystick {
                    up,
                    left,
                    down,
                    right,
                    ..
                },
            ) => {
                if let Some(slot_key) = [up, left, down, right].into_iter().nth(d) {
                    *slot_key = k;
                }
            }
            (Slot::JoyWalk(_), Control::Joystick { walk_key, .. }) => {
                *walk_key = (!k.is_empty()).then_some(k)
            }
            (Slot::CamAds(_), Control::Camera { ads_key, .. }) => {
                *ads_key = (!k.is_empty()).then_some(k)
            }
            _ => {}
        }
    }

    /// Give `slot` the key `name`. Whoever had that key gets this slot's old key (swap); a button
    /// left without a key is removed. Returns the slot's updated control index, if any.
    fn assign(&mut self, slot: Slot, name: &str) -> Option<usize> {
        if name == self.profile.toggle_key {
            self.message = Some(format!(
                "{} {}",
                mv_keymap::short_label(name),
                tr(
                    self.language,
                    "toggles game mode; choose another key.",
                    "dùng để bật/tắt chế độ game, chọn phím khác."
                )
            ));
            return slot.control();
        }
        if matches!(slot, Slot::CamAds(_)) {
            self.set(slot, name.to_string());
            self.dirty = true;
            self.message = None;
            return slot.control();
        }
        let old = self.get(slot);
        for other in self.slots() {
            if other != slot && self.get(other) == name {
                self.set(other, old.clone());
            }
        }
        self.set(slot, name.to_string());
        let updated = self.drop_unassigned(Some(slot));
        self.dirty = true;
        self.message = None;
        updated
    }

    /// Remove buttons with no key (except `keep`).
    fn drop_unassigned(&mut self, keep: Option<Slot>) -> Option<usize> {
        let orig_keep = keep.and_then(|s| s.control());
        let orig_sel = self.selected;
        let orig_drag = self.dragging;
        let orig_place = self.place_step;
        let mut new_keep = orig_keep;
        let mut new_sel = orig_sel;
        let mut new_drag = orig_drag;
        let mut new_place_idx = orig_place.map(|(p, _)| p);
        let adjust = |cur: &mut Option<usize>, orig: Option<usize>, idx: usize| {
            if orig == Some(idx) {
                *cur = None;
            } else if let (Some(c), Some(o)) = (*cur, orig)
                && idx < o
            {
                *cur = Some(c - 1);
            }
        };
        let mut i = 0;
        self.profile.controls.retain(|c| {
            let idx = i;
            i += 1;
            let empty = matches!(c, Control::Tap { key, .. } | Control::Hold { key, .. } | Control::Toggle { key, .. } | Control::Macro { key, .. } if key.is_empty());
            let drop = empty && Some(idx) != orig_keep;
            if drop {
                adjust(&mut new_keep, orig_keep, idx);
                adjust(&mut new_sel, orig_sel, idx);
                adjust(&mut new_drag, orig_drag, idx);
                adjust(&mut new_place_idx, orig_place.map(|(p, _)| p), idx);
            }
            !drop
        });
        self.selected = new_sel;
        self.dragging = new_drag;
        self.place_step = new_place_idx.zip(orig_place.map(|(_, s)| s));
        new_keep
    }

    // Input

    /// Called from the raw-input hook while capturing: takes the next key or mouse button.
    /// `on_picture` tells whether a pointer press happened over the picture.
    pub fn capture_event(&mut self, ev: &egui::Event, on_picture: impl Fn(Pos2) -> bool) -> bool {
        let Some(slot) = self.capture else {
            return false;
        };
        let name = match ev {
            egui::Event::Key {
                key,
                physical_key,
                pressed: true,
                repeat: false,
                ..
            } => {
                if *key == egui::Key::Escape {
                    self.capture = None;
                    self.drop_unassigned(None);
                    return true;
                }
                Some(crate::app::key_name(physical_key.unwrap_or(*key)))
            }
            egui::Event::PointerButton {
                pos,
                button,
                pressed: true,
                ..
            } if on_picture(*pos) => crate::app::mouse_button_name(*button).map(str::to_string),
            egui::Event::Key { .. } | egui::Event::Text(_) => return true,
            _ => None,
        };
        let Some(name) = name else { return false };
        if name == self.profile.toggle_key {
            // Refused: keep waiting for another key.
            self.message = Some(format!(
                "{} {}",
                mv_keymap::short_label(&name),
                tr(
                    self.language,
                    "toggles game mode; press another key.",
                    "dùng để bật/tắt chế độ game: bấm phím khác."
                )
            ));
            return true;
        }
        self.capture = None;
        self.assign(slot, &name);
        true
    }

    /// Modifier keys arrive as modifier state, not key events.
    pub fn capture_modifiers(&mut self, before: egui::Modifiers, now: egui::Modifiers) {
        let Some(slot) = self.capture else { return };
        let Some(((name, _), _)) = crate::app::modifier_states(&now)
            .into_iter()
            .zip(crate::app::modifier_states(&before))
            .find(|((_, is_now), (_, was))| !was && *is_now)
        else {
            return;
        };
        self.capture = None;
        self.assign(slot, name);
    }

    fn hit(&self, rect: Rect, p: Pos2) -> Option<usize> {
        let mut best: Option<(usize, f32)> = None;
        for (i, c) in self.profile.controls.iter().enumerate() {
            let cp = pos_of(c);
            let at = Pos2::new(
                rect.min.x + cp[0] * rect.width(),
                rect.min.y + cp[1] * rect.height(),
            );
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
        let resp = ui.interact(
            rect,
            ui.id().with("editor-picture"),
            egui::Sense::click_and_drag(),
        );
        let to_view = |p: Pos2| {
            [
                (p.x - rect.min.x) / rect.width(),
                (p.y - rect.min.y) / rect.height(),
            ]
        };
        if resp.drag_started()
            && let Some(p) = resp.interact_pointer_pos()
        {
            self.dragging = self.hit(rect, p);
            if self.dragging.is_some() {
                self.selected = self.dragging;
            }
        }
        if resp.dragged()
            && let (Some(i), Some(p)) = (self.dragging, resp.interact_pointer_pos())
        {
            set_pos(&mut self.profile.controls[i], to_view(p));
            self.dirty = true;
        }
        if resp.drag_stopped() {
            self.dragging = None;
        }
        if resp.clicked()
            && self.capture.is_none()
            && let Some(p) = resp.interact_pointer_pos()
        {
            if let Some((control, step)) = self.place_step.take() {
                if let Some(Control::Macro { steps, .. }) = self.profile.controls.get_mut(control)
                    && let Some(target) = steps.get_mut(step)
                {
                    target.pos = to_view(p).map(|v| v.clamp(0.0, 1.0));
                    self.dirty = true;
                }
                return;
            }
            match self.hit(rect, p) {
                Some(i) => self.selected = Some(i),
                None => {
                    self.profile.controls.push(Control::Tap {
                        key: String::new(),
                        pos: to_view(p),
                    });
                    let i = self.profile.controls.len() - 1;
                    self.selected = Some(i);
                    self.capture = Some(Slot::Button(i));
                    self.dirty = true;
                }
            }
        }
    }

    // Drawing

    pub fn draw(&self, painter: &egui::Painter, rect: Rect) {
        for (i, c) in self.profile.controls.iter().enumerate() {
            let p = pos_of(c);
            let at = Pos2::new(
                rect.min.x + p[0] * rect.width(),
                rect.min.y + p[1] * rect.height(),
            );
            let selected = self.selected == Some(i);
            let fg = if selected {
                crate::ACCENT_LIGHT
            } else {
                Color32::WHITE
            };
            let bg = if selected {
                Color32::from_rgba_unmultiplied(10, 132, 255, 70)
            } else {
                Color32::from_black_alpha(160)
            };
            let stroke = Stroke::new(if selected { 2.5_f32 } else { 1.5_f32 }, fg);
            match c {
                Control::Joystick {
                    radius,
                    up,
                    left,
                    down,
                    right,
                    ..
                } => {
                    let r = radius * rect.width();
                    painter.circle_stroke(at, r, stroke);
                    painter.circle_filled(at, 4.0, fg);
                    let label = format!("{up} {left} {down} {right}");
                    self.label(painter, Pos2::new(at.x, at.y + r + 12.0), &label, fg, bg);
                }
                Control::Camera { region, .. } => {
                    let reg = Rect::from_min_max(
                        Pos2::new(
                            rect.min.x + region[0] * rect.width(),
                            rect.min.y + region[1] * rect.height(),
                        ),
                        Pos2::new(
                            rect.min.x + region[2] * rect.width(),
                            rect.min.y + region[3] * rect.height(),
                        ),
                    );
                    if selected {
                        painter.rect_stroke(
                            reg,
                            CornerRadius::same(4),
                            Stroke::new(1.0_f32, fg.gamma_multiply(0.6)),
                            egui::StrokeKind::Inside,
                        );
                    }
                    painter.line_segment([at - Vec2::X * 14.0, at + Vec2::X * 14.0], stroke);
                    painter.line_segment([at - Vec2::Y * 14.0, at + Vec2::Y * 14.0], stroke);
                    self.label(painter, Pos2::new(at.x, at.y + 24.0), "Camera", fg, bg);
                }
                Control::Tap { key, .. }
                | Control::Hold { key, .. }
                | Control::Toggle { key, .. }
                | Control::Macro { key, .. } => {
                    let waiting = self.capture == Some(Slot::Button(i));
                    let text = if waiting {
                        "...".into()
                    } else if key.is_empty() {
                        "?".into()
                    } else {
                        mv_keymap::short_label(key)
                    };
                    if let Control::Macro { steps, .. } = c
                        && steps.len() > 1
                    {
                        let step_stroke = Stroke::new(
                            if selected { 2.0_f32 } else { 1.2_f32 },
                            fg.gamma_multiply(0.8),
                        );
                        let mut prev = at;
                        for (idx, step) in steps.iter().enumerate().skip(1) {
                            let pt = Pos2::new(
                                rect.min.x + step.pos[0] * rect.width(),
                                rect.min.y + step.pos[1] * rect.height(),
                            );
                            painter.line_segment([prev, pt], step_stroke);
                            let badge = format!("{}", idx + 1);
                            let sg = painter.layout_no_wrap(badge, FontId::monospace(10.0), fg);
                            let sr = (sg.size().x / 2.0 + 5.0).max(10.0);
                            painter.circle_filled(pt, sr, bg);
                            painter.circle_stroke(pt, sr, step_stroke);
                            painter.galley(pt - sg.size() / 2.0, sg, fg);
                            prev = pt;
                        }
                    }
                    let g = painter.layout_no_wrap(text, FontId::monospace(12.0), fg);
                    let r = (g.size().x / 2.0 + 7.0).max(14.0);
                    painter.circle_filled(at, r, bg);
                    painter.circle_stroke(at, r, stroke);
                    if matches!(c, Control::Hold { .. }) {
                        painter.circle_stroke(
                            at,
                            r + 3.0,
                            Stroke::new(1.0_f32, fg.gamma_multiply(0.7)),
                        );
                    }
                    painter.galley(at - g.size() / 2.0, g, fg);
                }
            }
        }
        let hint = if self.place_step.is_some() {
            tr(
                self.language,
                "Click the picture to place this macro step",
                "Click trên hình để đặt vị trí bước macro",
            )
        } else if self.capture.is_some() {
            tr(
                self.language,
                "Press a key or mouse button on the picture - Esc to cancel",
                "Bấm phím hoặc nút chuột (trên hình) để gán - Esc để huỷ",
            )
        } else {
            tr(
                self.language,
                "Empty space: add - Drag: move - Button: edit",
                "Click chỗ trống: thêm nút - Kéo: di chuyển - Click nút: chọn để sửa",
            )
        };
        let g = painter.layout_no_wrap(hint.into(), FontId::proportional(14.0), Color32::WHITE);
        let r = Rect::from_center_size(
            Pos2::new(rect.center().x, rect.top() + 18.0),
            g.size() + Vec2::new(18.0, 8.0),
        );
        painter.rect_filled(
            r,
            CornerRadius::same(crate::R_SMALL),
            Color32::from_rgba_unmultiplied(20, 20, 24, 215),
        );
        painter.rect_stroke(
            r,
            CornerRadius::same(crate::R_SMALL),
            Stroke::new(1.0_f32, crate::HAIRLINE),
            egui::StrokeKind::Inside,
        );
        painter.galley(r.center() - g.size() / 2.0, g, Color32::WHITE);
    }

    fn label(&self, painter: &egui::Painter, at: Pos2, text: &str, fg: Color32, bg: Color32) {
        let g = painter.layout_no_wrap(text.into(), FontId::monospace(12.0), fg);
        painter.rect_filled(
            Rect::from_center_size(at, g.size() + Vec2::new(10.0, 4.0)),
            CornerRadius::same(6),
            bg,
        );
        painter.galley(at - g.size() / 2.0, g, fg);
    }

    // Side panel

    fn key_button(&mut self, ui: &mut egui::Ui, slot: Slot, label: &str) {
        let lang = self.language;
        ui.horizontal(|ui| {
            ui.label(label);
            let k = self.get(slot);
            let text = if self.capture == Some(slot) {
                tr(lang, "Press a key...", "Bấm phím...").to_string()
            } else if k.is_empty() {
                tr(lang, "(none)", "(chưa có)").to_string()
            } else {
                k
            };
            if ui
                .add(
                    egui::Button::new(RichText::new(text).monospace())
                        .selected(self.capture == Some(slot)),
                )
                .clicked()
            {
                self.capture = if self.capture == Some(slot) {
                    None
                } else {
                    Some(slot)
                };
            }
        });
    }

    pub fn panel(&mut self, ui: &mut egui::Ui) -> Action {
        let lang = self.language;
        let mut action = Action::None;
        ui.heading(tr(lang, "Edit keys", "Sửa phím"));
        ui.horizontal(|ui| {
            ui.label(tr(lang, "Name:", "Tên:"));
            if ui.text_edit_singleline(&mut self.profile.name).changed() {
                self.dirty = true;
            }
        });
        ui.horizontal(|ui| {
            if ui
                .add_enabled(
                    self.capture.is_none(),
                    egui::Button::new(RichText::new(tr(lang, "Save", "Lưu")).strong()),
                )
                .clicked()
            {
                self.drop_unassigned(None);
                let joy_missing = self
                    .slots()
                    .into_iter()
                    .any(|s| matches!(s, Slot::Joy(..)) && self.get(s).is_empty());
                match if joy_missing {
                    Err(tr(
                        lang,
                        "Joystick is missing keys: select it and assign all four directions.",
                        "Joystick còn thiếu phím: chọn joystick và gán đủ 4 hướng.",
                    )
                    .to_string())
                } else {
                    self.profile.validate()
                } {
                    Ok(()) => action = Action::Save(self.profile.clone()),
                    Err(e) => self.message = Some(e),
                }
            }
            if ui.button(tr(lang, "Cancel", "Huỷ")).clicked() {
                action = Action::Cancel;
            }
            if self.dirty {
                ui.label(RichText::new(tr(lang, "unsaved", "chưa lưu")).weak());
            }
        });
        if let Some(m) = &self.message {
            ui.colored_label(crate::BAD, m);
        }
        ui.separator();

        let has_joy = self
            .profile
            .controls
            .iter()
            .any(|c| matches!(c, Control::Joystick { .. }));
        let has_cam = self
            .profile
            .controls
            .iter()
            .any(|c| matches!(c, Control::Camera { .. }));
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
                let mut i = self.profile.controls.len() - 1;
                for (d, k) in ["W", "A", "S", "D"].iter().enumerate() {
                    if let Some(next_i) = self.assign(Slot::Joy(i, d), k) {
                        i = next_i;
                    }
                }
                self.selected = Some(i);
            }
            if !has_cam && ui.button("+ Camera").clicked() {
                self.profile.controls.push(Control::Camera {
                    anchor: [0.6, 0.42],
                    region: [0.32, 0.08, 0.96, 0.92],
                    sensitivity: [0.0004, 0.0004],
                    ads_key: None,
                    ads_scale: 0.65,
                });
                self.selected = Some(self.profile.controls.len() - 1);
                self.dirty = true;
            }
            if ui.button("+ Macro").clicked() {
                self.profile.controls.push(Control::Macro {
                    key: String::new(),
                    steps: vec![MacroStep {
                        pos: [0.5, 0.5],
                        delay_ms: 0,
                    }],
                });
                let i = self.profile.controls.len() - 1;
                self.selected = Some(i);
                self.capture = Some(Slot::Button(i));
                self.dirty = true;
            }
        });

        let Some(i) = self.selected.filter(|&i| i < self.profile.controls.len()) else {
            ui.add_space(6.0);
            ui.label(
                RichText::new(tr(
                    lang,
                    "Select a button on the picture to edit, or click empty space to add one.",
                    "Chọn một nút trên hình để sửa, hoặc click chỗ trống để thêm nút mới.",
                ))
                .weak(),
            );
            self.list(ui);
            return action;
        };
        ui.add_space(4.0);
        ui.label(RichText::new(kind_label(&self.profile.controls[i], self.language)).strong());
        match self.profile.controls[i].clone() {
            Control::Joystick {
                mut radius,
                walk_key,
                ..
            } => {
                for (d, name) in (if lang == Language::English {
                    ["Up", "Left", "Down", "Right"]
                } else {
                    ["Lên", "Trái", "Xuống", "Phải"]
                })
                .iter()
                .enumerate()
                {
                    self.key_button(ui, Slot::Joy(i, d), name);
                }
                if walk_key.is_some() {
                    self.key_button(
                        ui,
                        Slot::JoyWalk(i),
                        tr(lang, "Walk (hold)", "Đi chậm (giữ)"),
                    );
                } else if ui
                    .small_button(tr(lang, "+ Walk key", "+ Phím đi chậm"))
                    .clicked()
                {
                    self.assign(Slot::JoyWalk(i), "AltLeft");
                }
                if ui
                    .add(egui::Slider::new(&mut radius, 0.03..=0.18).text(tr(
                        lang,
                        "Radius",
                        "Bán kính",
                    )))
                    .changed()
                {
                    if let Control::Joystick { radius: r, .. } = &mut self.profile.controls[i] {
                        *r = radius;
                    }
                    self.dirty = true;
                }
            }
            Control::Camera {
                ads_key, ads_scale, ..
            } => {
                let mut scale = ads_scale;
                let has_ads = ads_key.is_some();
                ui.label(tr(
                    lang,
                    "Drag the + to an empty area of the game screen. Adjust sensitivity in Settings.",
                    "Kéo dấu + tới chỗ trống trên màn hình game (không đè lên nút). Độ nhạy chỉnh trong Cài đặt.",
                ));
                ui.add_space(4.0);
                self.key_button(
                    ui,
                    Slot::CamAds(i),
                    tr(lang, "ADS / Scope key:", "Phím ngắm (ADS):"),
                );
                if has_ads
                    && ui
                        .small_button(tr(lang, "Clear ADS key", "Xoá phím ngắm"))
                        .clicked()
                {
                    if let Control::Camera { ads_key, .. } = &mut self.profile.controls[i] {
                        *ads_key = None;
                    }
                    self.dirty = true;
                }
                if ui
                    .add(egui::Slider::new(&mut scale, 0.15_f32..=1.5_f32).text(tr(
                        lang,
                        "ADS sensitivity scale",
                        "Tỉ lệ nhạy khi ngắm",
                    )))
                    .changed()
                {
                    if let Control::Camera { ads_scale: s, .. } = &mut self.profile.controls[i] {
                        *s = scale;
                    }
                    self.dirty = true;
                }
            }
            Control::Tap { key, pos }
            | Control::Hold { key, pos }
            | Control::Toggle { key, pos } => {
                self.key_button(ui, Slot::Button(i), tr(lang, "Key:", "Phím:"));
                let mut kind = match &self.profile.controls[i] {
                    Control::Tap { .. } => 0,
                    Control::Hold { .. } => 1,
                    _ => 2,
                };
                let before = kind;
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut kind, 0, tr(lang, "Tap", "Chạm nhanh"))
                        .on_hover_text(tr(
                            lang,
                            "Press key to tap once",
                            "Bấm phím = chạm 1 cái (nhảy, nạp đạn, ...)",
                        ));
                    ui.selectable_value(&mut kind, 1, tr(lang, "Hold", "Giữ"))
                        .on_hover_text(tr(
                            lang,
                            "Hold key to keep finger down",
                            "Giữ phím = giữ ngón (bắn, chạy, ...)",
                        ));
                    ui.selectable_value(&mut kind, 2, tr(lang, "Toggle", "Bật/tắt"))
                        .on_hover_text(tr(
                            lang,
                            "Press once to hold, again to release",
                            "Bấm lần 1 giữ ngón, lần 2 nhả",
                        ));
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
            Control::Macro { .. } => {
                self.key_button(ui, Slot::Button(i), tr(lang, "Key:", "Phím:"));
                ui.label(tr(lang, "Drag the macro marker to set the first step. Enter 0..1 coordinates for later steps.", "Kéo dấu macro trên hình để đặt bước đầu. Các bước còn lại nhập tọa độ 0..1."));
                if let Control::Macro { steps, .. } = &mut self.profile.controls[i] {
                    let mut remove = None;
                    for (n, step) in steps.iter_mut().enumerate() {
                        ui.separator();
                        ui.horizontal(|ui| {
                            ui.label(format!("{} {}", tr(lang, "Step", "Bước"), n + 1));
                            if ui
                                .small_button(tr(lang, "Place on picture", "Đặt trên hình"))
                                .clicked()
                            {
                                self.place_step = Some((i, n));
                            }
                            if n > 0 && ui.small_button(tr(lang, "Delete", "Xoá")).clicked() {
                                remove = Some(n);
                            }
                        });
                        self.dirty |= ui
                            .add(egui::Slider::new(&mut step.pos[0], 0.0..=1.0).text("X"))
                            .changed();
                        self.dirty |= ui
                            .add(egui::Slider::new(&mut step.pos[1], 0.0..=1.0).text("Y"))
                            .changed();
                        self.dirty |= ui
                            .add(egui::Slider::new(&mut step.delay_ms, 0..=2000).text(tr(
                                lang,
                                "Delay (ms)",
                                "Chờ (ms)",
                            )))
                            .changed();
                    }
                    if let Some(n) = remove {
                        steps.remove(n);
                        self.place_step = None;
                        self.dirty = true;
                    }
                    if steps.len() < 32
                        && let Some(last_pos) = steps.last().map(|s| s.pos)
                        && ui.button(tr(lang, "+ Tap step", "+ Bước chạm")).clicked()
                    {
                        steps.push(MacroStep {
                            pos: last_pos,
                            delay_ms: 100,
                        });
                        self.dirty = true;
                    }
                }
            }
        }
        if ui
            .button(RichText::new(tr(lang, "Delete", "Xoá")).color(crate::BAD))
            .clicked()
        {
            self.profile.controls.remove(i);
            self.selected = None;
            self.capture = None;
            self.place_step = None;
            self.dirty = true;
        }
        self.list(ui);
        action
    }

    fn list(&mut self, ui: &mut egui::Ui) {
        let lang = self.language;
        ui.add_space(8.0);
        ui.separator();
        ui.label(RichText::new(tr(lang, "All buttons", "Tất cả nút")).strong());
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                for i in 0..self.profile.controls.len() {
                    let c = &self.profile.controls[i];
                    let keys = match c {
                        Control::Joystick {
                            up,
                            left,
                            down,
                            right,
                            ..
                        } => format!("{up}{left}{down}{right}"),
                        Control::Camera { .. } => tr(lang, "mouse", "chuột").into(),
                        Control::Tap { key, .. }
                        | Control::Hold { key, .. }
                        | Control::Toggle { key, .. }
                        | Control::Macro { key, .. } => key.clone(),
                    };
                    let selected = self.selected == Some(i);
                    let row_bg = if selected {
                        crate::ACCENT
                    } else {
                        Color32::TRANSPARENT
                    };
                    let badge_bg = if selected {
                        Color32::from_rgba_unmultiplied(255, 255, 255, 40)
                    } else {
                        crate::RAISED
                    };
                    let badge_stroke = if selected {
                        Stroke::NONE
                    } else {
                        Stroke::new(1.0_f32, crate::HAIRLINE)
                    };
                    let fg = if selected {
                        Color32::WHITE
                    } else {
                        Color32::from_rgb(220, 220, 224)
                    };
                    let resp = egui::Frame::new()
                        .fill(row_bg)
                        .corner_radius(CornerRadius::same(crate::R_SMALL))
                        .inner_margin(egui::Margin::symmetric(6, 4))
                        .show(ui, |ui| {
                            ui.set_min_width(ui.available_width());
                            ui.horizontal(|ui| {
                                let badge_frame = egui::Frame::new()
                                    .fill(badge_bg)
                                    .stroke(badge_stroke)
                                    .corner_radius(CornerRadius::same(crate::R_SMALL))
                                    .inner_margin(egui::Margin::symmetric(6, 2));
                                badge_frame.show(ui, |ui| {
                                    ui.set_min_size(Vec2::new(74.0, 18.0));
                                    ui.with_layout(
                                        egui::Layout::centered_and_justified(
                                            egui::Direction::LeftToRight,
                                        ),
                                        |ui| {
                                            ui.label(
                                                RichText::new(&keys)
                                                    .monospace()
                                                    .size(12.0)
                                                    .color(fg),
                                            );
                                        },
                                    );
                                });
                                ui.add_space(6.0);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(kind_label(c, self.language)).color(fg),
                                    )
                                    .truncate(),
                                );
                            });
                        })
                        .response
                        .interact(egui::Sense::click());
                    if resp.clicked() {
                        self.selected = Some(i);
                    }
                }
            });
    }
}

impl Slot {
    fn control(self) -> Option<usize> {
        match self {
            Slot::Button(i) | Slot::Joy(i, _) | Slot::JoyWalk(i) | Slot::CamAds(i) => Some(i),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vietnamese_slug_folds_diacritics_without_collision() {
        assert_eq!(slug("Free Fire Pro"), "free-fire-pro");
        let s1 = slug("Bắn Súng");
        let s2 = slug("Bàn Sưng");
        assert!(s1.starts_with("ban-sung-"));
        assert!(s2.starts_with("ban-sung-"));
        assert_ne!(s1, s2);
    }
}
