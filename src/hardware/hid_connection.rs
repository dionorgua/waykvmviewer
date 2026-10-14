use crate::device::Device;

/// The backend's TARGET enumeration observation, not proof of live cable presence
/// or input delivery. KVM-Go may retain Enumerated after TARGET is unplugged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetStatus {
    Enumerated,
    NotEnumerated,
    Unsupported,
}

/// Synchronous lifecycle and status operations on an owned HID connection.
/// Timeouts and other backend configuration are supplied when creating the owner.
pub trait HidConnection {
    /// Backend-specific lifecycle and query failures.
    type ConnectionError: std::error::Error;

    /// Opens the supplied endpoint and establishes synchronized communication.
    /// Called while closed; discovery and device selection belong to the caller.
    /// Failure leaves the connection closed. Opening does not prove TARGET delivery.
    fn open(&mut self, device: &Device) -> Result<(), Self::ConnectionError>;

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
    fn reboot(&mut self) -> Result<(), Self::ConnectionError>;

    /// Queries TARGET status on an open connection. Unsupported is a capability
    /// result; timeout, disconnect, and malformed replies are errors.
    fn query_target_status(&mut self) -> Result<TargetStatus, Self::ConnectionError>;
}
