#![forbid(unsafe_code)]

mod hardware {
    mod automatic {
        use std::io;
        use std::time::{Duration, Instant};
        use waykvmviewer::device::Device;
        use waykvmviewer::discovery::discover;
        use waykvmviewer::hardware::Ch9329HidTransport;
        use waykvmviewer::hardware::ch9329_io::Ch9329Io;
        use waykvmviewer::hardware::ch9329_protocol::{Command, ReplyParser};
        use waykvmviewer::hardware::ch9329_session::Ch9329Session;
        use waykvmviewer::hardware::serial_io::SerialIo;

        fn init_logging() {
            let _ = env_logger::Builder::from_env(
                env_logger::Env::default().default_filter_or("warn,waykvmviewer=info,ch9329=info"),
            )
            .is_test(true)
            .try_init();
        }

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

        fn write_bytes(io: &mut dyn Ch9329Io, bytes: &[u8], deadline: Instant) {
            let mut offset = 0;
            while offset < bytes.len() {
                let count = io
                    .write(&bytes[offset..], deadline)
                    .unwrap_or_else(|error| {
                        panic!("Raw controller write failed for {:02x?}: {error}", bytes);
                    });
                assert!(
                    count > 0 && count <= bytes.len() - offset,
                    "Invalid raw write count: {count}"
                );
                offset += count;
            }
        }

        #[test]
        #[ignore = "requires one KVM-Go HOST USB connected, read/write tty permission, and no other controller client"]
        fn ch9329_get_info() {
            init_logging();
            let device = discover_controller();
            let mut session = open_session(&device);
            let reply = session.transact(Command::GetInfo, &[]).unwrap_or_else(|error| {
                panic!("GetInfo failed on {}: {error:?}. This test does not retry or reset the device", device.devnode.display());
            });
            assert_eq!(
                reply.payload[0], 1,
                "GetInfo board selector is not KVM-Go: {reply:?}"
            );
            log::info!(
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

        // Temporary diagnostic for a portable startup reply-ordering barrier.
        #[test]
        #[ignore = "requires one KVM-Go HOST connected, tty read/write permission, no other controller client, and an aligned firmware request stream; queries USB serial string without changing settings"]
        fn ch9329_usb_string_barrier_probe() {
            init_logging();
            let device = discover_controller();
            let mut io = open_io(&device);
            // WCH GetUSBString (0A), serial-number selector (02), checksum (0F).
            // Do not construct a session first: 0A must be our first request.
            let request = [0x57, 0xab, 0, 0x0a, 1, 2, 0x0f];
            let deadline = Instant::now() + Duration::from_secs(3);
            log::debug!("Barrier probe TX: {request:02x?}");
            write_bytes(&mut io, &request, deadline);
            let mut parser = ReplyParser::default();
            let mut bytes = [0; 64];
            let barrier = loop {
                assert!(
                    Instant::now() < deadline,
                    "Timed out waiting for GetUSBString reply"
                );
                if let Some(reply) = parser.next_reply().expect("Invalid barrier reply address") {
                    log::debug!("Barrier probe frame: {reply:?}");
                    match reply.command {
                        0x81 => {
                            assert_eq!(reply.payload.len(), 8, "Malformed preceding GetInfo");
                            assert!(reply.payload[1] <= 1, "Invalid preceding target flag");
                            log::debug!(
                                "Draining preceding GetInfo; it cannot complete the barrier"
                            );
                            continue;
                        }
                        0x8a => {
                            assert!(reply.payload.len() >= 2, "Malformed USB string reply");
                            assert_eq!(reply.payload[0], 2, "Unexpected USB string selector");
                            let length = usize::from(reply.payload[1]);
                            assert!(length <= 23, "USB string length exceeds WCH protocol bound");
                            assert_eq!(
                                reply.payload.len(),
                                length + 2,
                                "USB string length mismatch"
                            );
                            break reply;
                        }
                        0xca => {
                            assert_eq!(
                                reply.payload,
                                [0xe3],
                                "Expected explicit unsupported-command status E3"
                            );
                            break reply;
                        }
                        _ => panic!("Unexpected frame during GetUSBString probe: {reply:?}"),
                    }
                }
                let count = io
                    .read(&mut bytes, deadline)
                    .expect("No GetUSBString barrier reply within the fixed deadline");
                assert!(
                    count > 0 && count <= bytes.len(),
                    "EOF or invalid barrier read count: {count}"
                );
                log::debug!("Barrier probe RX: {:02x?}", &bytes[..count]);
                parser
                    .append(&bytes[..count])
                    .expect("Barrier receive buffer overflow");
            };
            log::info!("Validated GetUSBString barrier: {barrier:?}");

            // Verify subsequent communication directly on the same stream, without
            // constructing a session or invoking connection recovery.
            let request = [0x57, 0xab, 0, 1, 0, 3];
            let deadline = Instant::now() + Duration::from_secs(3);
            write_bytes(&mut io, &request, deadline);
            loop {
                assert!(
                    Instant::now() < deadline,
                    "Following GetInfo deadline expired"
                );
                if let Some(reply) = parser
                    .next_reply()
                    .expect("Invalid following GetInfo address")
                {
                    assert_eq!(reply.command, 0x81, "Unexpected reply after barrier");
                    assert_eq!(reply.payload.len(), 8, "Malformed following GetInfo");
                    assert_eq!(
                        reply.payload[0], 1,
                        "Following board selector is not KVM-Go"
                    );
                    assert!(reply.payload[1] <= 1, "Invalid following target flag");
                    log::info!("Following GetInfo succeeded: {:02x?}", reply.payload);
                    break;
                }
                let count = io
                    .read(&mut bytes, deadline)
                    .expect("Following GetInfo read failed");
                assert!(
                    count > 0 && count <= bytes.len(),
                    "EOF or invalid GetInfo read count: {count}"
                );
                parser
                    .append(&bytes[..count])
                    .expect("Following GetInfo buffer overflow");
            }
        }

        #[test]
        #[ignore = "requires one KVM-Go HOST USB connected, read/write tty permission, and no other controller client; deliberately leaves an incomplete command to exercise startup synchronization"]
        fn ch9329_open_recovers_after_incomplete_get_info() {
            init_logging();
            let device = discover_controller();
            let mut session = open_session(&device);
            let initial = session
                .transact(Command::GetInfo, &[])
                .expect("Baseline GetInfo must succeed before injecting a partial command");
            assert_eq!(
                initial.payload[0], 1,
                "Baseline board selector is not KVM-Go"
            );
            drop(session);

            {
                let mut io = open_io(&device);
                // The first half of 57 AB 00 01 00 03. The next GetInfo's AB byte
                // will be interpreted as length 171 while this prefix is buffered.
                let prefix = [0x57, 0xab, 0x00];
                let deadline = Instant::now() + Duration::from_secs(1);
                let mut offset = 0;
                while offset < prefix.len() {
                    let count = io
                        .write(&prefix[offset..], deadline)
                        .expect("Failed to write incomplete GetInfo prefix");
                    assert!(
                        count > 0 && count <= prefix.len() - offset,
                        "Invalid partial-prefix write completion: {count}"
                    );
                    offset += count;
                }

                // Allow queued USB writes to progress and drain delayed baseline
                // bytes under one deadline, without interpreting them as an ACK.
                let deadline = Instant::now() + Duration::from_millis(250);
                let mut response = [0; 64];
                loop {
                    match io.read(&mut response, deadline) {
                        Ok(count) => assert!(
                            count > 0 && count <= response.len(),
                            "EOF or invalid read count after partial command: {count}"
                        ),
                        Err(error) if error.kind() == io::ErrorKind::TimedOut => break,
                        Err(error) => panic!("Drain after partial GetInfo failed: {error}"),
                    }
                }
                // Scope exit drops raw I/O before opening a new session.
            }

            // Exactly one normal open and one following query; no test-level
            // retries, reboot, synchronization workaround, or input injection.
            let mut session = open_session(&device);
            let recovered = session.transact(Command::GetInfo, &[])
                .expect("First GetInfo after reopening failed; startup synchronization must recover the stream without a test retry");
            assert_eq!(
                recovered.payload[0], initial.payload[0],
                "Board selector changed after recovery"
            );
            assert_eq!(
                recovered.payload[1], initial.payload[1],
                "TARGET enumeration observation changed after recovery"
            );
        }
    }
}
