//! Platform-independent input events submitted to the HID manager.
//! These describe user actions before policy processing and report construction.

use crate::hid_key::HidKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ButtonState {
    Pressed,
    Released,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

/// Position within the displayed TARGET image, independent of backend units.
/// Both coordinates must be finite and in 0..=1; the caller maps the UI rectangle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbsolutePosition {
    pub x: f64,
    pub y: f64,
}

/// Unaccelerated movement in TARGET relative units, including fractional parts.
/// Values must be finite. The worker retains fractions; events too large for one report are dropped.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RelativeMotion {
    pub dx: f64,
    pub dy: f64,
}

/// Application input after local shortcuts and platform key conversion.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum InputEvent {
    /// USB keyboard usages, including E0..E7 for distinct left/right modifiers.
    /// Duplicate presses and unmatched releases are forwarded; TARGET owns repeat.
    Key {
        key: HidKey,
        state: ButtonState,
    },
    AbsoluteMotion(AbsolutePosition),
    /// Uses the last accepted absolute position. Submit position changes first.
    AbsoluteButton {
        button: MouseButton,
        state: ButtonState,
    },
    /// Signed vertical wheel units, including fractions; must be finite.
    /// Uses the last accepted absolute position.
    AbsoluteWheel {
        delta: f64,
    },
    RelativeMotion(RelativeMotion),
    RelativeButton {
        button: MouseButton,
        state: ButtonState,
    },
    /// Signed vertical wheel units, including fractions; must be finite.
    RelativeWheel {
        delta: f64,
    },
}

/// Input rejection discovered during processing after successful submission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputRejection {
    NotReady,
    InvalidPosition,
    InvalidDelta,
    /// Drop the new press while retaining existing holds. A later press can use
    /// a newly freed slot; an unmatched release is harmless.
    KeySlotsFull,
}
