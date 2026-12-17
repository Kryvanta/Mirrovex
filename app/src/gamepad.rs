//! Physical gamepad input (Xbox, PlayStation, Switch Pro) via `gilrs`.
//!
//! Feeds Mirrovex's keymap engine for both iPhone and Android:
//! - Left stick drives the profile's virtual joystick continuously (partial tilt walks, full runs).
//! - Right stick pans the profile's virtual camera smoothly using frame delta time.
//! - Buttons emit `Gamepad*` key names (`GamepadSouth`, `GamepadR2`, ...) that can be bound in
//!   the Keymap Editor just like keyboard or mouse buttons.

use gilrs::{Axis, Button as GButton, EventType, Gilrs};

const STICK_DEADZONE: f32 = 0.16;
const TRIGGER_THRESHOLD: f32 = 0.35;
/// Right-stick camera speed in virtual mouse counts per second at full deflection.
const RIGHT_STICK_COUNTS_PER_SEC: f64 = 520.0;

#[derive(Debug, Default)]
pub struct GamepadFrame {
    pub buttons: Vec<(&'static str, bool)>,
    pub left_stick: [f32; 2],
    pub right_stick_delta: [f64; 2],
    pub toggle_game_mode: bool,
    pub active_name: Option<String>,
    pub has_active_input: bool,
}

pub struct GamepadHost {
    gilrs: Option<Gilrs>,
    left_raw: [f32; 2],
    right_raw: [f32; 2],
    l2_down: bool,
    r2_down: bool,
}

impl GamepadHost {
    pub fn new() -> Self {
        let gilrs = match Gilrs::new() {
            Ok(g) => Some(g),
            Err(e) => {
                log::warn!("gamepad input unavailable: {e}");
                None
            }
        };
        Self {
            gilrs,
            left_raw: [0.0, 0.0],
            right_raw: [0.0, 0.0],
            l2_down: false,
            r2_down: false,
        }
    }

    pub fn poll(&mut self, dt_secs: f32) -> GamepadFrame {
        let mut frame = GamepadFrame::default();
        let Some(gilrs) = self.gilrs.as_mut() else {
            return frame;
        };

        while let Some(ev) = gilrs.next_event() {
            match ev.event {
                EventType::ButtonPressed(btn, _) => {
                    if btn == GButton::Mode {
                        frame.toggle_game_mode = true;
                    } else if let Some(name) = button_name(btn) {
                        frame.buttons.push((name, true));
                    }
                }
                EventType::ButtonReleased(btn, _) => {
                    if let Some(name) = button_name(btn) {
                        frame.buttons.push((name, false));
                    }
                }
                EventType::ButtonChanged(GButton::LeftTrigger2, val, _) => {
                    let down = val >= TRIGGER_THRESHOLD;
                    if down != self.l2_down {
                        self.l2_down = down;
                        frame.buttons.push(("GamepadL2", down));
                    }
                }
                EventType::ButtonChanged(GButton::RightTrigger2, val, _) => {
                    let down = val >= TRIGGER_THRESHOLD;
                    if down != self.r2_down {
                        self.r2_down = down;
                        frame.buttons.push(("GamepadR2", down));
                    }
                }
                EventType::AxisChanged(axis, val, _) => match axis {
                    Axis::LeftStickX => self.left_raw[0] = val,
                    Axis::LeftStickY => self.left_raw[1] = -val,
                    Axis::RightStickX => self.right_raw[0] = val,
                    Axis::RightStickY => self.right_raw[1] = -val,
                    _ => {}
                },
                EventType::Disconnected => {
                    self.left_raw = [0.0, 0.0];
                    self.right_raw = [0.0, 0.0];
                    self.l2_down = false;
                    self.r2_down = false;
                }
                _ => {}
            }
        }

        frame.active_name = gilrs
            .gamepads()
            .find(|(_, gp)| gp.is_connected())
            .map(|(_, gp)| gp.name().to_owned());

        let left = apply_radial_deadzone(self.left_raw, STICK_DEADZONE);
        let right = apply_radial_deadzone(self.right_raw, STICK_DEADZONE);
        frame.left_stick = left;

        let dt = dt_secs.clamp(0.0, 0.1) as f64;
        if right[0] != 0.0 || right[1] != 0.0 {
            // Apply a gentle quadratic response curve for finer aim near center.
            let rx = (right[0] as f64) * (right[0].abs() as f64 * 0.65 + 0.35);
            let ry = (right[1] as f64) * (right[1].abs() as f64 * 0.65 + 0.35);
            frame.right_stick_delta = [
                rx * RIGHT_STICK_COUNTS_PER_SEC * dt,
                ry * RIGHT_STICK_COUNTS_PER_SEC * dt,
            ];
        }

        frame.has_active_input = !frame.buttons.is_empty()
            || left[0] != 0.0
            || left[1] != 0.0
            || right[0] != 0.0
            || right[1] != 0.0;

        frame
    }
}

fn button_name(btn: GButton) -> Option<&'static str> {
    match btn {
        GButton::South => Some("GamepadSouth"),
        GButton::East => Some("GamepadEast"),
        GButton::West => Some("GamepadWest"),
        GButton::North => Some("GamepadNorth"),
        GButton::LeftTrigger => Some("GamepadL1"),
        GButton::RightTrigger => Some("GamepadR1"),
        GButton::LeftTrigger2 => Some("GamepadL2"),
        GButton::RightTrigger2 => Some("GamepadR2"),
        GButton::LeftThumb => Some("GamepadL3"),
        GButton::RightThumb => Some("GamepadR3"),
        GButton::DPadUp => Some("GamepadDPadUp"),
        GButton::DPadDown => Some("GamepadDPadDown"),
        GButton::DPadLeft => Some("GamepadDPadLeft"),
        GButton::DPadRight => Some("GamepadDPadRight"),
        GButton::Start => Some("GamepadStart"),
        GButton::Select => Some("GamepadSelect"),
        _ => None,
    }
}

pub(crate) fn apply_radial_deadzone(raw: [f32; 2], deadzone: f32) -> [f32; 2] {
    let mag = (raw[0] * raw[0] + raw[1] * raw[1]).sqrt();
    if !mag.is_finite() || mag <= deadzone {
        return [0.0, 0.0];
    }
    let scaled = ((mag - deadzone) / (1.0 - deadzone)).min(1.0);
    [raw[0] / mag * scaled, raw[1] / mag * scaled]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn radial_deadzone_zeroes_drift_and_rescales_outer_range() {
        assert_eq!(apply_radial_deadzone([0.05, -0.05], 0.16), [0.0, 0.0]);
        let full = apply_radial_deadzone([1.0, 0.0], 0.16);
        assert!((full[0] - 1.0).abs() < 1e-5);
        assert!((full[1]).abs() < 1e-5);
        let mid = apply_radial_deadzone([0.58, 0.0], 0.16);
        assert!((mid[0] - 0.5).abs() < 1e-4);
    }

    #[test]
    fn gamepad_button_names_are_valid_keymap_keys() {
        for btn in [
            GButton::South,
            GButton::East,
            GButton::West,
            GButton::North,
            GButton::LeftTrigger,
            GButton::RightTrigger,
            GButton::LeftTrigger2,
            GButton::RightTrigger2,
            GButton::DPadUp,
            GButton::Start,
            GButton::Select,
        ] {
            let name = button_name(btn).expect("mapped button");
            assert!(mv_keymap::key_name_is_known(name), "invalid key {name}");
        }
    }
}
