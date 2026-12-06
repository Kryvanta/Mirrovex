//! Mirrovex keymap: a game profile (JSON) and the engine that turns keyboard / mouse input into
//! multi-touch on a [`TouchState`].
//!
//! Pure logic, no I/O and no clock of its own (callers pass `now`), so it is unit-tested here.
//!
//! * Positions in a profile are **view space**: 0..1 across the picture as the player sees it
//!   (for a landscape game: u left to right, v top to bottom of the landscape picture).
//! * Key names are winit `KeyCode` names with the `Key`/`Digit` prefix dropped
//!   (`W`, `1`, `Space`, `ShiftLeft`, `Backquote`, `Tab`, etc.) plus `MouseLeft`, `MouseRight`,
//!   `MouseMiddle`. See [`key_name_is_known`].
//!
//! Finger slots: joystick = 0, camera = 1, buttons borrow 2..4 (and 0/1 are never borrowed, so
//! moving and looking always have a finger). A slot is reused only after its release has been
//! sent (`TouchState::is_free`), so a lift and the next press never merge into one move.
//!
//! Macros are finite sequences of taps triggered by one key press.

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use mv_touch::{MAX_CONTACTS, Orientation, TouchState, ViewPoint};
use serde::{Deserialize, Serialize};

pub const JOYSTICK_SLOT: usize = 0;
pub const CAMERA_SLOT: usize = 1;
pub const POOL_FROM: usize = 2;
/// How long a `tap` control keeps its finger down, whatever the key does.
pub const TAP_DURATION: Duration = Duration::from_millis(60);
/// Joystick: hold the finger at the centre this long before dragging (Free Fire ignores a
/// drag that starts at the same instant as the touch).
pub const JOY_SETTLE: Duration = Duration::from_millis(22);
/// ...then drag out over this long, in steps, like a thumb would.
pub const JOY_DRAG: Duration = Duration::from_millis(20);
/// Camera: after landing at the anchor, hold still this long before following the mouse
/// (same reason as [`JOY_SETTLE`]); motion meanwhile is kept and applied afterwards.
pub const CAM_SETTLE: Duration = Duration::from_millis(8);
/// Wait at the region edge briefly before releasing so iOS receives the edge move cleanly.
pub const CAM_EDGE_HOLD: Duration = Duration::from_millis(5);
/// Wait between lifting at the region edge and re-landing at anchor so iOS sees two
/// distinct touches instead of a backward teleport across the screen.
pub const CAM_RECENTER_GAP: Duration = Duration::from_millis(12);
/// Silently lift and pre-park the camera finger back at the anchor after brief mouse idle.
pub const CAM_IDLE_RECENTER: Duration = Duration::from_millis(120);
const CAM_IDLE_DEADZONE: f32 = 0.06;
const CAM_MAX_PENDING: f32 = 2.0;

fn default_toggle_key() -> String {
    "Backquote".into()
}
fn default_walk_scale() -> f32 {
    0.5
}
fn default_ads_scale() -> f32 {
    0.65
}

/// A game's control layout.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Profile {
    pub name: String,
    /// Bundle id of the game, informational.
    #[serde(default)]
    pub game: Option<String>,
    /// Key that switches between game mode (mouse captured) and normal mouse = touch.
    #[serde(default = "default_toggle_key")]
    pub toggle_key: String,
    pub controls: Vec<Control>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Control {
    /// Four keys drag one finger around `center`; diagonals normalised. `walk_key` held = shorter
    /// throw (`walk_scale` × radius) for games that walk on a half-pushed stick.
    Joystick {
        up: String,
        left: String,
        down: String,
        right: String,
        center: [f32; 2],
        radius: f32,
        #[serde(default)]
        walk_key: Option<String>,
        #[serde(default = "default_walk_scale")]
        walk_scale: f32,
    },
    /// Mouse motion drags a finger that starts at `anchor`; when it leaves `region`
    /// ([u0, v0, u1, v1]) it is lifted and put back at `anchor`. `sensitivity` is view units per
    /// mouse count, [horizontal, vertical]. Optional `ads_key` scales sensitivity by `ads_scale`
    /// while held (or toggled).
    Camera {
        anchor: [f32; 2],
        region: [f32; 4],
        sensitivity: [f32; 2],
        #[serde(default)]
        ads_key: Option<String>,
        #[serde(default = "default_ads_scale")]
        ads_scale: f32,
    },
    /// Finger down while the key is held.
    Hold { key: String, pos: [f32; 2] },
    /// Short tap on key press (finger up after [`TAP_DURATION`]), regardless of how long the key is held.
    Tap { key: String, pos: [f32; 2] },
    /// First press puts the finger down, second press lifts it.
    Toggle { key: String, pos: [f32; 2] },
    /// A finite sequence of taps. Each delay is measured from the previous tap's release.
    Macro { key: String, steps: Vec<MacroStep> },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MacroStep {
    pub pos: [f32; 2],
    #[serde(default)]
    pub delay_ms: u32,
}

impl Control {
    /// Returns true if this control listens to `target` without allocating.
    pub fn matches_key(&self, target: &str) -> bool {
        match self {
            Control::Joystick {
                up,
                left,
                down,
                right,
                walk_key,
                ..
            } => {
                up == target
                    || left == target
                    || down == target
                    || right == target
                    || walk_key.as_deref() == Some(target)
            }
            Control::Camera { .. } => false,
            Control::Hold { key, .. }
            | Control::Tap { key, .. }
            | Control::Toggle { key, .. }
            | Control::Macro { key, .. } => key == target,
        }
    }

    /// Key(s) this control listens to.
    pub fn keys(&self) -> Vec<&str> {
        match self {
            Control::Joystick {
                up,
                left,
                down,
                right,
                walk_key,
                ..
            } => {
                let mut k = vec![up.as_str(), left.as_str(), down.as_str(), right.as_str()];
                if let Some(w) = walk_key {
                    k.push(w);
                }
                k
            }
            Control::Camera { .. } => vec![],
            Control::Hold { key, .. }
            | Control::Tap { key, .. }
            | Control::Toggle { key, .. }
            | Control::Macro { key, .. } => vec![key],
        }
    }
}

impl Profile {
    pub fn from_json(s: &str) -> Result<Self, String> {
        let p: Profile = serde_json::from_str(s).map_err(|e| format!("profile JSON: {e}"))?;
        p.validate()?;
        Ok(p)
    }

    pub fn validate(&self) -> Result<(), String> {
        let in01 = |v: f32| (0.0..=1.0).contains(&v);
        let pt = |p: &[f32; 2], what: &str| {
            if in01(p[0]) && in01(p[1]) {
                Ok(())
            } else {
                Err(format!("{what}: position {p:?} outside 0..1"))
            }
        };
        let mut joysticks = 0;
        let mut cameras = 0;
        let mut used = HashSet::new();
        for c in &self.controls {
            match c {
                Control::Joystick {
                    center,
                    radius,
                    walk_scale,
                    ..
                } => {
                    joysticks += 1;
                    pt(center, "joystick")?;
                    if !(*radius > 0.0 && *radius < 0.5)
                        || !(*walk_scale > 0.0 && *walk_scale <= 1.0)
                    {
                        return Err(
                            "joystick: radius must be in (0, 0.5), walk_scale in (0, 1]".into()
                        );
                    }
                }
                Control::Camera {
                    anchor,
                    region,
                    sensitivity,
                    ads_key,
                    ads_scale,
                } => {
                    cameras += 1;
                    pt(anchor, "camera anchor")?;
                    let [u0, v0, u1, v1] = *region;
                    if !(region.iter().all(|&v| in01(v)) && u0 < u1 && v0 < v1) {
                        return Err(format!("camera: bad region {region:?}"));
                    }
                    if !(u0..=u1).contains(&anchor[0]) || !(v0..=v1).contains(&anchor[1]) {
                        return Err("camera: anchor must be inside region".into());
                    }
                    if sensitivity.iter().any(|s| s.is_nan() || *s <= 0.0) {
                        return Err("camera: sensitivity must be > 0".into());
                    }
                    if let Some(k) = ads_key
                        && (!key_name_is_known(k) || k == &self.toggle_key)
                    {
                        return Err(format!("camera: invalid ads_key {k:?}"));
                    }
                    if !ads_scale.is_finite() || !(0.1..=2.0).contains(ads_scale) {
                        return Err("camera: ads_scale must be in [0.1, 2.0]".into());
                    }
                }
                Control::Hold { pos, key }
                | Control::Tap { pos, key }
                | Control::Toggle { pos, key } => {
                    pt(pos, key)?;
                }
                Control::Macro { key, steps } => {
                    if steps.is_empty() || steps.len() > 32 {
                        return Err(format!("macro {key}: expected 1..32 steps"));
                    }
                    for step in steps {
                        pt(&step.pos, key)?;
                        if step.delay_ms > 10_000 {
                            return Err(format!("macro {key}: delay must be at most 10000 ms"));
                        }
                    }
                }
            }
            for k in c.keys() {
                if !key_name_is_known(k) {
                    return Err(format!("unknown key name {k:?}"));
                }
                if !used.insert(k.to_string()) {
                    return Err(format!("key {k:?} is bound twice"));
                }
            }
        }
        if !key_name_is_known(&self.toggle_key) || used.contains(&self.toggle_key) {
            return Err(format!(
                "toggle_key {:?} unknown or already bound",
                self.toggle_key
            ));
        }
        if joysticks > 1 || cameras > 1 {
            return Err("at most one joystick and one camera".into());
        }
        Ok(())
    }
}

/// Accepts the names the app produces: single letters/digits, `Mouse*`, and the remaining winit
/// `KeyCode` names (checked loosely: ASCII alphanumeric, starts upper-case).
pub fn key_name_is_known(k: &str) -> bool {
    !k.is_empty()
        && k.chars().all(|c| c.is_ascii_alphanumeric())
        && (k.len() == 1 || k.starts_with(|c: char| c.is_ascii_uppercase()))
}

/// Something to draw over the picture so the player sees where each key presses.
#[derive(Debug, Clone, PartialEq)]
pub struct Marker {
    pub pos: [f32; 2],
    /// Radius in view units (joystick/camera) or 0 for a button.
    pub radius: f32,
    pub label: String,
    pub active: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum JoyPhase {
    Idle,
    /// Wants a finger but slot 0 is still releasing.
    Waiting,
    /// Finger down at the centre since this instant; dragged out by `tick`.
    Starting(Instant),
    Active,
}

#[derive(Debug, Clone, Copy)]
struct ButtonRt {
    slot: Option<usize>,
    pressed_at: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
enum MacroPhase {
    Idle,
    Waiting {
        step: usize,
        due: Instant,
    },
    Down {
        step: usize,
        at: Instant,
    },
    Releasing {
        step: usize,
        at: Instant,
        slot: usize,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum CamState {
    Up,
    /// Moved to the region boundary; waits briefly before releasing so the edge move goes out first.
    FinishingEdge {
        at: Instant,
        pending: [f32; 2],
    },
    /// Finger lifted at the region edge; waits `CAM_RECENTER_GAP` before re-landing at anchor.
    Recentering {
        at: Instant,
        pending: [f32; 2],
    },
    /// Finger resting on the anchor since `at`; `pending` = motion (view units) to apply.
    Landing {
        at: Instant,
        pending: [f32; 2],
    },
    Down {
        pos: [f32; 2],
        last_move: Instant,
    },
}

struct CameraSpec<'a> {
    anchor: [f32; 2],
    region: [f32; 4],
    sensitivity: [f32; 2],
    ads_key: Option<&'a str>,
    ads_scale: f32,
}

#[derive(Debug, Clone)]
pub struct Engine {
    profile: Profile,
    orientation: Orientation,
    keys_down: HashSet<String>,
    joy: JoyPhase,
    cam: CamState,
    /// Player tuning on top of the profile: [horizontal, vertical] sensitivity multipliers and axis inversion.
    cam_scale: [f32; 2],
    cam_ads_scale: f32,
    cam_invert: [bool; 2],
    buttons: Vec<ButtonRt>,
    macros: Vec<MacroPhase>,
    /// Picture width / height. View units are fractions of each side, so a vertical offset
    /// must be scaled by this to cover the same on-screen distance as a horizontal one.
    aspect: f32,
}

impl Engine {
    pub fn new(profile: Profile) -> Self {
        let n = profile.controls.len();
        Self {
            profile,
            orientation: Orientation::Ccw90,
            keys_down: HashSet::new(),
            joy: JoyPhase::Idle,
            cam: CamState::Up,
            cam_scale: [1.0, 1.0],
            cam_ads_scale: 1.0,
            cam_invert: [false, false],
            buttons: vec![
                ButtonRt {
                    slot: None,
                    pressed_at: None
                };
                n
            ],
            macros: vec![MacroPhase::Idle; n],
            aspect: 1.0,
        }
    }

    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    pub fn toggle_key(&self) -> &str {
        &self.profile.toggle_key
    }

    /// Short-lived gesture transitions need a faster UI tick than steady held contacts.
    pub fn needs_fast_tick(&self) -> bool {
        matches!(self.joy, JoyPhase::Waiting | JoyPhase::Starting(_))
            || matches!(
                self.cam,
                CamState::FinishingEdge { .. }
                    | CamState::Recentering { .. }
                    | CamState::Landing { .. }
            )
            || self
                .macros
                .iter()
                .any(|phase| !matches!(phase, MacroPhase::Idle))
            || self
                .profile
                .controls
                .iter()
                .zip(&self.buttons)
                .any(|(control, button)| {
                    matches!(control, Control::Tap { .. }) && button.pressed_at.is_some()
                })
    }

    /// Positions are in view space; the device point depends on how the picture is turned.
    pub fn set_orientation(&mut self, o: Orientation, t: &mut TouchState) {
        if o != self.orientation {
            self.release_all(t);
            self.orientation = o;
        }
    }

    /// Width / height of the picture (e.g. ~2.18 for a landscape iPhone 16 Pro). Joystick radius
    /// and camera sensitivity are given in widths; this keeps them round on screen.
    pub fn set_aspect(&mut self, aspect: f32) {
        if aspect.is_finite() && aspect > 0.0 {
            self.aspect = aspect;
        }
    }

    fn put(&self, t: &mut TouchState, slot: usize, p: [f32; 2]) {
        let _ = t.set(
            slot,
            self.orientation.view_to_device(ViewPoint::new(p[0], p[1])),
        );
    }

    /// Lift everything and forget held keys (leaving game mode, focus lost, rotation).
    pub fn release_all(&mut self, t: &mut TouchState) {
        for slot in 0..MAX_CONTACTS {
            let _ = t.release(slot);
        }
        self.keys_down.clear();
        self.joy = JoyPhase::Idle;
        self.cam = CamState::Up;
        self.buttons.fill(ButtonRt {
            slot: None,
            pressed_at: None,
        });
        self.macros.fill(MacroPhase::Idle);
    }

    /// A key or mouse button changed. Returns true if the profile uses it.
    pub fn key(&mut self, name: &str, pressed: bool, now: Instant, t: &mut TouchState) -> bool {
        log::debug!("key {name} {}", if pressed { "down" } else { "up" });
        let changed = if pressed {
            self.keys_down.insert(name.to_string())
        } else {
            self.keys_down.remove(name)
        };
        if !changed {
            return self.profile.controls.iter().any(|c| c.matches_key(name));
        }
        let mut used = false;
        for i in 0..self.profile.controls.len() {
            if !self.profile.controls[i].matches_key(name) {
                continue;
            }
            used = true;
            match &self.profile.controls[i] {
                Control::Joystick { .. } => self.update_joystick(now, t),
                Control::Hold { pos, .. } => {
                    let pos = *pos;
                    if pressed {
                        self.press_button(i, pos, now, t);
                    } else {
                        self.lift_button(i, t);
                    }
                }
                Control::Tap { pos, .. } => {
                    let pos = *pos;
                    if pressed && self.buttons[i].slot.is_none() {
                        self.press_button(i, pos, now, t);
                    }
                }
                Control::Toggle { pos, .. } => {
                    let pos = *pos;
                    if pressed {
                        if self.buttons[i].slot.is_some() {
                            self.lift_button(i, t);
                        } else {
                            self.press_button(i, pos, now, t);
                        }
                    }
                }
                Control::Macro { steps, .. } => {
                    if pressed && matches!(self.macros[i], MacroPhase::Idle) {
                        let delay_ms = steps[0].delay_ms;
                        self.macros[i] = MacroPhase::Waiting {
                            step: 0,
                            due: now + Duration::from_millis(delay_ms as u64),
                        };
                    }
                }
                Control::Camera { .. } => {}
            }
        }
        used
    }

    fn press_button(&mut self, i: usize, pos: [f32; 2], now: Instant, t: &mut TouchState) {
        match t.free_slot(POOL_FROM) {
            Ok(slot) => {
                self.put(t, slot, pos);
                self.buttons[i] = ButtonRt {
                    slot: Some(slot),
                    pressed_at: Some(now),
                };
            }
            Err(_) => log::warn!("all touch slots busy; dropped a button press"),
        }
    }

    fn lift_button(&mut self, i: usize, t: &mut TouchState) {
        if let Some(slot) = self.buttons[i].slot.take() {
            let _ = t.release(slot);
        }
        self.buttons[i].pressed_at = None;
    }

    fn joystick(&self) -> Option<(&Control, [f32; 2])> {
        let c = self
            .profile
            .controls
            .iter()
            .find(|c| matches!(c, Control::Joystick { .. }))?;
        let Control::Joystick {
            up,
            left,
            down,
            right,
            ..
        } = c
        else {
            return None;
        };
        let k = |n: &String| if self.keys_down.contains(n) { 1.0 } else { 0.0 };
        Some((c, [k(right) - k(left), k(down) - k(up)]))
    }

    fn joystick_target(&self) -> Option<[f32; 2]> {
        let (c, dir) = self.joystick()?;
        let Control::Joystick {
            center,
            radius,
            walk_key,
            walk_scale,
            ..
        } = c
        else {
            return None;
        };
        let len = (dir[0] * dir[0] + dir[1] * dir[1]).sqrt();
        if len == 0.0 {
            return None;
        }
        let walking = walk_key
            .as_ref()
            .is_some_and(|w| self.keys_down.contains(w));
        let r = radius * if walking { *walk_scale } else { 1.0 };
        Some([
            center[0] + dir[0] / len * r,
            center[1] + dir[1] / len * r * self.aspect,
        ])
    }

    fn joystick_center(&self) -> [f32; 2] {
        match self.joystick() {
            Some((Control::Joystick { center, .. }, _)) => *center,
            _ => [0.5, 0.5],
        }
    }

    fn update_joystick(&mut self, now: Instant, t: &mut TouchState) {
        if self.joystick().is_none() {
            return;
        }
        match (self.joystick_target(), self.joy) {
            (None, JoyPhase::Idle) => {}
            (None, _) => {
                let _ = t.release(JOYSTICK_SLOT);
                self.joy = JoyPhase::Idle;
            }
            (Some(_), JoyPhase::Idle | JoyPhase::Waiting) => {
                if t.is_free(JOYSTICK_SLOT) {
                    // Touch and hold at the centre; `tick` drags out once the game has seen
                    // the press (a press that is already a drag is ignored by Free Fire).
                    self.put(t, JOYSTICK_SLOT, self.joystick_center());
                    self.joy = JoyPhase::Starting(now);
                } else {
                    self.joy = JoyPhase::Waiting;
                }
            }
            (Some(_), JoyPhase::Starting(_)) => {} // tick drags toward the new target
            (Some(target), JoyPhase::Active) => self.put(t, JOYSTICK_SLOT, target),
        }
    }

    /// Player camera tuning: `scale` multiplies the profile sensitivity; `invert` flips
    /// [horizontal, vertical].
    pub fn set_camera_tuning(&mut self, scale: f32, invert: [bool; 2]) {
        self.set_camera_tuning_xy(scale, scale, invert);
    }

    /// Player camera tuning with independent horizontal and vertical multipliers.
    pub fn set_camera_tuning_xy(&mut self, scale_x: f32, scale_y: f32, invert: [bool; 2]) {
        if scale_x.is_finite() && scale_x > 0.0 {
            self.cam_scale[0] = scale_x;
        }
        if scale_y.is_finite() && scale_y > 0.0 {
            self.cam_scale[1] = scale_y;
        }
        self.cam_invert = invert;
    }

    /// Additional multiplier applied when the profile's ADS key is active.
    pub fn set_camera_ads_scale(&mut self, scale: f32) {
        if scale.is_finite() && scale > 0.0 {
            self.cam_ads_scale = scale;
        }
    }

    fn camera(&self) -> Option<CameraSpec<'_>> {
        self.profile.controls.iter().find_map(|c| match c {
            Control::Camera {
                anchor,
                region,
                sensitivity,
                ads_key,
                ads_scale,
            } => Some(CameraSpec {
                anchor: *anchor,
                region: *region,
                sensitivity: *sensitivity,
                ads_key: ads_key.as_deref(),
                ads_scale: *ads_scale,
            }),
            _ => None,
        })
    }

    fn is_ads_active(&self, ads_key: Option<&str>) -> bool {
        let Some(k) = ads_key else {
            return false;
        };
        if self.keys_down.contains(k) {
            return true;
        }
        self.profile
            .controls
            .iter()
            .zip(&self.buttons)
            .any(|(c, b)| matches!(c, Control::Toggle { key, .. } if key == k) && b.slot.is_some())
    }

    fn apply_camera_move(
        &mut self,
        from: [f32; 2],
        delta: [f32; 2],
        region: [f32; 4],
        now: Instant,
        t: &mut TouchState,
    ) {
        let [u0, v0, u1, v1] = region;
        let n = [from[0] + delta[0], from[1] + delta[1]];
        if (u0..=u1).contains(&n[0]) && (v0..=v1).contains(&n[1]) {
            if n != from {
                self.put(t, CAMERA_SLOT, n);
            }
            self.cam = CamState::Down {
                pos: n,
                last_move: now,
            };
        } else {
            // Move to the clamped edge first so none of the swipe before the wall is lost,
            // then lift cleanly once that edge move has been sent.
            let clamped = [n[0].clamp(u0, u1), n[1].clamp(v0, v1)];
            let overflow = [
                (n[0] - clamped[0]).clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
                (n[1] - clamped[1]).clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
            ];
            if (clamped[0] - from[0]).abs() > 1e-4 || (clamped[1] - from[1]).abs() > 1e-4 {
                self.put(t, CAMERA_SLOT, clamped);
                self.cam = CamState::FinishingEdge {
                    at: now,
                    pending: overflow,
                };
            } else {
                let _ = t.release(CAMERA_SLOT);
                self.cam = CamState::Recentering {
                    at: now,
                    pending: overflow,
                };
            }
        }
    }

    /// Raw mouse motion (counts) while the mouse is captured.
    pub fn mouse_delta(&mut self, dx: f64, dy: f64, now: Instant, t: &mut TouchState) {
        let Some(cam) = self.camera() else {
            return;
        };
        let (anchor, region, sens, ads_key, ads_scale) = (
            cam.anchor,
            cam.region,
            cam.sensitivity,
            cam.ads_key,
            cam.ads_scale,
        );
        let ads_mult = if self.is_ads_active(ads_key) {
            ads_scale * self.cam_ads_scale
        } else {
            1.0
        };
        let sign = |inv: bool| if inv { -1.0 } else { 1.0 };
        let d = [
            (dx as f32 * sens[0] * self.cam_scale[0] * ads_mult * sign(self.cam_invert[0]))
                .clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
            (dy as f32
                * sens[1]
                * self.cam_scale[1]
                * ads_mult
                * self.aspect
                * sign(self.cam_invert[1]))
            .clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
        ];
        match self.cam {
            CamState::Up => {
                if t.is_free(CAMERA_SLOT) {
                    // Touch and hold at the anchor; `tick` starts following after CAM_SETTLE.
                    self.put(t, CAMERA_SLOT, anchor);
                    self.cam = CamState::Landing {
                        at: now,
                        pending: d,
                    };
                }
            }
            CamState::FinishingEdge { at, pending } => {
                let next_pending = [
                    (pending[0] + d[0]).clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
                    (pending[1] + d[1]).clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
                ];
                if !t.is_dirty() && now.saturating_duration_since(at) >= CAM_EDGE_HOLD {
                    let _ = t.release(CAMERA_SLOT);
                    self.cam = CamState::Recentering {
                        at: now,
                        pending: next_pending,
                    };
                } else {
                    self.cam = CamState::FinishingEdge {
                        at,
                        pending: next_pending,
                    };
                }
            }
            CamState::Recentering { at, pending } => {
                let next_pending = [
                    (pending[0] + d[0]).clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
                    (pending[1] + d[1]).clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
                ];
                if t.is_free(CAMERA_SLOT) && now.saturating_duration_since(at) >= CAM_RECENTER_GAP {
                    self.put(t, CAMERA_SLOT, anchor);
                    self.cam = CamState::Landing {
                        at: now,
                        pending: next_pending,
                    };
                } else {
                    self.cam = CamState::Recentering {
                        at,
                        pending: next_pending,
                    };
                }
            }
            CamState::Landing { at, pending } => {
                let next_pending = [
                    (pending[0] + d[0]).clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
                    (pending[1] + d[1]).clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
                ];
                if now.saturating_duration_since(at) >= CAM_SETTLE {
                    self.apply_camera_move(anchor, next_pending, region, now, t);
                } else {
                    self.cam = CamState::Landing {
                        at,
                        pending: next_pending,
                    };
                }
            }
            CamState::Down { pos, .. } => self.apply_camera_move(pos, d, region, now, t),
        }
    }

    /// Call every loop iteration, after the previous touch frame went out.
    pub fn tick(&mut self, now: Instant, t: &mut TouchState) {
        if let CamState::FinishingEdge { at, pending } = self.cam
            && !t.is_dirty()
            && now.saturating_duration_since(at) >= CAM_EDGE_HOLD
        {
            let _ = t.release(CAMERA_SLOT);
            self.cam = CamState::Recentering { at: now, pending };
        }
        if let CamState::Recentering { at, pending } = self.cam
            && t.is_free(CAMERA_SLOT)
            && now.saturating_duration_since(at) >= CAM_RECENTER_GAP
            && let Some(cam) = self.camera()
        {
            self.put(t, CAMERA_SLOT, cam.anchor);
            self.cam = CamState::Landing { at: now, pending };
        }
        if let CamState::Landing { at, pending } = self.cam
            && now.saturating_duration_since(at) >= CAM_SETTLE
            && let Some(cam) = self.camera()
        {
            self.apply_camera_move(cam.anchor, pending, cam.region, now, t);
        }
        if let CamState::Down { pos, last_move } = self.cam
            && now.saturating_duration_since(last_move) >= CAM_IDLE_RECENTER
            && let Some(cam) = self.camera()
            && ((pos[0] - cam.anchor[0]).abs() > CAM_IDLE_DEADZONE
                || (pos[1] - cam.anchor[1]).abs() > CAM_IDLE_DEADZONE)
        {
            let _ = t.release(CAMERA_SLOT);
            self.cam = CamState::Recentering {
                at: now,
                pending: [0.0, 0.0],
            };
        }
        match self.joy {
            JoyPhase::Waiting => self.update_joystick(now, t),
            JoyPhase::Starting(at) => {
                let held = now.saturating_duration_since(at);
                if held >= JOY_SETTLE
                    && let Some(target) = self.joystick_target()
                {
                    let k = ((held - JOY_SETTLE).as_secs_f32() / JOY_DRAG.as_secs_f32()).min(1.0);
                    let c = self.joystick_center();
                    let p = [c[0] + (target[0] - c[0]) * k, c[1] + (target[1] - c[1]) * k];
                    self.put(t, JOYSTICK_SLOT, p);
                    if k >= 1.0 {
                        self.joy = JoyPhase::Active;
                    }
                }
            }
            _ => {}
        }
        for i in 0..self.buttons.len() {
            if let (Control::Tap { .. }, Some(at)) =
                (&self.profile.controls[i], self.buttons[i].pressed_at)
                && now.duration_since(at) >= TAP_DURATION
            {
                self.lift_button(i, t);
            }
        }
        for i in 0..self.macros.len() {
            let Control::Macro { steps, .. } = &self.profile.controls[i] else {
                continue;
            };
            match self.macros[i] {
                MacroPhase::Waiting { step, due } if now >= due => {
                    if let Ok(slot) = t.free_slot(POOL_FROM) {
                        self.put(t, slot, steps[step].pos);
                        self.buttons[i].slot = Some(slot);
                        self.macros[i] = MacroPhase::Down { step, at: now };
                    }
                }
                MacroPhase::Down { step, at }
                    if now.saturating_duration_since(at) >= TAP_DURATION =>
                {
                    let slot = self.buttons[i].slot.expect("active macro has a touch slot");
                    self.lift_button(i, t);
                    self.macros[i] = MacroPhase::Releasing {
                        step,
                        at: now,
                        slot,
                    };
                }
                MacroPhase::Releasing { step, at, slot } if now > at && t.is_free(slot) => {
                    if step + 1 == steps.len() {
                        self.macros[i] = MacroPhase::Idle;
                    } else {
                        self.macros[i] = MacroPhase::Waiting {
                            step: step + 1,
                            due: at + Duration::from_millis(steps[step + 1].delay_ms as u64),
                        };
                    }
                }
                _ => {}
            }
        }
    }

    /// What to draw over the picture.
    pub fn markers(&self) -> Vec<Marker> {
        let joy_active = self.joy != JoyPhase::Idle;
        self.profile
            .controls
            .iter()
            .enumerate()
            .map(|(i, c)| match c {
                Control::Joystick {
                    up,
                    left,
                    down,
                    right,
                    center,
                    radius,
                    ..
                } => Marker {
                    pos: *center,
                    radius: *radius,
                    label: format!("{up}{left}{down}{right}"),
                    active: joy_active,
                },
                Control::Camera { anchor, .. } => Marker {
                    pos: *anchor,
                    radius: 0.0,
                    label: "+".into(),
                    active: self.cam != CamState::Up,
                },
                Control::Hold { key, pos }
                | Control::Tap { key, pos }
                | Control::Toggle { key, pos } => Marker {
                    pos: *pos,
                    radius: 0.0,
                    label: short_label(key),
                    active: self.buttons[i].slot.is_some(),
                },
                Control::Macro { key, steps } => Marker {
                    pos: steps[0].pos,
                    radius: 0.0,
                    label: short_label(key),
                    active: !matches!(self.macros[i], MacroPhase::Idle),
                },
            })
            .collect()
    }
}

/// Compact label for the overlay.
pub fn short_label(key: &str) -> String {
    match key {
        "MouseLeft" => "LMB".into(),
        "MouseRight" => "RMB".into(),
        "MouseMiddle" => "MMB".into(),
        "Space" => "SPC".into(),
        "ShiftLeft" | "ShiftRight" => "SHF".into(),
        "ControlLeft" | "ControlRight" => "CTL".into(),
        "AltLeft" | "AltRight" => "ALT".into(),
        "CapsLock" => "CAP".into(),
        "Tab" => "TAB".into(),
        "Backquote" => "`".into(),
        k => k.to_uppercase().chars().take(3).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use mv_touch::Contact;

    #[test]
    fn fast_tick_is_needed_only_during_gesture_transitions() {
        let mut engine = Engine::new(
            Profile::from_json(include_str!("../../../profiles/freefire.json")).unwrap(),
        );
        let mut touches = TouchState::new();
        let start = Instant::now();
        assert!(!engine.needs_fast_tick());
        engine.key("W", true, start, &mut touches);
        assert!(engine.needs_fast_tick());
        touches.frame();
        engine.tick(start + JOY_SETTLE + JOY_DRAG, &mut touches);
        assert!(!engine.needs_fast_tick());
    }

    #[test]
    fn macro_taps_in_order_and_releases_between_steps() {
        let profile = Profile {
            name: "Macro test".into(),
            game: None,
            toggle_key: "Backquote".into(),
            controls: vec![Control::Macro {
                key: "F".into(),
                steps: vec![
                    MacroStep {
                        pos: [0.2, 0.3],
                        delay_ms: 0,
                    },
                    MacroStep {
                        pos: [0.8, 0.7],
                        delay_ms: 20,
                    },
                ],
            }],
        };
        profile.validate().unwrap();
        let decoded = Profile::from_json(&serde_json::to_string(&profile).unwrap()).unwrap();
        assert_eq!(decoded, profile);
        let mut engine = Engine::new(profile);
        let mut touches = TouchState::new();
        let start = Instant::now();
        engine.key("F", true, start, &mut touches);
        engine.tick(start, &mut touches);
        assert_eq!(touches.frame().iter().filter(|c| c.touching).count(), 1);
        engine.key("F", false, start, &mut touches);
        engine.tick(start + TAP_DURATION, &mut touches);
        assert!(touches.frame().iter().all(|c| !c.touching));
        engine.tick(
            start + TAP_DURATION + Duration::from_millis(19),
            &mut touches,
        );
        assert!(!touches.is_dirty());
        engine.tick(
            start + TAP_DURATION + Duration::from_millis(20),
            &mut touches,
        );
        let second = touches.frame();
        assert_eq!(second.len(), 1);
        assert!(second[0].touching);
        assert_eq!(
            second[0].pos,
            engine.orientation.view_to_device(ViewPoint::new(0.8, 0.7))
        );
        engine.tick(
            start + TAP_DURATION * 2 + Duration::from_millis(20),
            &mut touches,
        );
        assert!(touches.frame().iter().all(|c| !c.touching));
    }

    fn profile() -> Profile {
        Profile::from_json(
            r#"{
              "name": "test",
              "controls": [
                {"type":"joystick","up":"W","left":"A","down":"S","right":"D","center":[0.2,0.7],"radius":0.1,"walk_key":"AltLeft"},
                {"type":"camera","anchor":[0.6,0.4],"region":[0.4,0.1,0.9,0.8],"sensitivity":[0.01,0.01]},
                {"type":"hold","key":"MouseLeft","pos":[0.8,0.7]},
                {"type":"tap","key":"Space","pos":[0.9,0.8]},
                {"type":"toggle","key":"MouseRight","pos":[0.9,0.5]}
              ]
            }"#,
        )
        .unwrap()
    }

    fn engine() -> (Engine, TouchState) {
        let mut e = Engine::new(profile());
        let mut t = TouchState::new();
        e.set_orientation(Orientation::Portrait, &mut t); // identity mapping keeps asserts simple
        (e, t)
    }

    fn view(c: &Contact) -> (f32, f32) {
        let (x, y) = Orientation::Portrait
            .native_to_view(c.pos.x as f32 / 65535.0, c.pos.y as f32 / 65535.0);
        ((x * 100.0).round() / 100.0, (y * 100.0).round() / 100.0)
    }

    #[test]
    fn joystick_holds_at_centre_then_drags_and_normalises_diagonals() {
        let (mut e, mut t) = engine();
        let now = Instant::now();
        assert!(e.key("W", true, now, &mut t));
        let f = t.frame();
        assert_eq!(
            (f[0].identity, f[0].touching, view(&f[0])),
            (0, true, (0.2, 0.7))
        );
        e.tick(now + JOY_SETTLE / 2, &mut t);
        assert!(!t.is_dirty(), "still holding at the centre");
        e.tick(now + JOY_SETTLE + JOY_DRAG / 2, &mut t);
        assert_eq!(view(&t.frame()[0]), (0.2, 0.65), "half way out");
        e.tick(now + JOY_SETTLE + JOY_DRAG, &mut t);
        assert_eq!(view(&t.frame()[0]), (0.2, 0.6));
        e.key("D", true, now, &mut t);
        let (u, v) = view(&t.frame()[0]);
        assert!(
            (u - 0.27).abs() < 0.011 && (v - 0.63).abs() < 0.011,
            "diag {u},{v}"
        );
        e.key("AltLeft", true, now, &mut t);
        let (u, _) = view(&t.frame()[0]);
        assert!((u - 0.235).abs() < 0.011, "walk {u}");
        e.key("W", false, now, &mut t);
        e.key("D", false, now, &mut t);
        let f = t.frame();
        assert_eq!((f[0].identity, f[0].touching), (0, false));
        assert!(t.frame().is_empty());
    }

    #[test]
    fn joystick_throw_is_round_on_a_wide_picture() {
        let (mut e, mut t) = engine();
        e.set_aspect(2.0);
        let now = Instant::now();
        e.key("W", true, now, &mut t);
        t.frame();
        e.tick(now + JOY_SETTLE + JOY_DRAG, &mut t);
        assert_eq!(
            view(&t.frame()[0]),
            (0.2, 0.5),
            "0.1 widths up = 0.2 heights on a 2:1 picture"
        );
    }

    #[test]
    fn joystick_waits_for_its_slot_to_be_released() {
        let (mut e, mut t) = engine();
        let now = Instant::now();
        e.key("W", true, now, &mut t);
        t.frame();
        e.key("W", false, now, &mut t);
        e.key("W", true, now, &mut t); // release not sent yet
        let f = t.frame();
        assert_eq!(f.len(), 1);
        assert!(!f[0].touching);
        e.tick(now, &mut t);
        let f = t.frame();
        assert_eq!((f[0].touching, view(&f[0])), (true, (0.2, 0.7)));
    }

    #[test]
    fn camera_lands_holds_then_follows_and_recentres_at_region_edge() {
        let (mut e, mut t) = engine();
        let t0 = Instant::now();
        e.mouse_delta(5.0, 0.0, t0, &mut t);
        assert_eq!(view(&t.frame()[0]), (0.6, 0.4), "lands on the anchor");
        e.mouse_delta(5.0, 5.0, t0, &mut t);
        assert!(!t.is_dirty(), "holds still while settling");
        e.tick(t0 + CAM_SETTLE, &mut t);
        let f = t.frame();
        assert_eq!(
            (f[0].identity, view(&f[0])),
            (1, (0.7, 0.45)),
            "settled motion applied"
        );
        let t_edge = t0 + CAM_SETTLE;
        e.mouse_delta(30.0, 0.0, t_edge, &mut t); // past u1 = 0.9
        let f = t.frame();
        assert_eq!(
            (f[0].touching, view(&f[0])),
            (true, (0.9, 0.45)),
            "moves to clamped edge first"
        );
        e.tick(t_edge + CAM_EDGE_HOLD, &mut t);
        assert!(!t.frame()[0].touching, "lifts after edge hold");
        let t_lift = t_edge + CAM_EDGE_HOLD;
        e.mouse_delta(1.0, 0.0, t_lift, &mut t);
        assert!(!t.is_dirty(), "does not re-land before CAM_RECENTER_GAP");
        e.mouse_delta(1.0, 0.0, t_lift + CAM_RECENTER_GAP, &mut t);
        assert_eq!(view(&t.frame()[0]), (0.6, 0.4));
    }

    #[test]
    fn camera_tuning_scales_and_inverts() {
        let (mut e, mut t) = engine();
        e.set_camera_tuning(0.5, [true, false]);
        let t0 = Instant::now();
        e.mouse_delta(0.0, 0.0, t0, &mut t);
        t.frame();
        e.tick(t0 + CAM_SETTLE, &mut t);
        e.mouse_delta(10.0, 10.0, t0 + CAM_SETTLE, &mut t);
        assert_eq!(view(&t.frame()[0]), (0.55, 0.45));
    }

    #[test]
    fn camera_recenter_preserves_overflow_motion() {
        let (mut e, mut t) = engine();
        let t0 = Instant::now();
        e.mouse_delta(0.0, 0.0, t0, &mut t);
        t.frame();
        let t_down = t0 + CAM_SETTLE;
        e.tick(t_down, &mut t);
        e.mouse_delta(10.0, 0.0, t_down, &mut t); // 0.6 -> 0.7
        t.frame();
        // Move by 0.25 from 0.7 -> 0.95 -> hits u1 = 0.90, overflow = 0.05.
        e.mouse_delta(25.0, 0.0, t_down, &mut t);
        let f = t.frame();
        assert_eq!((f[0].touching, view(&f[0])), (true, (0.9, 0.4)));
        let t_lift = t_down + CAM_EDGE_HOLD;
        e.tick(t_lift, &mut t);
        assert!(!t.frame()[0].touching);
        e.tick(t_lift + CAM_RECENTER_GAP / 2, &mut t);
        assert!(!t.is_down(CAMERA_SLOT), "waits out gap before re-landing");
        let t1 = t_lift + CAM_RECENTER_GAP;
        e.tick(t1, &mut t);
        assert_eq!(
            view(&t.frame()[0]),
            (0.6, 0.4),
            "re-lands at anchor after gap"
        );
        e.tick(t1 + CAM_SETTLE, &mut t);
        assert_eq!(
            view(&t.frame()[0]),
            (0.65, 0.4),
            "applies overflow motion after settle"
        );
    }

    #[test]
    fn camera_idle_auto_recenters_and_pre_parks_at_anchor() {
        let (mut e, mut t) = engine();
        let t0 = Instant::now();
        e.mouse_delta(0.0, 0.0, t0, &mut t);
        t.frame();
        let t_down = t0 + CAM_SETTLE;
        e.tick(t_down, &mut t);
        e.mouse_delta(20.0, 0.0, t_down, &mut t); // 0.6 -> 0.8 (away from anchor)
        assert_eq!(view(&t.frame()[0]), (0.8, 0.4));

        // Before idle threshold: stays down at 0.8.
        e.tick(t_down + CAM_IDLE_RECENTER / 2, &mut t);
        assert!(!t.is_dirty());

        // At idle threshold: lifts to recenter.
        let t_lift = t_down + CAM_IDLE_RECENTER;
        e.tick(t_lift, &mut t);
        assert!(!t.frame()[0].touching);

        // After recenter gap: re-lands at anchor.
        let t_land = t_lift + CAM_RECENTER_GAP;
        e.tick(t_land, &mut t);
        assert_eq!(view(&t.frame()[0]), (0.6, 0.4));

        // After settle: settled at anchor, ready for instant 0ms motion on next flick.
        let t_ready = t_land + CAM_SETTLE;
        e.tick(t_ready, &mut t);
        assert!(!t.is_dirty());

        // Stays parked at anchor without endless re-centering.
        e.tick(t_ready + CAM_IDLE_RECENTER * 2, &mut t);
        assert!(!t.is_dirty());

        // Next flick applies immediately without waiting for landing/settle.
        e.mouse_delta(5.0, 0.0, t_ready + CAM_IDLE_RECENTER * 2, &mut t);
        assert_eq!(view(&t.frame()[0]), (0.65, 0.4));
    }

    #[test]
    fn buttons_hold_tap_toggle() {
        let (mut e, mut t) = engine();
        let t0 = Instant::now();
        e.key("MouseLeft", true, t0, &mut t);
        e.key("Space", true, t0, &mut t);
        let f = t.frame();
        assert_eq!(f.iter().map(|c| c.identity).collect::<Vec<_>>(), vec![2, 3]);
        e.tick(t0 + Duration::from_millis(30), &mut t);
        assert_eq!(t.frame().len(), 2, "tap still down at 30 ms");
        e.tick(t0 + TAP_DURATION, &mut t);
        let f = t.frame();
        assert!(
            f.iter().any(|c| c.identity == 3 && !c.touching),
            "tap lifted"
        );
        e.key("Space", false, t0, &mut t);
        e.key("MouseLeft", false, t0, &mut t);
        t.frame();
        assert!(t.frame().is_empty());

        e.key("MouseRight", true, t0, &mut t);
        e.key("MouseRight", false, t0, &mut t);
        assert_eq!(t.frame().len(), 1, "toggle stays down after key up");
        e.key("MouseRight", true, t0, &mut t);
        assert!(!t.frame()[0].touching);
    }

    #[test]
    fn pool_never_takes_joystick_or_camera_slots() {
        let mut p = profile();
        for k in ["1", "2", "3", "4"] {
            p.controls.push(Control::Hold {
                key: k.into(),
                pos: [0.5, 0.5],
            });
        }
        let mut e = Engine::new(p);
        let mut t = TouchState::new();
        let now = Instant::now();
        for k in ["1", "2", "3", "4"] {
            e.key(k, true, now, &mut t);
        }
        let ids: Vec<u8> = t.frame().iter().map(|c| c.identity).collect();
        assert_eq!(ids, vec![2, 3, 4]);
        e.key("W", true, now, &mut t);
        assert!(t.is_down(JOYSTICK_SLOT));
    }

    #[test]
    fn validation_rejects_bad_profiles() {
        let mut p = profile();
        p.controls.push(Control::Tap {
            key: "MouseLeft".into(),
            pos: [0.1, 0.1],
        });
        assert!(p.validate().unwrap_err().contains("bound twice"));
        let mut p = profile();
        p.controls.push(Control::Tap {
            key: "F".into(),
            pos: [1.5, 0.1],
        });
        assert!(p.validate().is_err());
    }

    #[test]
    fn bundled_profiles_are_valid() {
        for (name, raw) in [
            ("freefire", include_str!("../../../profiles/freefire.json")),
            (
                "pubg_mobile",
                include_str!("../../../profiles/pubg_mobile.json"),
            ),
            (
                "cod_mobile",
                include_str!("../../../profiles/cod_mobile.json"),
            ),
        ] {
            Profile::from_json(raw).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
    }

    #[test]
    fn ads_key_shares_button_and_scales_camera_sensitivity() {
        let p = Profile::from_json(
            r#"{
              "name": "ads-test",
              "controls": [
                {"type":"camera","anchor":[0.5,0.5],"region":[0.1,0.1,0.9,0.9],"sensitivity":[0.01,0.01],"ads_key":"MouseRight","ads_scale":0.5},
                {"type":"toggle","key":"MouseRight","pos":[0.9,0.5]}
              ]
            }"#,
        )
        .unwrap();
        let mut e = Engine::new(p);
        let mut t = TouchState::new();
        e.set_orientation(Orientation::Portrait, &mut t);
        e.set_camera_ads_scale(0.5); // effective ADS multiplier = 0.5 * 0.5 = 0.25

        let t0 = Instant::now();
        e.mouse_delta(0.0, 0.0, t0, &mut t);
        t.frame();
        let t_down = t0 + CAM_SETTLE;
        e.tick(t_down, &mut t);

        // Normal look: +10 -> +0.10 -> 0.60
        e.mouse_delta(10.0, 0.0, t_down, &mut t);
        assert_eq!(view(&t.frame()[0]), (0.6, 0.5));

        // Toggle ADS on: +20 -> +20 * 0.01 * 0.25 = +0.05 -> 0.65
        e.key("MouseRight", true, t_down, &mut t);
        e.key("MouseRight", false, t_down, &mut t);
        t.frame();
        e.mouse_delta(20.0, 0.0, t_down, &mut t);
        assert_eq!(view(&t.frame()[0]), (0.65, 0.5));

        // Toggle ADS off: +10 -> +0.10 -> 0.75
        e.key("MouseRight", true, t_down, &mut t);
        e.key("MouseRight", false, t_down, &mut t);
        t.frame();
        e.mouse_delta(10.0, 0.0, t_down, &mut t);
        assert_eq!(view(&t.frame()[0]), (0.75, 0.5));
    }
}
