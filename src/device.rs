use std::path::PathBuf;

/// One USB device-node endpoint, not an entire physical USB unit.
#[derive(Debug, PartialEq, Eq)]
pub struct Device {
    pub subsystem: Subsystem,
    pub devnode: PathBuf,
    pub usb_id: UsbId,
}

/// The Linux subsystem exposing an endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Subsystem {
    Video4Linux,
    Hidraw,
    Tty,
    Input,
}

/// USB device-type identity; it does not uniquely identify a physical unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsbId {
    pub vendor_id: u16,
    pub product_id: u16,
}
