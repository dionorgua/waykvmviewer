#![forbid(unsafe_code)]

mod hardware {
    mod automatic {
        use waykvmviewer::device::Device;
        use waykvmviewer::discovery::discover;
        use waykvmviewer::hardware::{
            Ch9329HidTransport, ExtronScaler, Ms21xxMetadata, V4lCapture,
        };

        fn check_endpoint(device: &Device) {
            let usb = device
                .usb
                .as_ref()
                .expect("supported endpoint should have USB identity");
            assert!(usb.syspath.is_dir());
            assert!(!device.devnode.as_os_str().is_empty());
            println!(
                "{:?} candidate {}: {:04x}:{:04x} at {} (discovery only)",
                device.subsystem,
                device.devnode.display(),
                usb.id.vendor_id,
                usb.id.product_id,
                usb.syspath.display(),
            );
        }

        #[test]
        #[ignore = "requires exactly one supported HID HOST (KVM-Go or USB-to-serial adapter 1a86:55d3/1a86:7523) and TARGET (KVM-Go or CH9329 1a86:e129/1a86:e329) connected to this PC; reads udev/sysfs only"]
        fn discovers_hid_loopback_endpoints() {
            let devices = discover().expect("Device enumeration failed");
            let hosts = Ch9329HidTransport::find(&devices);
            let [host] = hosts.as_slice() else {
                panic!("Expected exactly one supported HOST tty. Candidates: {hosts:#?}");
            };
            check_endpoint(host);
            let targets = Ch9329HidTransport::find_target_inputs(&devices);
            let target = targets.first().unwrap_or_else(|| {
                panic!("No supported TARGET input endpoints. Inventory: {devices:#?}")
            });
            assert_ne!(host.usb_syspath(), target.usb_syspath());
            for endpoint in &targets {
                assert_eq!(
                    endpoint.usb_syspath(),
                    target.usb_syspath(),
                    "Ambiguous TARGET USB devices: {targets:#?}"
                );
                check_endpoint(endpoint);
            }
        }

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
            check_endpoint(scaler);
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
            let speed = capture.usb_link_speed_kbps().unwrap_or_else(|| {
                panic!(
                    "No USB link speed reported for {} at {}",
                    capture.devnode.display(),
                    capture.usb_syspath().unwrap().display()
                )
            });
            let raw = std::fs::read_to_string(capture.usb_syspath().unwrap().join("speed"))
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
        #[ignore = "requires exactly one supported HOST serial controller, video capture, and capture metadata endpoint; reads udev/sysfs only; TARGET USB is not required"]
        fn discovers_viewer_endpoints() {
            let devices = discover().expect("Device enumeration failed");
            let expected = [
                ("video capture", V4lCapture::find(&devices)),
                ("capture metadata", Ms21xxMetadata::find(&devices)),
                ("HOST serial controller", Ch9329HidTransport::find(&devices)),
            ];

            for (name, candidates) in expected {
                let [endpoint] = candidates.as_slice() else {
                    panic!(
                        "Expected exactly one supported {name} endpoint. \
                         Candidates: {candidates:#?}. Inventory: {devices:#?}"
                    );
                };
                check_endpoint(endpoint);
            }
        }
    }
}
