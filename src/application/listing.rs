//! Inventory printed by the `--list-devices` CLI option.

use crate::{
    device::{Device, Subsystem},
    discovery,
    hardware::{Ch9329HidTransport, ExtronScaler, Ms21xxMetadata, V4lCapture},
};
use std::io;

const SUPPORTED_NOTE: &str =
    "Showing supported devices only. Pass --all to include unsupported USB devices.";
const ALL_NOTE: &str = "Showing all detected endpoints.";

pub(super) fn list_devices(all: bool) -> io::Result<String> {
    let devices = discovery::discover()?;
    Ok(format_devices(&devices, all))
}

fn format_devices(devices: &[Device], all: bool) -> String {
    let mut captures = V4lCapture::find(devices);
    let mut metadata = Ms21xxMetadata::find(devices);
    let mut hid = Ch9329HidTransport::find(devices);
    let mut scalers = ExtronScaler::find(devices);
    sort_by_devnode(&mut captures);
    sort_by_devnode(&mut metadata);
    sort_by_devnode(&mut hid);
    sort_by_devnode(&mut scalers);

    let mut output = String::new();
    section(&mut output, "Capture (--capture):", &captures);
    section(&mut output, "Capture metadata (--metadata):", &metadata);
    section(&mut output, "HID controller (--hid):", &hid);
    section(&mut output, "Scaler (--scaler):", &scalers);

    if all {
        let supported = [&captures, &metadata, &hid, &scalers]
            .into_iter()
            .flatten()
            .copied()
            .collect::<Vec<_>>();
        let mut other = devices
            .iter()
            .filter(|device| device.subsystem != Subsystem::Input)
            .filter(|device| !supported.contains(device))
            .collect::<Vec<_>>();
        sort_by_devnode(&mut other);
        if !other.is_empty() {
            section(&mut output, "Other devices (unsupported):", &other);
        }
    }

    output.push_str(if all { ALL_NOTE } else { SUPPORTED_NOTE });
    output.push('\n');
    output
}

fn sort_by_devnode(devices: &mut [&Device]) {
    devices.sort_by(|a, b| a.devnode.cmp(&b.devnode));
}

fn section(output: &mut String, title: &str, devices: &[&Device]) {
    output.push_str(title);
    output.push('\n');
    if devices.is_empty() {
        output.push_str("  (none detected)\n");
    } else {
        for device in devices {
            output.push_str(&device_line(device));
            output.push('\n');
        }
    }
    output.push('\n');
}

fn device_line(device: &Device) -> String {
    let mut line = format!(
        "  0x{:04x}:0x{:04x}  {}",
        device.usb_id.vendor_id,
        device.usb_id.product_id,
        device.devnode.display()
    );
    if let Some(name) = &device.name {
        line.push_str("  ");
        line.push_str(name);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::format_devices;
    use crate::device::{Device, Subsystem, UsbId};

    fn device(
        path: &str,
        subsystem: Subsystem,
        vendor_id: u16,
        product_id: u16,
        name: Option<&str>,
    ) -> Device {
        Device {
            subsystem,
            devnode: path.into(),
            usb_id: UsbId {
                vendor_id,
                product_id,
            },
            usb_syspath: "/sys/devices/test-usb".into(),
            usb_link_speed_kbps: None,
            name: name.map(str::to_owned),
        }
    }

    fn inventory() -> Vec<Device> {
        vec![
            device(
                "/dev/video0",
                Subsystem::Video4Linux,
                0x345f,
                0x2132,
                Some("Acme Imaging Capture One"),
            ),
            device(
                "/dev/video2",
                Subsystem::Video4Linux,
                0x534d,
                0x2109,
                Some("Acme Imaging Capture Two"),
            ),
            device(
                "/dev/hidraw0",
                Subsystem::Hidraw,
                0x345f,
                0x2132,
                Some("Acme Imaging Metadata Bridge"),
            ),
            device(
                "/dev/ttyACM0",
                Subsystem::Tty,
                0x1a86,
                0xfe0c,
                Some("Example Electronics Widget Host"),
            ),
            device(
                "/dev/ttyUSB0",
                Subsystem::Tty,
                0x1ce2,
                0x0002,
                Some("Example Controls Scaler X1"),
            ),
            device(
                "/dev/video4",
                Subsystem::Video4Linux,
                0x1234,
                0x5678,
                Some("Fictional Devices Unsupported Camera"),
            ),
            device(
                "/dev/hidraw1",
                Subsystem::Hidraw,
                0x1234,
                0x5678,
                Some("Example Corp. Wireless Receiver"),
            ),
            device("/dev/ttyUSB1", Subsystem::Tty, 0xdead, 0xbeef, None),
            device("/dev/input/event0", Subsystem::Input, 0x1a86, 0xfe00, None),
        ]
    }

    #[test]
    fn supported_listing_groups_roles_and_hides_unsupported_devices() {
        assert_eq!(
            format_devices(&inventory(), false),
            concat!(
                "Capture (--capture):\n",
                "  0x345f:0x2132  /dev/video0  Acme Imaging Capture One\n",
                "  0x534d:0x2109  /dev/video2  Acme Imaging Capture Two\n",
                "\n",
                "Capture metadata (--metadata):\n",
                "  0x345f:0x2132  /dev/hidraw0  Acme Imaging Metadata Bridge\n",
                "\n",
                "HID controller (--hid):\n",
                "  0x1a86:0xfe0c  /dev/ttyACM0  Example Electronics Widget Host\n",
                "\n",
                "Scaler (--scaler):\n",
                "  0x1ce2:0x0002  /dev/ttyUSB0  Example Controls Scaler X1\n",
                "\n",
                "Showing supported devices only. Pass --all to include unsupported USB devices.\n",
            )
        );
    }

    #[test]
    fn all_listing_appends_unsupported_devices_but_not_input_events() {
        let output = format_devices(&inventory(), true);
        assert!(output.contains(concat!(
            "Other devices (unsupported):\n",
            "  0x1234:0x5678  /dev/hidraw1  Example Corp. Wireless Receiver\n",
            "  0xdead:0xbeef  /dev/ttyUSB1\n",
            "  0x1234:0x5678  /dev/video4  Fictional Devices Unsupported Camera\n",
            "\n",
            "Showing all detected endpoints.\n",
        )));
        assert!(!output.contains("/dev/input/event0"));
    }

    #[test]
    fn empty_roles_are_reported_explicitly() {
        let output = format_devices(&[], false);
        assert_eq!(output.matches("  (none detected)\n").count(), 4);
        assert!(!output.contains("Other devices"));
    }
}
