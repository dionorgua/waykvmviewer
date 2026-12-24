use crate::device::{Device, Subsystem, UsbId, UsbIdentity};
use std::ffi::OsStr;
use std::io;

/// Lists endpoints using udev metadata without opening device nodes.
/// USB metadata is captured when available; non-USB tty ports are included.
pub fn discover() -> io::Result<Vec<Device>> {
    let mut enumerator = udev::Enumerator::new()?;
    for subsystem in ["video4linux", "hidraw", "tty", "input"] {
        enumerator.match_subsystem(subsystem)?;
    }

    let mut devices = Vec::new();
    for device in enumerator.scan_devices()? {
        let Some(devnode) = device.devnode() else {
            continue;
        };
        let subsystem = match device.subsystem().and_then(OsStr::to_str) {
            Some("video4linux") => {
                let capabilities = device
                    .property_value("ID_V4L_CAPABILITIES")
                    .and_then(OsStr::to_str);
                if !has_capture(capabilities) {
                    continue;
                }
                Subsystem::Video4Linux
            }
            Some("hidraw") => Subsystem::Hidraw,
            Some("tty") => Subsystem::Tty,
            Some("input")
                if device
                    .sysname()
                    .to_str()
                    .is_some_and(|name| name.starts_with("event")) =>
            {
                Subsystem::Input
            }
            _ => continue,
        };

        let usb = device.parent_with_subsystem_devtype("usb", "usb_device")?;
        let (usb, name) = match usb {
            Some(usb) => {
                let identity = UsbIdentity {
                    id: UsbId {
                        vendor_id: read_usb_attribute(&usb, "idVendor")?,
                        product_id: read_usb_attribute(&usb, "idProduct")?,
                    },
                    syspath: usb.syspath().to_path_buf(),
                    link_speed_kbps: usb
                        .attribute_value("speed")
                        .and_then(OsStr::to_str)
                        .and_then(parse_usb_speed_kbps),
                };
                let name = device_name(&device, &usb);
                (Some(identity), name)
            }
            None if subsystem == Subsystem::Tty && !is_virtual(&device) => (None, None),
            None => continue,
        };
        devices.push(Device {
            subsystem,
            devnode: devnode.to_path_buf(),
            usb,
            name,
        });
    }

    Ok(devices)
}

/// Excludes kernel virtual terminals and ptys from non-USB serial candidates.
fn is_virtual(device: &udev::Device) -> bool {
    device
        .syspath()
        .components()
        .any(|component| component.as_os_str() == "virtual")
}

/// Prefers hwdb's descriptive names, then sysfs strings, then raw udev fields.
fn device_name(endpoint: &udev::Device, usb: &udev::Device) -> Option<String> {
    let vendor = property(endpoint, usb, "ID_VENDOR_FROM_DATABASE")
        .or_else(|| {
            usb.attribute_value("manufacturer")
                .and_then(OsStr::to_str)
                .and_then(clean_name)
        })
        .or_else(|| property(endpoint, usb, "ID_VENDOR"));
    let model = property(endpoint, usb, "ID_MODEL_FROM_DATABASE")
        .or_else(|| {
            usb.attribute_value("product")
                .and_then(OsStr::to_str)
                .and_then(clean_name)
        })
        .or_else(|| property(endpoint, usb, "ID_MODEL"));
    join_name(vendor, model)
}

fn join_name(vendor: Option<String>, model: Option<String>) -> Option<String> {
    match (vendor, model) {
        (Some(vendor), Some(model)) => {
            if model_starts_with_brand(&vendor, &model) {
                Some(model)
            } else {
                Some(format!("{vendor} {model}"))
            }
        }
        (Some(name), None) | (None, Some(name)) => Some(name),
        (None, None) => None,
    }
}

fn model_starts_with_brand(vendor: &str, model: &str) -> bool {
    let brand = vendor.split_whitespace().next().unwrap_or_default();
    let first = model.split_whitespace().next().unwrap_or_default();
    brand
        .trim_end_matches(',')
        .eq_ignore_ascii_case(first.trim_end_matches(','))
}

pub(crate) fn database_name(device: &udev::Device) -> Option<String> {
    let vendor = device
        .property_value("ID_VENDOR_FROM_DATABASE")
        .and_then(OsStr::to_str)
        .and_then(clean_name);
    let model = device
        .property_value("ID_MODEL_FROM_DATABASE")
        .and_then(OsStr::to_str)
        .and_then(clean_name);
    join_name(vendor, model)
}

fn property(endpoint: &udev::Device, usb: &udev::Device, key: &str) -> Option<String> {
    [endpoint, usb].into_iter().find_map(|device| {
        device
            .property_value(key)
            .and_then(OsStr::to_str)
            .and_then(clean_name)
    })
}

fn clean_name(value: &str) -> Option<String> {
    let name = value
        .replace('_', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!name.is_empty()).then_some(name)
}

fn has_capture(capabilities: Option<&str>) -> bool {
    match capabilities {
        Some(value) => value.split(':').any(|token| token == "capture"),
        None => false,
    }
}

fn read_usb_attribute(device: &udev::Device, name: &str) -> io::Result<u16> {
    let value = device
        .attribute_value(name)
        .and_then(OsStr::to_str)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Missing or invalid {name} at {}",
                    device.syspath().display()
                ),
            )
        })?;
    parse_usb_id(value).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Invalid {name} at {}: {error}", device.syspath().display()),
        )
    })
}

fn parse_usb_id(value: &str) -> io::Result<u16> {
    u16::from_str_radix(value, 16).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Invalid USB ID {value:?}: {error}"),
        )
    })
}

/// sysfs reports decimal Mbit/s. Preserve fractional rates without rounding.
fn parse_usb_speed_kbps(value: &str) -> Option<u32> {
    let value = value.trim();
    let (whole, fraction) = value.split_once('.').unwrap_or((value, "0"));
    if whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !(1..=3).contains(&fraction.len())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let whole = whole.parse::<u32>().ok()?.checked_mul(1000)?;
    let fraction = fraction.parse::<u32>().ok()? * 10_u32.pow(3 - fraction.len() as u32);
    let speed = whole.checked_add(fraction)?;
    (speed != 0).then_some(speed)
}

#[cfg(test)]
mod tests {
    use super::{clean_name, has_capture, join_name, parse_usb_id, parse_usb_speed_kbps};

    #[test]
    fn usb_link_speeds_convert_decimal_megabits_to_integer_kilobits() {
        for (raw, kbps) in [
            ("1.5", 1500),
            ("12", 12_000),
            ("480", 480_000),
            ("480.0", 480_000),
            ("5000", 5_000_000),
            ("10000", 10_000_000),
            ("20000", 20_000_000),
            (" 5000\n", 5_000_000),
            ("0.001", 1),
            ("123.456", 123_456),
            ("4294967.295", u32::MAX),
        ] {
            assert_eq!(parse_usb_speed_kbps(raw), Some(kbps), "{raw:?}");
        }
    }

    #[test]
    fn unavailable_invalid_or_unrepresentable_usb_speeds_stay_unknown() {
        for raw in [
            "",
            "unknown",
            "0",
            "0.0",
            "-1",
            "+480",
            "NaN",
            "inf",
            "5e3",
            "480Mbps",
            ".5",
            "1.",
            "1.2.3",
            "1.0001",
            "1.+5",
            "5000000",
            "4294967.296",
            "4294967296",
        ] {
            assert_eq!(parse_usb_speed_kbps(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn capture_requires_an_exact_token() {
        assert!(has_capture(Some(":capture:")));
        assert!(has_capture(Some(":audio:capture:")));
        for value in [None, Some(":"), Some(":metadata:"), Some(":capture_extra:")] {
            assert!(!has_capture(value));
        }
    }

    #[test]
    fn friendly_names_normalize_whitespace_and_reject_empty_values() {
        assert_eq!(
            clean_name("  Example\tCamera \n").as_deref(),
            Some("Example Camera")
        );
        assert_eq!(
            clean_name("Example_Camera_Name").as_deref(),
            Some("Example Camera Name")
        );
        assert_eq!(clean_name(" \t\n"), None);
    }

    #[test]
    fn names_prefix_the_vendor_unless_the_model_already_names_the_brand() {
        assert_eq!(
            join_name(Some("Acme Imaging".into()), Some("Capture One".into())).as_deref(),
            Some("Acme Imaging Capture One")
        );
        assert_eq!(
            join_name(
                Some("Example Electronics".into()),
                Some("Widget Host".into())
            )
            .as_deref(),
            Some("Example Electronics Widget Host")
        );
        assert_eq!(
            join_name(
                Some("Example Corp.".into()),
                Some("Wireless Receiver".into())
            )
            .as_deref(),
            Some("Example Corp. Wireless Receiver")
        );
        assert_eq!(
            join_name(Some("Widget".into()), Some("Widget Pro".into())).as_deref(),
            Some("Widget Pro")
        );
        assert_eq!(
            join_name(Some("Example Works".into()), Some("Example Dock".into())).as_deref(),
            Some("Example Dock")
        );
        assert_eq!(
            join_name(Some("Vendor".into()), None).as_deref(),
            Some("Vendor")
        );
        assert_eq!(
            join_name(None, Some("Model".into())).as_deref(),
            Some("Model")
        );
        assert_eq!(join_name(None, None), None);
    }

    #[test]
    fn usb_ids_are_hexadecimal() {
        assert_eq!(parse_usb_id("345f").unwrap(), 0x345f);
        assert_eq!(parse_usb_id("FE0C").unwrap(), 0xfe0c);
        assert_eq!(parse_usb_id("0000").unwrap(), 0);
    }

    #[test]
    fn invalid_usb_ids_are_rejected() {
        for value in ["", "xyz", "345fjunk", "10000"] {
            assert_eq!(
                parse_usb_id(value).unwrap_err().kind(),
                std::io::ErrorKind::InvalidData
            );
        }
    }
}
