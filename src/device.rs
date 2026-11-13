use std::path::{Path, PathBuf};

/// One device-node endpoint, not an entire physical unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Device {
    pub subsystem: Subsystem,
    pub devnode: PathBuf,
    /// Present for USB-backed endpoints; absent for non-USB serial ports.
    pub usb: Option<UsbIdentity>,
    /// Human-readable vendor and product name for display, not a stable identity.
    /// None when udev/sysfs exposes no usable name.
    pub name: Option<String>,
}

impl Device {
    /// Checks endpoint kind and membership in a list of supported USB IDs.
    pub fn matches(&self, subsystem: Subsystem, usb_ids: &[UsbId]) -> bool {
        self.subsystem == subsystem
            && self
                .usb_id()
                .is_some_and(|usb_id| usb_ids.contains(&usb_id))
    }

    pub fn usb_id(&self) -> Option<UsbId> {
        self.usb.as_ref().map(|usb| usb.id)
    }

    pub fn usb_syspath(&self) -> Option<&Path> {
        self.usb.as_ref().map(|usb| usb.syspath.as_path())
    }

    pub fn usb_link_speed_kbps(&self) -> Option<u32> {
        self.usb.as_ref().and_then(|usb| usb.link_speed_kbps)
    }
}

/// USB device identity and attachment metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsbIdentity {
    pub id: UsbId,
    /// Current USB device ancestor in sysfs; shared by its endpoint nodes.
    /// Identifies the attachment location, not a persistent hardware identity.
    pub syspath: PathBuf,
    /// Negotiated USB-device link rate in kbit/s, not measured capture throughput.
    /// None when the kernel speed attribute is unavailable or unrecognized.
    pub link_speed_kbps: Option<u32>,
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
    use super::{Device, Subsystem, UsbId, UsbIdentity};

    #[test]
    fn matches_any_supported_id_with_the_required_subsystem() {
        let unsupported_id = UsbId {
            vendor_id: 0x1234,
            product_id: 0x5678,
        };
        let device = Device {
            subsystem: Subsystem::Tty,
            devnode: "/dev/ttyACM0".into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x1a86,
                    product_id: 0xfe0c,
                },
                syspath: "/sys/devices/test-usb".into(),
                link_speed_kbps: None,
            }),
            name: None,
        };
        let supported_ids = [unsupported_id, device.usb_id().unwrap()];

        assert!(device.matches(Subsystem::Tty, &supported_ids));
        assert!(!device.matches(Subsystem::Hidraw, &supported_ids));
        assert!(!device.matches(Subsystem::Tty, &[unsupported_id]));
        assert!(!device.matches(Subsystem::Tty, &[]));
    }

    #[test]
    fn non_usb_endpoints_have_no_usb_identity() {
        let device = Device {
            subsystem: Subsystem::Tty,
            devnode: "/dev/ttyS0".into(),
            usb: None,
            name: None,
        };

        assert_eq!(device.usb_id(), None);
        assert_eq!(device.usb_syspath(), None);
        assert_eq!(device.usb_link_speed_kbps(), None);
        assert!(!device.matches(Subsystem::Tty, &[]));
    }
}
