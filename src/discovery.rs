use crate::device::{Device, Subsystem, UsbId};
use std::ffi::OsStr;
use std::io;

/// Lists USB endpoints using udev metadata without opening device nodes.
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

        let Some(usb) = device.parent_with_subsystem_devtype("usb", "usb_device")? else {
            continue;
        };
        let usb_id = UsbId {
            vendor_id: read_usb_attribute(&usb, "idVendor")?,
            product_id: read_usb_attribute(&usb, "idProduct")?,
        };
        devices.push(Device {
            subsystem,
            devnode: devnode.to_path_buf(),
            usb_id,
            usb_syspath: usb.syspath().to_path_buf(),
            usb_link_speed_kbps: usb
                .attribute_value("speed")
                .and_then(OsStr::to_str)
                .and_then(parse_usb_speed_kbps),
        });
    }

    Ok(devices)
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
    use super::{has_capture, parse_usb_id, parse_usb_speed_kbps};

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
