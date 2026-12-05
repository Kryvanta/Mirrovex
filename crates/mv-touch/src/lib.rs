//! Mirrovex touch engine.
//!
//! Pure logic, no device I/O: keeps the state of up to [`MAX_CONTACTS`] fingers and turns it
//! into the contact list the iPhone's `mainTouchscreen` HID surface expects. Every report must
//! carry every finger that is still down; a lifted finger is reported exactly once more with
//! `touching = false`, then forgotten.
//!
//! Coordinates:
//! * **View space** (`ViewPoint`): what the player sees, 0..1 left to right and top to bottom.
//! * **Device space** (`DevicePoint`): HID 0..65535, always relative to the panel's native
//!   portrait orientation.
//!
//! [`Orientation`] converts between them.

pub const MAX_CONTACTS: usize = 5;
const HID_MAX: f32 = 65535.0;

/// A point on screen as the player sees it, normalised 0..1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewPoint {
    pub u: f32,
    pub v: f32,
}

impl ViewPoint {
    pub fn new(u: f32, v: f32) -> Self {
        Self {
            u: u.clamp(0.0, 1.0),
            v: v.clamp(0.0, 1.0),
        }
    }
}

/// A point in the HID touchscreen's native portrait space, 0..65535.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DevicePoint {
    pub x: u16,
    pub y: u16,
}

/// How the content is turned relative to the panel's native portrait buffer.
///
/// Matches the mirror viewer's `visualRotation` convention (CSS degrees, positive = clockwise):
/// `Ccw90` is what iOS reports as `-90` (e.g. Free Fire on iPhone 16 Pro).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Orientation {
    #[default]
    Portrait,
    /// Content rotated 90° counter-clockwise (`-90`). Device top is on the left.
    Ccw90,
    /// Content rotated 90° clockwise (`+90`). Device top is on the right.
    Cw90,
    /// Upside-down portrait.
    Rot180,
}

impl Orientation {
    pub fn from_degrees(deg: i32) -> Self {
        match deg.rem_euclid(360) {
            90 => Self::Cw90,
            180 => Self::Rot180,
            270 => Self::Ccw90,
            _ => Self::Portrait,
        }
    }

    pub fn degrees(self) -> i32 {
        match self {
            Self::Portrait => 0,
            Self::Cw90 => 90,
            Self::Rot180 => 180,
            Self::Ccw90 => -90,
        }
    }

    /// Next orientation when the user cycles with a hotkey.
    pub fn next(self) -> Self {
        match self {
            Self::Portrait => Self::Ccw90,
            Self::Ccw90 => Self::Cw90,
            Self::Cw90 => Self::Rot180,
            Self::Rot180 => Self::Portrait,
        }
    }

    /// True when the view is wider than tall.
    pub fn is_landscape(self) -> bool {
        matches!(self, Self::Ccw90 | Self::Cw90)
    }

    /// Map a view point to the device's native portrait space (normalised 0..1).
    pub fn view_to_native(self, p: ViewPoint) -> (f32, f32) {
        let (u, v) = (p.u, p.v);
        match self {
            Self::Portrait => (u, v),
            // Verified on device (R0, Free Fire): x = 1 - v, y = u.
            Self::Ccw90 => (1.0 - v, u),
            Self::Cw90 => (v, 1.0 - u),
            Self::Rot180 => (1.0 - u, 1.0 - v),
        }
    }

    pub fn view_to_device(self, p: ViewPoint) -> DevicePoint {
        let (x, y) = self.view_to_native(p);
        DevicePoint {
            x: (x * HID_MAX).round() as u16,
            y: (y * HID_MAX).round() as u16,
        }
    }

    /// Inverse of [`view_to_native`](Self::view_to_native): native buffer (x, y) to view (u, v).
    pub fn native_to_view(self, x: f32, y: f32) -> (f32, f32) {
        match self {
            Self::Portrait => (x, y),
            Self::Ccw90 => (y, 1.0 - x),
            Self::Cw90 => (1.0 - y, x),
            Self::Rot180 => (1.0 - x, 1.0 - y),
        }
    }
}

/// One finger in a report, ready for the HID layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contact {
    pub identity: u8,
    pub touching: bool,
    pub pos: DevicePoint,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SlotState {
    Free,
    Down(DevicePoint),
    /// Lifted since the last report: send once with `touching = false`, then free.
    Releasing(DevicePoint),
}

/// The five touch slots. Callers press/move/release by slot id; [`TouchState::frame`] produces
/// the report contents and advances releasing slots to free.
#[derive(Debug, Clone)]
pub struct TouchState {
    slots: [SlotState; MAX_CONTACTS],
    dirty: bool,
    urgent: bool,
}

impl Default for TouchState {
    fn default() -> Self {
        Self {
            slots: [SlotState::Free; MAX_CONTACTS],
            dirty: false,
            urgent: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchError {
    BadSlot(usize),
    NoFreeSlot,
}

impl TouchState {
    pub fn new() -> Self {
        Self::default()
    }

    /// Put a finger down (or move it, if already down) in `slot`.
    pub fn set(&mut self, slot: usize, pos: DevicePoint) -> Result<(), TouchError> {
        let s = self.slots.get_mut(slot).ok_or(TouchError::BadSlot(slot))?;
        if *s == SlotState::Down(pos) {
            return Ok(());
        }
        let was_down = matches!(*s, SlotState::Down(_));
        *s = SlotState::Down(pos);
        self.dirty = true;
        if !was_down {
            self.urgent = true;
        }
        Ok(())
    }

    /// Lift the finger in `slot`. No-op if it is not down.
    pub fn release(&mut self, slot: usize) -> Result<(), TouchError> {
        let s = self.slots.get_mut(slot).ok_or(TouchError::BadSlot(slot))?;
        if let SlotState::Down(p) = *s {
            *s = SlotState::Releasing(p);
            self.dirty = true;
            self.urgent = true;
        }
        Ok(())
    }

    /// Lift every finger.
    pub fn release_all(&mut self) {
        for i in 0..MAX_CONTACTS {
            let _ = self.release(i);
        }
    }

    /// First free slot at or after `from` (for short taps that borrow a pooled slot).
    pub fn free_slot(&self, from: usize) -> Result<usize, TouchError> {
        (from..MAX_CONTACTS)
            .find(|&i| self.slots[i] == SlotState::Free)
            .ok_or(TouchError::NoFreeSlot)
    }

    /// True once a lifted finger's release has gone out in a frame (the slot can take a new
    /// finger without the device seeing it as a move of the old one).
    pub fn is_free(&self, slot: usize) -> bool {
        matches!(self.slots.get(slot), Some(SlotState::Free))
    }

    pub fn is_down(&self, slot: usize) -> bool {
        matches!(self.slots.get(slot), Some(SlotState::Down(_)))
    }

    pub fn active_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| matches!(s, SlotState::Down(_)))
            .count()
    }

    /// True if anything changed since the last [`frame`](Self::frame).
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// True if a press or release happened since the last [`frame`](Self::frame).
    pub fn is_urgent(&self) -> bool {
        self.urgent
    }

    /// Contacts for the next report. Fingers still down are included every time (the device
    /// needs them to keep holding); fingers lifted since the last frame appear once as releases.
    pub fn frame(&mut self) -> Vec<Contact> {
        let mut out = Vec::with_capacity(MAX_CONTACTS);
        for (i, s) in self.slots.iter_mut().enumerate() {
            match *s {
                SlotState::Down(pos) => out.push(Contact {
                    identity: i as u8,
                    touching: true,
                    pos,
                }),
                SlotState::Releasing(pos) => {
                    out.push(Contact {
                        identity: i as u8,
                        touching: false,
                        pos,
                    });
                    *s = SlotState::Free;
                }
                SlotState::Free => {}
            }
        }
        self.dirty = false;
        self.urgent = false;
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dp(x: u16, y: u16) -> DevicePoint {
        DevicePoint { x, y }
    }

    #[test]
    fn ccw90_matches_device_calibration() {
        // R0: Free Fire joystick at view (0.196, 0.745) was hit with x = 1 - v, y = u.
        let d = Orientation::Ccw90.view_to_device(ViewPoint::new(0.196, 0.745));
        assert_eq!(
            d,
            dp(
                ((1.0 - 0.745) * 65535.0_f32).round() as u16,
                (0.196 * 65535.0_f32).round() as u16
            )
        );
    }

    #[test]
    fn orientation_round_trips() {
        for o in [
            Orientation::Portrait,
            Orientation::Ccw90,
            Orientation::Cw90,
            Orientation::Rot180,
        ] {
            let p = ViewPoint::new(0.2, 0.7);
            let (x, y) = o.view_to_native(p);
            let (u, v) = o.native_to_view(x, y);
            assert!((u - p.u).abs() < 1e-6 && (v - p.v).abs() < 1e-6, "{o:?}");
            assert_eq!(Orientation::from_degrees(o.degrees()), o);
        }
    }

    #[test]
    fn held_fingers_repeat_and_release_once() {
        let mut t = TouchState::new();
        t.set(0, dp(10, 10)).unwrap();
        t.set(1, dp(20, 20)).unwrap();
        assert_eq!(t.frame().len(), 2);
        // Still held: repeated.
        assert_eq!(t.frame().len(), 2);
        t.release(0).unwrap();
        let f = t.frame();
        assert_eq!(
            f,
            vec![
                Contact {
                    identity: 0,
                    touching: false,
                    pos: dp(10, 10)
                },
                Contact {
                    identity: 1,
                    touching: true,
                    pos: dp(20, 20)
                },
            ]
        );
        // Released finger is gone afterwards.
        assert_eq!(
            t.frame(),
            vec![Contact {
                identity: 1,
                touching: true,
                pos: dp(20, 20)
            }]
        );
    }

    #[test]
    fn pooled_slots() {
        let mut t = TouchState::new();
        for i in 0..MAX_CONTACTS {
            let s = t.free_slot(0).unwrap();
            assert_eq!(s, i);
            t.set(s, dp(0, 0)).unwrap();
        }
        assert_eq!(t.free_slot(0), Err(TouchError::NoFreeSlot));
        assert_eq!(t.set(5, dp(0, 0)), Err(TouchError::BadSlot(5)));
        t.release(2).unwrap();
        // Releasing slot is not free until it has been reported.
        assert_eq!(t.free_slot(0), Err(TouchError::NoFreeSlot));
        t.frame();
        assert_eq!(t.free_slot(0), Ok(2));
    }

    #[test]
    fn urgent_tracks_press_and_release_and_skips_same_coord() {
        let mut t = TouchState::new();
        t.set(0, dp(10, 10)).unwrap();
        assert!(t.is_dirty() && t.is_urgent());
        t.frame();
        assert!(!t.is_dirty() && !t.is_urgent());

        // Same coordinate is a no-op.
        t.set(0, dp(10, 10)).unwrap();
        assert!(!t.is_dirty() && !t.is_urgent());

        // Moving a held finger marks dirty, not urgent.
        t.set(0, dp(12, 10)).unwrap();
        assert!(t.is_dirty() && !t.is_urgent());
        t.frame();
        assert!(!t.is_dirty() && !t.is_urgent());

        // Releasing marks both dirty and urgent.
        t.release(0).unwrap();
        assert!(t.is_dirty() && t.is_urgent());
        t.frame();
        assert!(!t.is_dirty() && !t.is_urgent());
    }
}
