//! Mirrovex keymap: game profile (JSON) and engine translating keyboard/mouse input into
//! multi-touch states on [`TouchState`] (pure logic, caller supplies `now`).
//! Finger slots 0/1 are reserved for joystick/camera and 2..4 for buttons; positions use 0..1 view space.

use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use mv_touch::{Orientation, TouchState, ViewPoint};
use serde::{Deserialize, Serialize};

const JOYSTICK_SLOT: usize = 0;
const CAMERA_SLOT: usize = 1;
const POOL_FROM: usize = 2;
/// How long a `tap` control keeps its finger down, whatever the key does.
const TAP_DURATION: Duration = Duration::from_millis(60);
/// Joystick: hold the finger at the centre this long before dragging (Free Fire ignores a
/// drag that starts at the same instant as the touch).
const JOY_SETTLE: Duration = Duration::from_millis(22);
/// ...then drag out over this long, in steps, like a thumb would.
const JOY_DRAG: Duration = Duration::from_millis(20);
/// Camera: after landing at the anchor, hold still this long before following the mouse
/// (same reason as [`JOY_SETTLE`]); motion meanwhile is kept and applied afterwards.
const CAM_SETTLE: Duration = Duration::from_millis(8);
/// Wait at the region edge briefly before releasing so iOS receives the edge move cleanly.
const CAM_EDGE_HOLD: Duration = Duration::from_millis(5);
/// Wait between lifting at the region edge and re-landing at anchor so iOS sees two
/// distinct touches instead of a backward teleport across the screen.
const CAM_RECENTER_GAP: Duration = Duration::from_millis(12);
/// Silently lift and pre-park the camera finger back at the anchor after brief mouse idle.
const CAM_IDLE_RECENTER: Duration = Duration::from_millis(120);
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
    /// Optional design aspect ratio (width / height, e.g. `2.17` for 19.5:9 landscape).
    /// When set, controls automatically adapt to other phone aspect ratios by anchoring
    /// left/right/center HUD clusters in short-edge (height) units.
    #[serde(default)]
    pub reference_aspect: Option<f32>,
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
                    if sensitivity.iter().any(|s| !s.is_finite() || *s <= 0.0) {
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
        if let Some(ref_aspect) = self.reference_aspect
            && (!ref_aspect.is_finite() || !(0.3..=4.0).contains(&ref_aspect))
        {
            return Err("reference_aspect must be in [0.3, 4.0]".into());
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
        slot: usize,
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
    /// Continuous analog stick vector from a physical gamepad (`[-1, 1]` on each axis,
    /// +x right, +y down). Used when keyboard joystick keys are idle.
    analog_joy: [f32; 2],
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
            analog_joy: [0.0, 0.0],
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

    /// Maps a profile coordinate in `[0, 1]^2` onto the live device aspect ratio.
    /// When `profile.reference_aspect` is set, buttons near the left edge stay anchored to the
    /// left edge in short-edge (height) units, buttons near the right edge stay anchored to the
    /// right edge, and middle buttons stay anchored to the horizontal center.
    pub fn resolve_point(&self, p: [f32; 2]) -> [f32; 2] {
        let Some(ref_aspect) = self.profile.reference_aspect else {
            return p;
        };
        if (self.aspect - ref_aspect).abs() < 0.02 || self.aspect <= 0.0 {
            return p;
        }
        let scale = ref_aspect / self.aspect;
        let x = if p[0] < 0.35 {
            p[0] * scale
        } else if p[0] > 0.65 {
            1.0 - (1.0 - p[0]) * scale
        } else {
            0.5 + (p[0] - 0.5) * scale
        };
        [x.clamp(0.02, 0.98), p[1].clamp(0.02, 0.98)]
    }

    fn resolve_radius(&self, radius: f32) -> f32 {
        let Some(ref_aspect) = self.profile.reference_aspect else {
            return radius;
        };
        if (self.aspect - ref_aspect).abs() < 0.02 || self.aspect <= 0.0 {
            return radius;
        }
        (radius * (ref_aspect / self.aspect)).clamp(0.02, 0.48)
    }

    fn put(&self, t: &mut TouchState, slot: usize, p: [f32; 2]) {
        let _ = t.set(
            slot,
            self.orientation.view_to_device(ViewPoint::new(p[0], p[1])),
        );
    }

    /// Lift every finger and forget held keys (leaving game mode, focus lost, rotation).
    pub fn release_all(&mut self, t: &mut TouchState) {
        t.release_all();
        self.keys_down.clear();
        self.analog_joy = [0.0, 0.0];
        self.joy = JoyPhase::Idle;
        self.cam = CamState::Up;
        self.buttons.fill(ButtonRt {
            slot: None,
            pressed_at: None,
        });
        self.macros.fill(MacroPhase::Idle);
    }

    /// Drives the profile's virtual joystick continuously from a physical gamepad thumbstick
    /// (`x` right in `-1..=1`, `y` down in `-1..=1`). Magnitude in `(0, 1]` scales throw radius
    /// proportionally so slight tilt walks and full tilt sprints.
    pub fn set_analog_joystick(&mut self, x: f32, y: f32, now: Instant, t: &mut TouchState) {
        let mag = (x * x + y * y).sqrt();
        let next = if !mag.is_finite() || mag < 1e-3 {
            [0.0, 0.0]
        } else if mag > 1.0 {
            [x / mag, y / mag]
        } else {
            [x, y]
        };
        if (next[0] - self.analog_joy[0]).abs() < 1e-3
            && (next[1] - self.analog_joy[1]).abs() < 1e-3
        {
            return;
        }
        self.analog_joy = next;
        self.update_joystick(now, t);
    }

    /// A key or mouse button changed. Returns true if the profile uses it.
    pub fn key(&mut self, name: &str, pressed: bool, now: Instant, t: &mut TouchState) -> bool {
        log::debug!("key {name} {}", if pressed { "down" } else { "up" });
        let changed = if pressed {
            !self.keys_down.contains(name) && self.keys_down.insert(name.to_string())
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
                    if pressed
                        && matches!(self.macros[i], MacroPhase::Idle)
                        && let Some(first) = steps.first()
                    {
                        self.macros[i] = MacroPhase::Waiting {
                            step: 0,
                            due: now + Duration::from_millis(first.delay_ms as u64),
                        };
                    }
                }
                Control::Camera { .. } => {}
            }
        }
        used
    }

    fn press_button(&mut self, i: usize, pos: [f32; 2], now: Instant, t: &mut TouchState) {
        let pos = self.resolve_point(pos);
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
        let kb = [k(right) - k(left), k(down) - k(up)];
        if kb[0] != 0.0 || kb[1] != 0.0 {
            Some((c, kb))
        } else {
            Some((c, self.analog_joy))
        }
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
        if len < 1e-3 {
            return None;
        }
        let walking = walk_key
            .as_ref()
            .is_some_and(|w| self.keys_down.contains(w));
        let analog_mag = len.min(1.0);
        let r = self.resolve_radius(*radius) * if walking { *walk_scale } else { analog_mag };
        let center = self.resolve_point(*center);
        Some([
            (center[0] + dir[0] / len * r).clamp(0.01, 0.99),
            (center[1] + dir[1] / len * r * self.aspect).clamp(0.01, 0.99),
        ])
    }

    fn joystick_center(&self) -> [f32; 2] {
        match self.joystick() {
            Some((Control::Joystick { center, .. }, _)) => self.resolve_point(*center),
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
                let next_pending = Self::clamp_pending(pending, d);
                if !self.try_finish_edge(at, next_pending, now, t) {
                    self.cam = CamState::FinishingEdge {
                        at,
                        pending: next_pending,
                    };
                }
            }
            CamState::Recentering { at, pending } => {
                let next_pending = Self::clamp_pending(pending, d);
                if !self.try_recenter(at, next_pending, anchor, now, t) {
                    self.cam = CamState::Recentering {
                        at,
                        pending: next_pending,
                    };
                }
            }
            CamState::Landing { at, pending } => {
                let next_pending = Self::clamp_pending(pending, d);
                if !self.try_settle(at, next_pending, anchor, region, now, t) {
                    self.cam = CamState::Landing {
                        at,
                        pending: next_pending,
                    };
                }
            }
            CamState::Down { pos, .. } => self.apply_camera_move(pos, d, region, now, t),
        }
    }

    fn clamp_pending(pending: [f32; 2], d: [f32; 2]) -> [f32; 2] {
        [
            (pending[0] + d[0]).clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
            (pending[1] + d[1]).clamp(-CAM_MAX_PENDING, CAM_MAX_PENDING),
        ]
    }

    fn try_finish_edge(
        &mut self,
        at: Instant,
        pending: [f32; 2],
        now: Instant,
        t: &mut TouchState,
    ) -> bool {
        if !t.is_dirty() && now.saturating_duration_since(at) >= CAM_EDGE_HOLD {
            let _ = t.release(CAMERA_SLOT);
            self.cam = CamState::Recentering { at: now, pending };
            return true;
        }
        false
    }

    fn try_recenter(
        &mut self,
        at: Instant,
        pending: [f32; 2],
        anchor: [f32; 2],
        now: Instant,
        t: &mut TouchState,
    ) -> bool {
        if t.is_free(CAMERA_SLOT) && now.saturating_duration_since(at) >= CAM_RECENTER_GAP {
            self.put(t, CAMERA_SLOT, anchor);
            self.cam = CamState::Landing { at: now, pending };
            return true;
        }
        false
    }

    fn try_settle(
        &mut self,
        at: Instant,
        pending: [f32; 2],
        anchor: [f32; 2],
        region: [f32; 4],
        now: Instant,
        t: &mut TouchState,
    ) -> bool {
        if now.saturating_duration_since(at) >= CAM_SETTLE {
            self.apply_camera_move(anchor, pending, region, now, t);
            return true;
        }
        false
    }

    /// Call every loop iteration, after the previous touch frame went out.
    pub fn tick(&mut self, now: Instant, t: &mut TouchState) {
        if let CamState::FinishingEdge { at, pending } = self.cam {
            let _ = self.try_finish_edge(at, pending, now, t);
        }
        if let CamState::Recentering { at, pending } = self.cam
            && let Some(cam) = self.camera()
        {
            let _ = self.try_recenter(at, pending, cam.anchor, now, t);
        }
        if let CamState::Landing { at, pending } = self.cam
            && let Some(cam) = self.camera()
        {
            let _ = self.try_settle(at, pending, cam.anchor, cam.region, now, t);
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
                && now.saturating_duration_since(at) >= TAP_DURATION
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
                        self.put(t, slot, self.resolve_point(steps[step].pos));
                        self.buttons[i].slot = Some(slot);
                        self.macros[i] = MacroPhase::Down {
                            step,
                            at: now,
                            slot,
                        };
                    }
                }
                MacroPhase::Down { step, at, slot }
                    if now.saturating_duration_since(at) >= TAP_DURATION =>
                {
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
                    pos: self.resolve_point(*center),
                    radius: self.resolve_radius(*radius),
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
                    pos: self.resolve_point(*pos),
                    radius: 0.0,
                    label: short_label(key),
                    active: self.buttons[i].slot.is_some(),
                },
                Control::Macro { key, steps } => Marker {
                    pos: steps
                        .first()
                        .map_or([0.5, 0.5], |s| self.resolve_point(s.pos)),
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
        "GamepadSouth" => "A".into(),
        "GamepadEast" => "B".into(),
        "GamepadWest" => "X".into(),
        "GamepadNorth" => "Y".into(),
        "GamepadL1" => "LB".into(),
        "GamepadR1" => "RB".into(),
        "GamepadL2" => "LT".into(),
        "GamepadR2" => "RT".into(),
        "GamepadL3" => "LS".into(),
        "GamepadR3" => "RS".into(),
        "GamepadDPadUp" => "DU".into(),
        "GamepadDPadDown" => "DD".into(),
        "GamepadDPadLeft" => "DL".into(),
        "GamepadDPadRight" => "DR".into(),
        "GamepadStart" => "ST".into(),
        "GamepadSelect" => "BK".into(),
        k => k.to_uppercase().chars().take(3).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_roundtrip_and_tap_engine() {
        let json = r#"{
            "name": "Test Profile",
            "toggle_key": "Backquote",
            "controls": [
                {"type": "tap", "key": "Space", "pos": [0.5, 0.5]},
                {"type": "hold", "key": "MouseLeft", "pos": [0.8, 0.8]}
            ]
        }"#;
        let profile = Profile::from_json(json).expect("valid profile");
        assert_eq!(profile.name, "Test Profile");
        assert_eq!(profile.controls.len(), 2);

        let mut engine = Engine::new(profile);
        let mut touches = TouchState::new();
        let t0 = Instant::now();
        assert!(engine.key("Space", true, t0, &mut touches));
        engine.tick(t0, &mut touches);
        assert_eq!(touches.active_count(), 1);

        engine.tick(t0 + TAP_DURATION + Duration::from_millis(5), &mut touches);
        assert_eq!(touches.active_count(), 0);
    }

    #[test]
    fn short_label_formats_known_keys() {
        assert_eq!(short_label("MouseLeft"), "LMB");
        assert_eq!(short_label("Space"), "SPC");
        assert_eq!(short_label("Backquote"), "`");
        assert_eq!(short_label("GamepadSouth"), "A");
        assert_eq!(short_label("GamepadR2"), "RT");
    }

    #[test]
    fn anchor_scaling_preserves_edge_and_center_hud_clusters() {
        let json = r#"{
            "name": "Anchor Test",
            "reference_aspect": 2.0,
            "controls": [
                {"type": "tap", "key": "Q", "pos": [0.10, 0.80]},
                {"type": "tap", "key": "E", "pos": [0.90, 0.80]},
                {"type": "tap", "key": "Space", "pos": [0.55, 0.90]}
            ]
        }"#;
        let profile = Profile::from_json(json).expect("valid profile");
        let mut engine = Engine::new(profile);
        // Wider 2.5:1 screen -> edge distances shrink proportionally in width fraction
        // so physical distance from left/right/center in height units stays constant.
        engine.set_aspect(2.5);
        let left = engine.resolve_point([0.10, 0.80]);
        let right = engine.resolve_point([0.90, 0.80]);
        let mid = engine.resolve_point([0.55, 0.90]);
        assert!((left[0] - 0.08).abs() < 1e-4);
        assert!((right[0] - 0.92).abs() < 1e-4);
        assert!((mid[0] - 0.54).abs() < 1e-4);
    }

    #[test]
    fn analog_gamepad_joystick_moves_and_releases_cleanly() {
        let json = r#"{
            "name": "Gamepad Test",
            "controls": [
                {
                    "type": "joystick",
                    "up": "W",
                    "left": "A",
                    "down": "S",
                    "right": "D",
                    "center": [0.16, 0.75],
                    "radius": 0.08
                }
            ]
        }"#;
        let profile = Profile::from_json(json).expect("valid profile");
        let mut engine = Engine::new(profile);
        let mut touches = TouchState::new();
        let t0 = Instant::now();
        engine.set_analog_joystick(0.5, 0.0, t0, &mut touches);
        assert_eq!(touches.active_count(), 1);
        engine.tick(
            t0 + JOY_SETTLE + JOY_DRAG + Duration::from_millis(5),
            &mut touches,
        );
        assert_eq!(touches.active_count(), 1);
        engine.set_analog_joystick(0.0, 0.0, t0 + Duration::from_millis(80), &mut touches);
        assert_eq!(touches.active_count(), 0);
    }
}
