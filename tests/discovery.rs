#![forbid(unsafe_code)]

mod hardware {
    mod automatic {
        use waykvmviewer::device::{Subsystem, UsbId};
        use waykvmviewer::discovery::discover;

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
