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

#[cfg(test)]
mod tests {
    use super::{has_capture, parse_usb_id};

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
