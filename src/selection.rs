//! Device selection specs and inventory-backed candidate resolution.

use crate::{
    device::{Device, Subsystem, UsbId},
    hardware::{Ch9329HidTransport, ExtronScaler, Ms21xxMetadata, V4lCapture},
};
use std::{fmt, path::PathBuf, str::FromStr};

/// One CLI device-selection specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceSpec {
    Auto,
    UsbId(UsbId),
    Path(PathBuf),
    Follow(PathBuf),
}

impl fmt::Display for DeviceSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => formatter.write_str("auto"),
            Self::UsbId(id) => write!(formatter, "0x{:04x}:0x{:04x}", id.vendor_id, id.product_id),
            Self::Path(path) => write!(formatter, "{}", path.display()),
            Self::Follow(path) => write!(formatter, "follow:{}", path.display()),
        }
    }
}

impl FromStr for DeviceSpec {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        if text.is_empty() {
            return Err("Device spec cannot be empty".into());
        }
        if text
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("follow:"))
        {
            let path = parse_device_path(&text[7..], raw)?;
            return Ok(Self::Follow(path));
        }
        if text.starts_with('/') {
            return parse_device_path(text, raw).map(Self::Path);
        }
        if let Some((vendor, product)) = text.split_once(':') {
            let vendor_id = parse_hex_id(vendor)
                .ok_or_else(|| format!("Invalid vendor ID {vendor:?} in device spec {raw:?}"))?;
            let product_id = parse_hex_id(product)
                .ok_or_else(|| format!("Invalid product ID {product:?} in device spec {raw:?}"))?;
            return Ok(Self::UsbId(UsbId {
                vendor_id,
                product_id,
            }));
        }
        Err(format!(
            "Invalid device spec {raw:?}: expected auto, VID:PID, /dev/..., or follow:/dev/..."
        ))
    }
}

fn parse_device_path(value: &str, raw: &str) -> Result<PathBuf, String> {
    let value = value.trim();
    if !value.starts_with("/dev/") {
        return Err(format!(
            "Invalid device path {value:?} in device spec {raw:?}: expected /dev/..."
        ));
    }
    Ok(PathBuf::from(value))
}

fn parse_hex_id(value: &str) -> Option<u16> {
    let value = value.trim();
    let value = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    (!value.is_empty())
        .then(|| u16::from_str_radix(value, 16).ok())
        .flatten()
}

/// A role that owns one or more endpoint kinds on a physical USB device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "roles are wired incrementally; the selector is shared"
)]
pub(crate) enum DeviceRole {
    Capture,
    Metadata,
    Hid,
    Scaler,
}

impl DeviceRole {
    fn subsystem(self) -> Subsystem {
        match self {
            Self::Capture => Subsystem::Video4Linux,
            Self::Metadata => Subsystem::Hidraw,
            Self::Hid | Self::Scaler => Subsystem::Tty,
        }
    }

    fn auto_candidates(self, devices: &[Device]) -> Vec<&Device> {
        match self {
            Self::Capture => V4lCapture::find(devices),
            Self::Metadata => Ms21xxMetadata::find(devices),
            Self::Hid => Ch9329HidTransport::find(devices),
            Self::Scaler => ExtronScaler::find(devices),
        }
    }

    fn filter(self, devices: &[Device], predicate: impl Fn(&Device) -> bool) -> Vec<&Device> {
        devices
            .iter()
            .filter(|device| device.subsystem == self.subsystem() && predicate(device))
            .collect()
    }
}

/// Resolves one role's inventory candidates, retaining follow state.
#[derive(Debug)]
pub(crate) struct Selector {
    role: DeviceRole,
    spec: DeviceSpec,
    followed: Option<UsbId>,
}

impl Selector {
    pub fn new(role: DeviceRole, spec: DeviceSpec) -> Self {
        Self {
            role,
            spec,
            followed: None,
        }
    }

    pub fn candidates<'a>(&mut self, devices: &'a [Device]) -> Vec<&'a Device> {
        match &self.spec {
            DeviceSpec::Auto => self.role.auto_candidates(devices),
            DeviceSpec::UsbId(id) => self.role.filter(devices, |device| device.usb_id == *id),
            DeviceSpec::Path(path) => self.role.filter(devices, |device| device.devnode == *path),
            DeviceSpec::Follow(path) => {
                if let Some(id) = self.followed {
                    return self.role.filter(devices, |device| device.usb_id == id);
                }
                let matches = self.role.filter(devices, |device| device.devnode == *path);
                if let [device] = matches.as_slice() {
                    self.followed = Some(device.usb_id);
                }
                matches
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DeviceRole, DeviceSpec, Selector};
    use crate::device::{Device, Subsystem, UsbId};
    use std::{path::PathBuf, str::FromStr};

    fn device(path: &str, subsystem: Subsystem, vendor_id: u16, product_id: u16) -> Device {
        Device {
            subsystem,
            devnode: path.into(),
            usb_id: UsbId {
                vendor_id,
                product_id,
            },
            usb_syspath: format!("/sys/devices/test-{path}").into(),
            usb_link_speed_kbps: None,
            name: None,
        }
    }

    fn inventory() -> Vec<Device> {
        vec![
            device("/dev/video0", Subsystem::Video4Linux, 0x345f, 0x2132),
            device("/dev/video1", Subsystem::Video4Linux, 0x1234, 0x5678),
            device("/dev/hidraw0", Subsystem::Hidraw, 0x345f, 0x2132),
            device("/dev/ttyACM0", Subsystem::Tty, 0x1a86, 0xfe0c),
        ]
    }

    #[test]
    fn parses_supported_spec_forms() {
        for (text, expected) in [
            ("auto", DeviceSpec::Auto),
            ("AUTO", DeviceSpec::Auto),
            (
                "345f:2132",
                DeviceSpec::UsbId(UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                }),
            ),
            (
                "0x345F:0x2132",
                DeviceSpec::UsbId(UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                }),
            ),
            ("/dev/video0", DeviceSpec::Path("/dev/video0".into())),
            (
                "follow:/dev/video0",
                DeviceSpec::Follow("/dev/video0".into()),
            ),
            (
                "Follow:/dev/video0",
                DeviceSpec::Follow("/dev/video0".into()),
            ),
        ] {
            assert_eq!(DeviceSpec::from_str(text).unwrap(), expected, "{text}");
        }
    }

    #[test]
    fn rejects_unknown_or_malformed_specs() {
        for text in [
            "",
            "none",
            "auto-or-none",
            "video0",
            "345f",
            "xyz:2132",
            "345f:xyz",
            "follow:video0",
            "follow:",
        ] {
            assert!(DeviceSpec::from_str(text).is_err(), "{text}");
        }
    }

    #[test]
    fn auto_uses_role_support_and_explicit_specs_can_select_other_ids() {
        let devices = inventory();
        let mut auto = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let candidates = auto.candidates(&devices);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].devnode, PathBuf::from("/dev/video0"));

        let explicit = DeviceSpec::from_str("1234:5678").unwrap();
        let mut selector = Selector::new(DeviceRole::Capture, explicit);
        assert_eq!(
            selector.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/video1")
        );

        // The wrong subsystem never matches even with the right USB ID.
        let mut metadata = Selector::new(
            DeviceRole::Metadata,
            DeviceSpec::from_str("/dev/video0").unwrap(),
        );
        assert!(metadata.candidates(&devices).is_empty());
    }

    #[test]
    fn follow_resolves_the_initial_path_then_uses_its_usb_id() {
        let mut devices = inventory();
        let mut selector = Selector::new(
            DeviceRole::Capture,
            DeviceSpec::Follow("/dev/video0".into()),
        );
        assert_eq!(
            selector.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/video0")
        );

        // The node is renumbered but the same USB identity is still present.
        devices[0].devnode = "/dev/video9".into();
        assert_eq!(
            selector.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/video9")
        );
    }

    #[test]
    fn sticky_paths_do_not_follow_a_renumbered_node() {
        let mut devices = inventory();
        let mut selector =
            Selector::new(DeviceRole::Capture, DeviceSpec::Path("/dev/video0".into()));
        assert_eq!(
            selector.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/video0")
        );

        devices[0].devnode = "/dev/video9".into();
        assert!(selector.candidates(&devices).is_empty());
    }
}
