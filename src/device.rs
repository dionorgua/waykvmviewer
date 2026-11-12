use std::path::PathBuf;

/// One USB device-node endpoint, not an entire physical USB unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub subsystem: Subsystem,
    pub devnode: PathBuf,
    pub usb_id: UsbId,
    /// Current USB device ancestor in sysfs; shared by its endpoint nodes.
    /// Identifies the attachment location, not a persistent hardware identity.
    pub usb_syspath: PathBuf,
    /// Negotiated USB-device link rate in kbit/s, not measured capture throughput.
    /// None when the kernel speed attribute is unavailable or unrecognized.
    pub usb_link_speed_kbps: Option<u32>,
    /// Human-readable vendor and product name for display, not a stable identity.
    /// None when udev/sysfs exposes no usable name.
    pub name: Option<String>,
}

impl Device {
    /// Checks endpoint kind and membership in a list of supported USB IDs.
    pub fn matches(&self, subsystem: Subsystem, usb_ids: &[UsbId]) -> bool {
        self.subsystem == subsystem && usb_ids.contains(&self.usb_id)
    }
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

#[cfg(test)]
mod tests {
    use super::{Device, Subsystem, UsbId};

    #[test]
    fn matches_any_supported_id_with_the_required_subsystem() {
        let unsupported_id = UsbId {
            vendor_id: 0x1234,
            product_id: 0x5678,
        };
        let device = Device {
            subsystem: Subsystem::Tty,
            devnode: "/dev/ttyACM0".into(),
            usb_syspath: "/sys/devices/test-usb".into(),
            usb_link_speed_kbps: None,
            name: None,
            usb_id: UsbId {
                vendor_id: 0x1a86,
                product_id: 0xfe0c,
            },
        };
        let supported_ids = [unsupported_id, device.usb_id];

        assert!(device.matches(Subsystem::Tty, &supported_ids));
        assert!(!device.matches(Subsystem::Hidraw, &supported_ids));
        assert!(!device.matches(Subsystem::Tty, &[unsupported_id]));
        assert!(!device.matches(Subsystem::Tty, &[]));
    }
}
