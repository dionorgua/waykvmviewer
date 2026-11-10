#![forbid(unsafe_code)]

mod hardware {
    mod automatic {
        use waykvmviewer::device::{Subsystem, UsbId};
        use waykvmviewer::discovery::discover;
        use waykvmviewer::hardware::{ExtronScaler, V4lCapture};

        #[test]
        #[ignore = "requires one DSC 301 HD front USB control connection; reads udev/sysfs only"]
        fn discovers_extron_scaler_control_port() {
            let devices = discover().expect("Device enumeration failed");
            let scalers = ExtronScaler::find(&devices);
            let [scaler] = scalers.as_slice() else {
                panic!(
                    "Expected one Extron scaler control-port candidate. Connect DSC 301 HD \
                     front USB. Inventory: {devices:#?}"
                );
            };
            assert!(scaler.usb_syspath.is_dir());
            assert!(!scaler.devnode.as_os_str().is_empty());
            println!(
                "Extron candidate {}: {:04x}:{:04x} at {} (no serial commands sent)",
                scaler.devnode.display(),
                scaler.usb_id.vendor_id,
                scaler.usb_id.product_id,
                scaler.usb_syspath.display(),
            );
        }

        #[test]
        #[ignore = "requires one KVM-Go HOST USB connection; reads discovery and sysfs metadata only"]
        fn discovers_capture_usb_link_speed() {
            let devices = discover().expect("Device enumeration failed");
            let captures = V4lCapture::find(&devices);
            let [capture] = captures.as_slice() else {
                panic!(
                    "Expected one KVM-Go UVC capture endpoint. Connect HOST USB. Inventory: {devices:#?}"
                );
            };
            let speed = capture.usb_link_speed_kbps.unwrap_or_else(|| {
                panic!(
                    "No USB link speed reported for {} at {}",
                    capture.devnode.display(),
                    capture.usb_syspath.display()
                )
            });
            let raw = std::fs::read_to_string(capture.usb_syspath.join("speed"))
                .expect("Cannot read capture USB-device speed attribute");
            let expected = raw
                .trim()
                .parse::<f64>()
                .expect("Kernel USB speed is not a decimal Mbit/s value")
                * 1000.0;
            assert!(
                speed > 0 && (f64::from(speed) - expected).abs() < 0.5,
                "Discovered {speed} kbit/s differs from sysfs speed {raw:?} Mbit/s"
            );
            println!(
                "Capture {}: USB link speed {speed} kbit/s",
                capture.devnode.display()
            );
        }

        #[test]
        #[ignore = "requires KVM-Go with HOST and TARGET USB connected to this machine"]
        fn discovers_kvm_go_endpoints() {
            let devices = discover().expect("Device enumeration failed");
            let capture_id = UsbId {
                vendor_id: 0x345f,
                product_id: 0x2132,
            };
            let host_id = UsbId {
                vendor_id: 0x1a86,
                product_id: 0xfe0c,
            };
            let target_id = UsbId {
                vendor_id: 0x1a86,
                product_id: 0xfe00,
            };
            let expected = [
                ("video capture", Subsystem::Video4Linux, capture_id),
                ("capture metadata", Subsystem::Hidraw, capture_id),
                ("HOST serial controller", Subsystem::Tty, host_id),
                ("TARGET input", Subsystem::Input, target_id),
            ];

            let mut missing = Vec::new();
            for (name, subsystem, usb_id) in expected {
                let found = devices.iter().any(|device| {
                    device.subsystem == subsystem
                        && device.usb_id == usb_id
                        && !device.devnode.as_os_str().is_empty()
                        && device.usb_syspath.is_dir()
                });
                if !found {
                    missing.push(name);
                }
            }

            assert!(
                missing.is_empty(),
                "Missing KVM-Go endpoints: {missing:?}. \
                 Connect HOST and TARGET USB to this machine. Inventory: {devices:#?}"
            );
        }
    }
}
