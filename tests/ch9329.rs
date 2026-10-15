#![forbid(unsafe_code)]

mod support;

mod usb_transitions {
    //! Subscribe before reboot so queued events retain brief USB removal/return.

    use crate::support::usb::{TestResult, UsbEndpoint, UsbFixture};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use udev::EventType;
    use waykvmviewer::hardware::ch9329_session::{
        Ch9329Session, ConnectionError, TransactionError,
    };

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum TransitionState {
        WaitingForRemoval,
        WaitingForReturn,
        Returned,
    }

    impl TransitionState {
        fn observe(&mut self, event: EventType) {
            *self = match (*self, event) {
                (Self::WaitingForRemoval, EventType::Remove) => Self::WaitingForReturn,
                (Self::WaitingForReturn, EventType::Add) => Self::Returned,
                (state, _) => state,
            };
        }
    }

    #[derive(Debug)]
    struct EndpointTransition {
        endpoint: UsbEndpoint,
        path: PathBuf,
        state: TransitionState,
    }

    pub struct UsbTransitions {
        socket: udev::MonitorSocket,
        endpoints: Vec<EndpointTransition>,
    }

    impl UsbTransitions {
        pub fn new(fixture: &UsbFixture, endpoints: &[UsbEndpoint]) -> TestResult<Self> {
            if endpoints.is_empty() || endpoints.len() > 2 {
                return Err("USB monitoring requires one or two fixture endpoints".into());
            }
            let socket = udev::MonitorBuilder::new()
                .and_then(|builder| builder.match_subsystem_devtype("usb", "usb_device"))
                .and_then(|builder| builder.listen())
                .map_err(|error| format!("Subscribe to USB transitions before reboot: {error}"))?;
            let endpoints = endpoints
                .iter()
                .map(|endpoint| EndpointTransition {
                    endpoint: *endpoint,
                    path: fixture.usb_path(*endpoint).to_path_buf(),
                    state: TransitionState::WaitingForRemoval,
                })
                .collect();
            Ok(Self { socket, endpoints })
        }

        pub fn wait_for_return(&mut self, timeout: Duration) -> TestResult<()> {
            let deadline = Instant::now() + timeout;
            while Instant::now() < deadline {
                // The approved udev wrapper uses a nonblocking socket. Bound each
                // drain batch so unrelated USB traffic cannot postpone the deadline.
                for event in self.socket.iter().take(256) {
                    if let Some(endpoint) = self
                        .endpoints
                        .iter_mut()
                        .find(|endpoint| endpoint.path == event.syspath())
                    {
                        let before = endpoint.state;
                        endpoint.state.observe(event.event_type());
                        if endpoint.state != before {
                            log::info!("USB {:?}: {:?}", endpoint.endpoint, endpoint.state);
                        }
                    }
                }
                if self
                    .endpoints
                    .iter()
                    .all(|endpoint| endpoint.state == TransitionState::Returned)
                {
                    return Ok(());
                }
                std::thread::sleep(
                    Duration::from_millis(100)
                        .min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            Err(format!(
                "Timed out waiting for USB remove then add: {:?}",
                self.endpoints
            ))
        }

        pub fn reboot_and_wait_for_return(&mut self, session: Ch9329Session) -> TestResult<()> {
            // Exactly one explicit request; reboot consumes the old session.
            match session.reboot() {
                Ok(()) => log::info!("Reboot acceptance ACK received"),
                Err(TransactionError::ConnectionFailed(
                    error @ (ConnectionError::Timeout | ConnectionError::Io(_)),
                )) => {
                    // Firmware can reset before delivering its ACK. USB transitions
                    // and subsequent fresh communication must establish recovery.
                    log::warn!(
                        "Reboot ACK uncertain: {error:?}; checking USB recovery without retrying"
                    );
                }
                Err(error) => return Err(format!("Reboot rejected or invalid reply: {error:?}")),
            }
            self.wait_for_return(Duration::from_secs(30))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn return_requires_removal_before_add_and_ignores_unrelated_events() {
            let mut state = TransitionState::WaitingForRemoval;
            for event in [EventType::Add, EventType::Change, EventType::Bind] {
                state.observe(event);
            }
            assert_eq!(state, TransitionState::WaitingForRemoval);
            state.observe(EventType::Remove);
            assert_eq!(state, TransitionState::WaitingForReturn);
            for event in [EventType::Remove, EventType::Unbind, EventType::Change] {
                state.observe(event);
            }
            assert_eq!(state, TransitionState::WaitingForReturn);
            state.observe(EventType::Add);
            assert_eq!(state, TransitionState::Returned);
        }
    }
}

mod hardware {
    mod interactive {
        use crate::support::connection::{
            check_basic_communication, open_synchronized_host, verify_connection_sequence,
        };
        use crate::support::init_logging;
        use crate::support::usb::{TestResult, UsbEndpoint, UsbFixture};
        use crate::usb_transitions::UsbTransitions;
        use waykvmviewer::hardware::ch9329_protocol::Command;

        #[test]
        #[ignore = "requires both KVM-Go USB ends initially connected to this PC, tty read/write access, and no other controller client; requests HOST-first cable reconnection manually unless hardware-test-usb automates it"]
        fn ch9329_host_unplug_and_replug_restores_communication() {
            verify_connection_sequence(
                &[UsbEndpoint::Target, UsbEndpoint::Host],
                &[UsbEndpoint::Host, UsbEndpoint::Target],
            )
            .expect("HOST-first connection failed");
        }

        #[test]
        #[ignore = "requires both KVM-Go USB ends initially connected to this PC, tty read/write access, and no other controller client; requests TARGET-first cable reconnection manually unless hardware-test-usb automates it"]
        fn ch9329_target_first_connection_restores_communication() {
            verify_connection_sequence(
                &[UsbEndpoint::Target, UsbEndpoint::Host],
                &[UsbEndpoint::Target, UsbEndpoint::Host],
            )
            .expect("TARGET-first connection failed");
        }

        #[test]
        #[ignore = "requires both KVM-Go USB ends initially connected to this PC, tty read/write access, and no other controller client; requests TARGET unplug/replug manually unless hardware-test-usb automates it; reboots HOST while TARGET is disconnected"]
        fn ch9329_reboot_with_target_unplugged_clears_enumeration() {
            init_logging();
            let fixture = UsbFixture::discover().expect("Connect both KVM-Go USB ends");
            let mut session =
                open_synchronized_host(&fixture).expect("Baseline HOST synchronization failed");
            check_basic_communication(&mut session, 1).expect("Baseline communication failed");

            // Keep failures as values so TARGET restoration is always attempted.
            let result = (|| -> TestResult<()> {
                fixture.request_usb_disconnect(UsbEndpoint::Target)?;
                if !fixture.is_present(UsbEndpoint::Host)? {
                    return Err("HOST must remain connected while TARGET is unplugged".into());
                }
                let mut transitions = UsbTransitions::new(&fixture, &[UsbEndpoint::Host])?;
                transitions.reboot_and_wait_for_return(session)?;
                if fixture.is_present(UsbEndpoint::Target)? {
                    return Err("TARGET must remain unplugged through HOST reboot".into());
                }

                let mut session = open_synchronized_host(&fixture)?;
                let reply = session
                    .transact(Command::GetInfo, &[])
                    .map_err(|error| format!("GetInfo after reboot failed: {error:?}"))?;
                if reply.payload[0] != 1 || reply.payload[1] != 0 {
                    return Err(format!(
                        "Expected KVM-Go with TARGET not enumerated after reboot: {reply:?}"
                    ));
                }
                if fixture.is_present(UsbEndpoint::Target)? {
                    return Err(
                        "TARGET was reconnected before status verification completed".into(),
                    );
                }
                fixture.request_usb_connect(UsbEndpoint::Target)?;
                check_basic_communication(&mut session, 1)
            })();
            let restored = fixture.request_usb_connect(UsbEndpoint::Target);
            assert!(
                result.is_ok() && restored.is_ok(),
                "TARGET-unplugged reboot: {result:?}; restore TARGET: {restored:?}"
            );
        }
    }

    mod automatic {
        use crate::support::connection::{check_basic_communication, open_synchronized_host};
        use crate::support::usb::{UsbEndpoint, UsbFixture};
        use crate::support::{
            DEFAULT_TRANSACTION_TIMEOUT, discover_controller, init_logging, open_io, open_session,
        };
        use crate::usb_transitions::UsbTransitions;
        use std::io;
        use std::time::{Duration, Instant};
        use waykvmviewer::hardware::ch9329_io::Ch9329Io;
        use waykvmviewer::hardware::ch9329_protocol::{Command, ReplyParser};

        #[test]
        #[ignore = "requires both KVM-Go USB ends connected to this PC, tty read/write access, and no other controller client"]
        fn ch9329_basic_communication() {
            init_logging();
            let fixture = UsbFixture::discover().expect("Connect both KVM-Go USB ends");
            let mut session =
                open_synchronized_host(&fixture).expect("HOST synchronization failed");
            check_basic_communication(&mut session, 1).expect("Basic communication failed");
        }

        #[test]
        #[ignore = "requires both KVM-Go USB ends connected to this PC, tty read/write access, and no other controller client; sends one firmware reboot and observes both USB endpoints re-enumerate"]
        fn ch9329_reboot_reenumerates_both_ends_and_restores_communication() {
            init_logging();
            let fixture = UsbFixture::discover().expect("Connect both KVM-Go USB ends");
            let mut session =
                open_synchronized_host(&fixture).expect("Baseline HOST synchronization failed");
            check_basic_communication(&mut session, 1).expect("Baseline communication failed");

            let mut transitions =
                UsbTransitions::new(&fixture, &[UsbEndpoint::Host, UsbEndpoint::Target])
                    .expect("Cannot observe reboot USB transitions");
            transitions
                .reboot_and_wait_for_return(session)
                .expect("Reboot did not remove and restore both USB endpoints");
            for endpoint in [UsbEndpoint::Host, UsbEndpoint::Target] {
                assert!(
                    fixture
                        .is_present(endpoint)
                        .expect("USB recovery discovery failed"),
                    "{endpoint:?} is absent after its USB return event"
                );
            }
            let mut session = open_synchronized_host(&fixture)
                .expect("Fresh HOST synchronization after reboot failed");
            check_basic_communication(&mut session, 1).expect("Communication after reboot failed");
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
            let reply = session
                .transact(Command::GetInfo, &[])
                .unwrap_or_else(|error| {
                    panic!(
                        "GetInfo failed on {}: {error:?}. This transaction is not retried",
                        device.devnode.display()
                    );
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

        // Check the USB-string reply independently of session synchronization.
        #[test]
        #[ignore = "requires one KVM-Go HOST connected, tty read/write permission, no other controller client, and an aligned firmware request stream; queries USB serial string without changing settings"]
        fn ch9329_usb_string_barrier_probe() {
            init_logging();
            let device = discover_controller();
            let mut io = open_io(&device);
            // WCH GetUSBString (0A), serial-number selector (02), checksum (0F).
            // Do not construct a session first: 0A must be our first request.
            let request = [0x57, 0xab, 0, 0x0a, 1, 2, 0x0f];
            let deadline = Instant::now() + DEFAULT_TRANSACTION_TIMEOUT;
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
            let deadline = Instant::now() + DEFAULT_TRANSACTION_TIMEOUT;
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
