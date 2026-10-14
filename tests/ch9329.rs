#![forbid(unsafe_code)]

mod hardware {
    mod automatic {
        use std::time::Duration;
        use waykvmviewer::device::Device;
        use waykvmviewer::discovery::discover;
        use waykvmviewer::hardware::Ch9329HidTransport;
        use waykvmviewer::hardware::ch9329_protocol::Command;
        use waykvmviewer::hardware::ch9329_session::Ch9329Session;
        use waykvmviewer::hardware::serial_io::SerialIo;

        fn discover_controller() -> Device {
            let mut candidates = discover().expect("Unable to discover the HOST controller");
            candidates.retain(|device| {
                !Ch9329HidTransport::find(std::slice::from_ref(device)).is_empty()
            });
            assert_eq!(
                candidates.len(),
                1,
                "Expected exactly one KVM-Go HOST controller; connect HOST USB and close other clients. Candidates: {candidates:#?}"
            );
            candidates.pop().unwrap()
        }

        fn open_io(device: &Device) -> SerialIo {
            SerialIo::open(device).unwrap_or_else(|error| {
                panic!("Cannot open {}: {error}. Check tty read/write permission and other controller clients", device.devnode.display());
            })
        }

        fn open_session(device: &Device) -> Ch9329Session {
            Ch9329Session::new(Box::new(open_io(device)), Duration::from_secs(3))
                .expect("Session construction/synchronization failed")
        }

        #[test]
        #[ignore = "requires one KVM-Go HOST USB connected, read/write tty permission, and no other controller client"]
        fn ch9329_get_info() {
            let device = discover_controller();
            let mut session = open_session(&device);
            let reply = session.transact(Command::GetInfo, &[]).unwrap_or_else(|error| {
                panic!("GetInfo failed on {}: {error:?}. Startup synchronization is not implemented; this test does not retry or reset the device", device.devnode.display());
            });
            assert_eq!(
                reply.payload[0], 1,
                "GetInfo board selector is not KVM-Go: {reply:?}"
            );
            println!(
                "{}: GetInfo payload {:02x?}; TARGET enumeration flag {}, keyboard LEDs {:02x}",
                device.devnode.display(),
                reply.payload,
                reply.payload[1],
                reply.payload[2] & 7
            );
            // A second distinct transaction checks that communication continues;
            // neither a reply nor this pass establishes TARGET input delivery.
            session.transact(Command::GetInfo, &[]).expect("Second GetInfo failed; initial reply alone did not establish continued communication");
        }
    }
}
