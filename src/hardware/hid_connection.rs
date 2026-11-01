use super::hid_error::HidError;
use crate::device::Device;

/// The backend's TARGET enumeration observation, not proof of live cable presence
/// or input delivery. KVM-Go may retain Enumerated after TARGET is unplugged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetStatus {
    Enumerated,
    NotEnumerated,
    Unsupported,
}

/// TARGET-reported keyboard output LEDs, not local key-toggle predictions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyboardLeds {
    pub num_lock: bool,
    pub caps_lock: bool,
    pub scroll_lock: bool,
}

/// Facts obtained by one backend status query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HidStatus {
    pub target: TargetStatus,
    /// None when this backend does not report keyboard LEDs.
    pub keyboard_leds: Option<KeyboardLeds>,
}

/// Synchronous lifecycle and status operations on an owned HID connection.
/// Timeouts and other backend configuration are supplied when creating the owner.
pub trait HidConnection {
    /// Opens the supplied endpoint and establishes synchronized communication.
    /// Called while closed; discovery and device selection belong to the caller.
    /// Failure leaves the connection closed. Opening does not prove TARGET delivery.
    fn open(&mut self, device: &Device) -> Result<(), HidError>;

    /// Releases the connection. Calling close on a closed connection is harmless.
    /// Owned resources must also be released automatically when their owner is dropped.
    fn close(&mut self);

    /// Requests one firmware reboot on an open connection and retires that connection.
    /// Success means the device acknowledged acceptance, not that it finished booting.
    /// Does not wait for USB recovery. Leaves the connection closed; the caller
    /// waits for recovery and supplies the current Device to open.
    /// Firmware may reboot before replying, so a missing ACK leaves acceptance
    /// uncertain even if the device actually rebooted.
    /// The reboot command must not be retried when its effect is uncertain.
    fn reboot(&mut self) -> Result<(), HidError>;

    /// Queries TARGET enumeration and supported keyboard LEDs on an open
    /// connection. Timeout, disconnect, and malformed replies are errors.
    fn query_status(&mut self) -> Result<HidStatus, HidError>;
}
