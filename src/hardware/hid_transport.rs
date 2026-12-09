use super::hid_error::HidError;
use crate::hid_key::HidKey;

/// Backend-independent logical absolute-coordinate range. Backends map this
/// shared report space to their wire format when the native range differs.
pub const ABSOLUTE_COORDINATE_MAX: u16 = 4095;
/// Shared report limits for relative movement and vertical wheel deltas.
pub const MOUSE_DELTA_MAX: i8 = 127;
pub const MOUSE_DELTA_MIN: i8 = -MOUSE_DELTA_MAX;

/// Synchronous transport for complete HID reports, owned by one caller.
///
/// Calls preserve submission order without queuing, merging, or tracking keys.
/// Success means backend protocol completion, not confirmed TARGET delivery.
/// Each call uses the backend's configured timeout; uncertain input is never retried.
/// Opening and link synchronization belong to the concrete backend.
pub trait HidTransport {
    fn send_keyboard(&mut self, report: &KeyboardReport) -> Result<(), HidError>;

    fn send_absolute_mouse(&mut self, report: &AbsoluteMouseReport) -> Result<(), HidError>;

    fn send_relative_mouse(&mut self, report: &RelativeMouseReport) -> Result<(), HidError>;

    /// Whether the target needs the Windows 98 absolute-HID workaround.
    /// Transports that support the workaround override this; the shared output
    /// path uses it to follow every relative wheel with a clear wheel=0 report.
    fn win98_workaround(&self) -> bool {
        false
    }
}

/// Complete held-key state; zero modifiers and six None slots release the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyboardReport {
    /// Bits 0..7: left Ctrl/Shift/Alt/Meta, then right Ctrl/Shift/Alt/Meta.
    pub modifiers: u8,
    /// Six ordinary usages; None encodes as a zero slot on the wire.
    /// No duplicates or modifiers; modifier usages belong in the modifier byte.
    pub keys: [Option<HidKey>; 6],
}

/// Complete held-button state shared by both mouse report kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseButtons {
    pub left: bool,
    pub right: bool,
    pub middle: bool,
}

/// One absolute mouse report, already mapped into transport coordinates.
/// Coordinates use 0..=ABSOLUTE_COORDINATE_MAX; wheel uses MOUSE_DELTA_MIN..=MOUSE_DELTA_MAX.
/// Each backend converts this shared logical space to its native wire format.
/// Releasing buttons keeps the desired position and uses zero wheel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsoluteMouseReport {
    pub x: u16,
    pub y: u16,
    pub buttons: MouseButtons,
    pub wheel: i8,
}

/// One relative mouse report; movement and wheel use MOUSE_DELTA_MIN..=MOUSE_DELTA_MAX.
/// The caller must fit each report into these shared logical limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelativeMouseReport {
    pub dx: i8,
    pub dy: i8,
    pub buttons: MouseButtons,
    pub wheel: i8,
}
