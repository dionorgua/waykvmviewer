/// Synchronous transport for complete HID reports, owned by one caller.
///
/// Calls preserve submission order without queuing, merging, or tracking keys.
/// Success means backend protocol completion, not confirmed TARGET delivery.
/// Each call uses the backend's configured timeout; uncertain input is never retried.
/// Opening and link synchronization belong to the concrete backend.
pub trait HidTransport {
    /// Backend-specific failures, such as timeout, disconnect, or rejection.
    type Error: std::error::Error;

    fn send_keyboard(&mut self, report: &KeyboardReport) -> Result<(), Self::Error>;

    fn send_absolute_mouse(&mut self, report: &AbsoluteMouseReport) -> Result<(), Self::Error>;

    fn send_relative_mouse(&mut self, report: &RelativeMouseReport) -> Result<(), Self::Error>;
}

/// USB HID Keyboard/Keypad page (0x07) usage, independent of Wayland keycodes.
/// Zero denotes an unused report slot, rather than a held key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyboardUsage(pub u8);

/// Complete held-key state; all zeros release the keyboard.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyboardReport {
    /// Bits 0..7: left Ctrl/Shift/Alt/Meta, then right Ctrl/Shift/Alt/Meta.
    pub modifiers: u8,
    /// Six ordinary usages, zero-padded; no duplicates, error usages, or modifiers.
    pub keys: [KeyboardUsage; 6],
}

/// Complete held-button state shared by both mouse report kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseButtons {
    pub left: bool,
    pub right: bool,
    pub middle: bool,
}

/// One absolute mouse report, already mapped into transport coordinates.
/// CH9329 callers supply x/y in 0..=4095 and wheel in -127..=127.
/// Releasing buttons keeps the desired position and uses zero wheel.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbsoluteMouseReport {
    pub x: u16,
    pub y: u16,
    pub buttons: MouseButtons,
    pub wheel: i8,
}

/// One relative mouse report; CH9329 deltas and wheel are in -127..=127.
/// The caller splits larger movements before submitting reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RelativeMouseReport {
    pub dx: i8,
    pub dy: i8,
    pub buttons: MouseButtons,
    pub wheel: i8,
}
