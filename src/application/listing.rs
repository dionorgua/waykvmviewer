//! Inventory printed by the `--list` CLI option.

use crate::{
    audio::AudioSource,
    device::{Device, Subsystem},
    discovery,
    hardware::{Ch9329HidTransport, ExtronScaler, Ms21xxMetadata, V4lCapture},
};
use std::io;

const SUPPORTED_NOTE: &str =
    "Showing supported devices only. Pass --all to include unsupported devices.";
const ALL_NOTE: &str = "Showing all detected endpoints.";

pub(super) fn list_devices(all: bool) -> io::Result<String> {
    let devices = discovery::discover()?;
    let sources = crate::audio::discover_sources().unwrap_or_else(|error| {
        log::warn!("Cannot list audio sources: {error}");
        Vec::new()
    });
    let audio = select_audio(&devices, all, &sources);
    Ok(format_devices(&devices, all, &audio))
}

fn select_audio(devices: &[Device], all: bool, sources: &[AudioSource]) -> Vec<AudioSource> {
    let mut selected = if all {
        sources.to_vec()
    } else {
        let captures = V4lCapture::find(devices)
            .into_iter()
            .filter_map(Device::usb_id)
            .collect::<Vec<_>>();
        super::audio::sources_for_captures(&captures, sources)
    };
    selected.sort_by(|a, b| a.node_name.cmp(&b.node_name));
    selected
}

fn format_devices(devices: &[Device], all: bool, audio: &[AudioSource]) -> String {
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
    audio_section(&mut output, audio);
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
    devices.sort_by(|a, b| devnode_order(a, b));
}

fn devnode_order(a: &Device, b: &Device) -> std::cmp::Ordering {
    let a_text = a.devnode.to_string_lossy();
    let b_text = b.devnode.to_string_lossy();
    let (a_prefix, a_number) = split_trailing_number(&a_text);
    let (b_prefix, b_number) = split_trailing_number(&b_text);
    a_prefix
        .cmp(b_prefix)
        .then_with(|| a_number.cmp(&b_number))
        .then_with(|| a_text.as_ref().cmp(b_text.as_ref()))
}

fn split_trailing_number(text: &str) -> (&str, Option<u64>) {
    let prefix = text.trim_end_matches(|character: char| character.is_ascii_digit());
    let digits = &text[prefix.len()..];
    (prefix, digits.parse().ok())
}

fn audio_section(output: &mut String, sources: &[AudioSource]) {
    output.push_str("Audio (--audio):\n");
    if sources.is_empty() {
        output.push_str("  (none detected)\n\n");
        return;
    }
    for source in sources {
        let name = source.description.as_deref().unwrap_or(&source.node_name);
        let selector = match source.usb_id() {
            Some(usb_id) if !source.is_monitor && !source.is_virtual => {
                format!("0x{:04x}:0x{:04x}", usb_id.vendor_id, usb_id.product_id)
            }
            _ => format!("node:{}", source.node_name),
        };
        let mut line = format!("  {selector}  {name}");
        if source.is_monitor {
            line.push_str(" [monitor]");
        }
        if source.is_virtual {
            line.push_str(" [virtual]");
        }
        output.push_str(&line);
        output.push('\n');
    }
    output.push('\n');
}

fn section(output: &mut String, title: &str, devices: &[&Device]) {
    output.push_str(title);
    output.push('\n');
    if devices.is_empty() {
        output.push_str("  (none detected)\n");
    } else {
        let name_width = devices
            .iter()
            .filter(|device| device.name.is_some())
            .map(|device| device.devnode.to_string_lossy().chars().count())
            .max()
            .unwrap_or(0);
        for device in devices {
            output.push_str(&device_line(device, name_width));
            output.push('\n');
        }
    }
    output.push('\n');
}

fn device_line(device: &Device, name_width: usize) -> String {
    let path = device.devnode.display().to_string();
    let path_cell = if device.name.is_some() {
        format!("{path:<name_width$}")
    } else {
        path
    };
    let mut line = match device.usb_id() {
        Some(usb_id) => format!(
            "  0x{:04x}:0x{:04x}  {path_cell}",
            usb_id.vendor_id, usb_id.product_id
        ),
        None => format!("  {:13}  {path_cell}", ""),
    };
    if let Some(name) = &device.name {
        line.push_str("  ");
        line.push_str(name);
    }
    line
}

#[cfg(test)]
mod tests {
    use super::{format_devices, select_audio, sort_by_devnode};
    use crate::{
        audio::{AudioDevice, AudioSource},
        device::{Device, Subsystem, UsbId, UsbIdentity},
    };

    fn audio_source(node_name: &str, usb_id: Option<UsbId>, description: &str) -> AudioSource {
        AudioSource {
            node_name: node_name.into(),
            description: Some(description.into()),
            channels: Some(2),
            is_monitor: false,
            is_virtual: false,
            device: usb_id.map(|id| AudioDevice {
                vendor_id: Some(format!("{:04x}", id.vendor_id)),
                product_id: Some(format!("{:04x}", id.product_id)),
                serial: None,
                bus: Some("usb".into()),
                bus_path: None,
            }),
        }
    }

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
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id,
                    product_id,
                },
                syspath: "/sys/devices/test-usb".into(),
                link_speed_kbps: None,
            }),
            name: name.map(str::to_owned),
        }
    }

    fn non_usb_device(path: &str) -> Device {
        Device {
            subsystem: Subsystem::Tty,
            devnode: path.into(),
            usb: None,
            name: None,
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
    fn device_paths_sort_numerically() {
        let devices = [
            device("/dev/hidraw13", Subsystem::Hidraw, 0x1111, 1, None),
            device("/dev/ttyACM0", Subsystem::Tty, 0x1111, 2, None),
            device("/dev/video10", Subsystem::Video4Linux, 0x1111, 3, None),
            device("/dev/hidraw2", Subsystem::Hidraw, 0x1111, 4, None),
            device("/dev/video2", Subsystem::Video4Linux, 0x1111, 5, None),
            device("/dev/hidraw1", Subsystem::Hidraw, 0x1111, 6, None),
        ];
        let mut sorted = devices.iter().collect::<Vec<_>>();
        sort_by_devnode(&mut sorted);
        assert_eq!(
            sorted
                .iter()
                .map(|device| device.devnode.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
            vec![
                "/dev/hidraw1",
                "/dev/hidraw2",
                "/dev/hidraw13",
                "/dev/ttyACM0",
                "/dev/video2",
                "/dev/video10",
            ]
        );
    }

    #[test]
    fn supported_listing_groups_roles_and_hides_unsupported_devices() {
        assert_eq!(
            format_devices(&inventory(), false, &[]),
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
                "Audio (--audio):\n",
                "  (none detected)\n",
                "\n",
                "Scaler (--scaler):\n",
                "  0x1ce2:0x0002  /dev/ttyUSB0  Example Controls Scaler X1\n",
                "\n",
                "Showing supported devices only. Pass --all to include unsupported devices.\n",
            )
        );
    }

    #[test]
    fn all_listing_appends_unsupported_devices_but_not_input_events() {
        let output = format_devices(&inventory(), true, &[]);
        assert!(output.contains(concat!(
            "Other devices (unsupported):\n",
            "  0x1234:0x5678  /dev/hidraw1  Example Corp. Wireless Receiver\n",
            "  0xdead:0xbeef  /dev/ttyUSB1\n",
            "  0x1234:0x5678  /dev/video4   Fictional Devices Unsupported Camera\n",
            "\n",
            "Showing all detected endpoints.\n",
        )));
        assert!(!output.contains("/dev/input/event0"));
    }

    #[test]
    fn all_listing_aligns_non_usb_paths_under_usb_paths() {
        let mut devices = inventory();
        devices.push(non_usb_device("/dev/ttyS0"));
        let output = format_devices(&devices, true, &[]);
        assert!(!output.contains("non-USB"));
        let usb_line = output
            .lines()
            .find(|line| line.contains("/dev/ttyUSB1"))
            .unwrap();
        let serial_line = output
            .lines()
            .find(|line| line.contains("/dev/ttyS0"))
            .unwrap();
        assert_eq!(
            serial_line.find("/dev/ttyS0"),
            usb_line.find("/dev/ttyUSB1")
        );
        assert!(!output.contains("0x0000:0x0000"));
    }

    #[test]
    fn names_align_when_device_paths_have_different_lengths() {
        let devices = [
            device(
                "/dev/hidraw7",
                Subsystem::Hidraw,
                0x413c,
                0xb06f,
                Some("Dell dock"),
            ),
            device(
                "/dev/hidraw13",
                Subsystem::Hidraw,
                0x0a12,
                0x4007,
                Some("Cambridge Silicon Radio"),
            ),
        ];
        let output = format_devices(&devices, true, &[]);
        let dock = output
            .lines()
            .find(|line| line.contains("Dell dock"))
            .unwrap();
        let radio = output
            .lines()
            .find(|line| line.contains("Cambridge Silicon Radio"))
            .unwrap();
        assert_eq!(
            dock.find("Dell dock"),
            radio.find("Cambridge Silicon Radio")
        );
    }

    #[test]
    fn auto_audio_lists_only_sources_tied_to_listed_captures() {
        let devices = inventory();
        let sources = vec![
            audio_source(
                "alsa_tied_one",
                Some(UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                }),
                "Tied One",
            ),
            audio_source("alsa_builtin", None, "Built-in Line In"),
            audio_source(
                "alsa_tied_two",
                Some(UsbId {
                    vendor_id: 0x534d,
                    product_id: 0x2109,
                }),
                "Tied Two",
            ),
        ];
        let selected = select_audio(&devices, false, &sources);
        assert_eq!(
            selected
                .iter()
                .map(|source| source.node_name.as_str())
                .collect::<Vec<_>>(),
            ["alsa_tied_one", "alsa_tied_two"]
        );
        let output = format_devices(&devices, false, &selected);
        assert!(output.contains("Audio (--audio):\n"));
        assert!(output.contains("  0x345f:0x2132  Tied One\n"));
        assert!(output.contains("  0x534d:0x2109  Tied Two\n"));
        assert!(!output.contains("Built-in Line In"));
    }

    #[test]
    fn all_audio_lists_every_source_and_marks_monitor_virtual() {
        let devices = inventory();
        let mut monitor = audio_source(
            "alsa_monitor",
            Some(UsbId {
                vendor_id: 0x345f,
                product_id: 0x2132,
            }),
            "Tied Monitor",
        );
        monitor.is_monitor = true;
        let mut virtual_node = audio_source(
            "alsa_virtual",
            Some(UsbId {
                vendor_id: 0x534d,
                product_id: 0x2109,
            }),
            "Virtual Source",
        );
        virtual_node.is_virtual = true;
        let sources = vec![
            audio_source("alsa_builtin", None, "Built-in Line In"),
            audio_source(
                "alsa_tied_one",
                Some(UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                }),
                "Tied One",
            ),
            monitor,
            virtual_node,
        ];

        let selected = select_audio(&devices, true, &sources);
        assert_eq!(
            selected
                .iter()
                .map(|source| source.node_name.as_str())
                .collect::<Vec<_>>(),
            [
                "alsa_builtin",
                "alsa_monitor",
                "alsa_tied_one",
                "alsa_virtual"
            ]
        );
        let output = format_devices(&devices, true, &selected);
        assert!(output.contains("  node:alsa_builtin  Built-in Line In\n"));
        assert!(output.contains("  node:alsa_virtual  Virtual Source [virtual]\n"));
        assert!(output.contains("  node:alsa_monitor  Tied Monitor [monitor]\n"));
        assert!(output.contains("  node:alsa_virtual  Virtual Source [virtual]\n"));
        assert!(output.contains("  0x345f:0x2132  Tied One\n"));

        let tied_only = select_audio(&devices, false, &sources);
        assert_eq!(
            tied_only
                .iter()
                .map(|source| source.node_name.as_str())
                .collect::<Vec<_>>(),
            ["alsa_tied_one"]
        );
    }

    #[test]
    fn empty_roles_are_reported_explicitly() {
        let output = format_devices(&[], false, &[]);
        assert_eq!(output.matches("  (none detected)\n").count(), 5);
        assert!(!output.contains("Other devices"));
    }
}
