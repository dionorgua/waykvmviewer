#![forbid(unsafe_code)]

mod support;

#[path = "support/setup.rs"]
mod setup;

mod usb_transitions {
    //! Subscribe before reboot so queued events retain brief USB removal/return.

    use crate::support::usb::{TestResult, UsbEndpoint, UsbFixture};
    use std::path::PathBuf;
    use std::time::{Duration, Instant};
    use udev::EventType;
    use waykvmviewer::hardware::ch9329_session::Ch9329Session;
    use waykvmviewer::hardware::hid_error::{HidConnectionError, HidError};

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
            reboot_once(session)?;
            self.wait_for_return(Duration::from_secs(30))
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    pub enum RebootAcceptance {
        Acknowledged,
        Uncertain,
    }

    pub fn reboot_once(session: Ch9329Session) -> TestResult<RebootAcceptance> {
        // Exactly one explicit request; reboot consumes the old session.
        classify_reboot_result(session.reboot())
    }

    fn classify_reboot_result(result: Result<(), HidError>) -> TestResult<RebootAcceptance> {
        match result {
            Ok(()) => {
                log::info!("Reboot acceptance ACK received");
                Ok(RebootAcceptance::Acknowledged)
            }
            Err(HidError::ConnectionFailed(
                error @ (HidConnectionError::Timeout
                | HidConnectionError::Disconnected
                | HidConnectionError::Io(_)),
            )) => {
                log::warn!(
                    "Reboot ACK uncertain: {error:?}; verify communication and input without retrying reset"
                );
                Ok(RebootAcceptance::Uncertain)
            }
            Err(error) => Err(format!("Reboot rejected or invalid reply: {error:?}")),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn reboot_result_preserves_uncertainty_and_rejects_fatal_errors() {
            assert_eq!(
                classify_reboot_result(Ok(())).unwrap(),
                RebootAcceptance::Acknowledged
            );
            for error in [
                HidConnectionError::Timeout,
                HidConnectionError::Disconnected,
                HidConnectionError::Io(std::io::Error::from(std::io::ErrorKind::BrokenPipe)),
            ] {
                assert_eq!(
                    classify_reboot_result(Err(HidError::ConnectionFailed(error))).unwrap(),
                    RebootAcceptance::Uncertain
                );
            }
            for error in [
                HidError::Rejected { status: 0xe5 },
                HidError::UnsupportedCommand,
                HidError::ConnectionFailed(HidConnectionError::Protocol("bad reply".into())),
            ] {
                assert!(classify_reboot_result(Err(error)).is_err());
            }
        }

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
        use crate::setup::{open_host_for_setup, open_host_without_reset_recovery};
        use crate::support::connection::{check_basic_communication, verify_connection_sequence};
        use crate::support::usb::{TestResult, UsbEndpoint, UsbFixture};
        use crate::support::{discover_controller, init_logging};
        use crate::usb_transitions::UsbTransitions;
        use waykvmviewer::hardware::Ch9329HidTransport;
        use waykvmviewer::hardware::ch9329_protocol::{Command, ControllerKind};

        #[test]
        #[ignore = "requires both KVM-Go USB ends initially connected to this PC, tty and TARGET input-node access, and no competing clients; requests HOST-first reconnection manually unless automated; explicitly skips the TARGET-powered genuine CH9329 fixture"]
        fn ch9329_host_unplug_and_replug_restores_communication() {
            let device = discover_controller();
            if Ch9329HidTransport::controller_kind(device.usb_id().unwrap())
                == Some(ControllerKind::Ch9329)
            {
                eprintln!(
                    "[SKIP] ch9329_host_unplug_and_replug_restores_communication: \
                     this genuine CH9329 fixture is powered only by TARGET USB. \
                     HOST-first reconnection requires UART communication while TARGET USB \
                     is off, leaving the chip unpowered. No USB ports were switched."
                );
                return;
            }
            verify_connection_sequence(
                &[UsbEndpoint::Target, UsbEndpoint::Host],
                &[UsbEndpoint::Host, UsbEndpoint::Target],
            )
            .expect("HOST-first connection failed");
        }

        #[test]
        #[ignore = "requires both KVM-Go USB ends initially connected to this PC, tty and TARGET input-node access, and no other controller/input-grabbing client; requests TARGET-first cable reconnection manually unless hardware-test-usb automates it"]
        fn ch9329_target_first_connection_restores_communication() {
            verify_connection_sequence(
                &[UsbEndpoint::Target, UsbEndpoint::Host],
                &[UsbEndpoint::Target, UsbEndpoint::Host],
            )
            .expect("TARGET-first connection failed");
        }

        #[test]
        #[ignore = "requires independently powered genuine CH9329 (e.g. external OTG power), HOST adapter and TARGET USB initially on this PC, tty/TARGET input access, and no competing clients; disconnects/reconnects TARGET manually unless automated, checks enumeration on the same serial session, then keyboard delivery; explicitly skips KVM-Go"]
        fn ch9329_target_unplug_and_replug_changes_enumeration() {
            let device = discover_controller();
            if Ch9329HidTransport::controller_kind(device.usb_id().unwrap())
                != Some(ControllerKind::Ch9329)
            {
                eprintln!(
                    "[SKIP] ch9329_target_unplug_and_replug_changes_enumeration: \
                     this normal test requires genuine CH9329. For KVM-Go use \
                     known_firmware_bugs::interactive::ch9329_target_unplug_and_replug_changes_enumeration. \
                     No USB ports were switched."
                );
                return;
            }
            verify_connection_sequence(&[UsbEndpoint::Target], &[UsbEndpoint::Target])
                .expect("TARGET presence check failed; CH9329 must remain independently powered while TARGET USB is off");
        }

        #[test]
        #[ignore = "requires both KVM-Go USB ends initially connected to this PC, tty and TARGET input-node access, and no competing clients; requests TARGET unplug/replug manually unless automated; reboots HOST while TARGET is disconnected; explicitly skips genuine CH9329"]
        fn ch9329_reboot_with_target_unplugged_clears_enumeration() {
            init_logging();
            let device = discover_controller();
            if Ch9329HidTransport::controller_kind(device.usb_id().unwrap())
                == Some(ControllerKind::Ch9329)
            {
                eprintln!(
                    "[SKIP] ch9329_reboot_with_target_unplugged_clears_enumeration: \
                     this test requires KVM-Go reset behavior and HOST USB re-enumeration. \
                     A genuine CH9329 reset does not re-enumerate its independent serial adapter. \
                     Use ch9329_target_unplug_and_replug_changes_enumeration to check \
                     TARGET presence without reset. No reset was sent or USB ports switched."
                );
                return;
            }
            let fixture = UsbFixture::discover().expect("Connect both KVM-Go USB ends");
            // Baseline recovery precedes the cable changes and reboot assertions.
            let mut session =
                open_host_for_setup(&fixture).expect("Baseline HOST synchronization failed");
            check_basic_communication(&mut session, &fixture)
                .expect("Baseline communication failed");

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

                // Preserve the result of the explicit reboot: a second reset
                // must not change the enumeration state being checked.
                let mut session = open_host_without_reset_recovery(&fixture)?;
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
                check_basic_communication(&mut session, &fixture)
            })();
            let restored = fixture.request_usb_connect(UsbEndpoint::Target);
            assert!(
                result.is_ok() && restored.is_ok(),
                "TARGET-unplugged reboot: {result:?}; restore TARGET: {restored:?}"
            );
        }
    }

    mod automatic {
        mod hid_manager;

        use crate::setup::{open_host_for_setup, open_host_without_reset_recovery};
        use crate::support::connection::{
            check_basic_communication, check_controller_identity, check_keyboard_delivery,
            check_target_enumerated,
        };
        use crate::support::target_hid::{GrabbedTarget, InputRole};
        use crate::support::usb::{TestResult, UsbEndpoint, UsbFixture};
        use crate::support::{
            DEFAULT_TRANSACTION_TIMEOUT, discover_controller, init_logging, open_io, open_session,
        };
        use crate::usb_transitions::{UsbTransitions, reboot_once};
        use evdev::KeyCode;
        use std::io;
        use std::time::{Duration, Instant};
        use waykvmviewer::hardware::Ch9329HidTransport;
        use waykvmviewer::hardware::ch9329_io::Ch9329Io;
        use waykvmviewer::hardware::ch9329_protocol::{Command, ControllerKind, ReplyParser};
        use waykvmviewer::hardware::ch9329_session::Ch9329Session;
        use waykvmviewer::hardware::hid_error::HidError;
        fn send_report(
            session: &mut Option<Ch9329Session>,
            command: Command,
            report: &[u8],
        ) -> TestResult<()> {
            let result = session
                .as_mut()
                .ok_or("HOST session is unavailable")?
                .transact(command, report);
            if matches!(&result, Err(HidError::ConnectionFailed(_))) {
                // The test owns disposal. Never append cleanup to a poisoned stream.
                session.take();
            }
            result
                .map(|_| ())
                .map_err(|error| format!("{command:?} command failed: {error:?}"))
        }

        fn open_loopback() -> (GrabbedTarget, Option<Ch9329Session>) {
            init_logging();
            let fixture = UsbFixture::discover().expect("Connect supported HOST and TARGET USB");
            // Serial setup may reboot both ends. Acquire current TARGET nodes
            // afterward, before any input reports are sent.
            let mut opened = open_host_for_setup(&fixture).expect("HOST synchronization failed");
            check_target_enumerated(&mut opened, fixture.controller_kind())
                .expect("Baseline communication failed");
            let target = GrabbedTarget::discover_and_grab(&fixture)
                .expect("TARGET input discovery or exclusive grab failed");
            (target, Some(opened))
        }

        #[test]
        #[ignore = "requires one supported HOST controller and TARGET USB connected to this PC, TARGET input-node and HOST tty access, and no other controller/input-grabbing clients; grabs TARGET nodes and sends keyboard A press/release"]
        fn ch9329_keyboard_press_and_release_reach_target() {
            let (mut target, mut session) = open_loopback();
            let result = check_keyboard_delivery(
                session.as_mut().expect("Fresh HOST session is present"),
                &mut target,
            );
            drop(session);
            drop(target);
            result.expect("Keyboard delivery failed");
        }

        // Mouse-specific convenience methods are only needed by these loopback tests.
        impl GrabbedTarget {
            fn check_mouse_buttons_released(&self) -> TestResult<()> {
                let buttons = [KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE];
                self.check_released(InputRole::AbsoluteMouse, &buttons)?;
                self.check_released(InputRole::RelativeMouse, &buttons)
            }

            /// Motion is the summed Linux REL_X, REL_Y, and REL_WHEEL values.
            fn expect_relative_mouse(
                &mut self,
                motion: [i64; 3],
                buttons: &[(KeyCode, i32)],
            ) -> TestResult<()> {
                self.expect_input(InputRole::RelativeMouse, buttons, motion, None)
            }

            /// Coordinates are CH9329 units, checked against the advertised TARGET range.
            fn expect_absolute_mouse(
                &mut self,
                position: [u16; 2],
                wheel: i64,
                buttons: &[(KeyCode, i32)],
            ) -> TestResult<()> {
                self.expect_input(
                    InputRole::AbsoluteMouse,
                    buttons,
                    [0, 0, wheel],
                    Some(position),
                )
            }
        }

        fn release_mice(
            session: &mut Option<Ch9329Session>,
            target: &mut GrabbedTarget,
            absolute_neutral: &[u8; 7],
        ) -> TestResult<()> {
            // Attempt both releases even if one report is rejected. Connection
            // failure removes the session, preventing any further writes to it.
            let relative = send_report(session, Command::RelativeMouse, &[1, 0, 0, 0, 0]);
            let absolute = send_report(session, Command::AbsoluteMouse, absolute_neutral);
            let observed = target
                .drain_events()
                .and_then(|()| target.check_mouse_buttons_released());
            if relative.is_ok() && absolute.is_ok() && observed.is_ok() {
                Ok(())
            } else {
                Err(format!(
                    "Mouse release: relative={relative:?}; absolute={absolute:?}; TARGET state={observed:?}"
                ))
            }
        }

        fn verify_mouse_delivery(command: Command) {
            let (mut target, mut session) = open_loopback();
            let mut absolute_neutral = [2, 0, 0, 0, 0, 0, 0];
            let result = (|| -> TestResult<()> {
                release_mice(&mut session, &mut target, &absolute_neutral)?;
                match command {
                    Command::AbsoluteMouse => {
                        // Independent literal CH9329 payloads, not a test-side encoder.
                        for (report, position) in [
                            ([2, 0, 0xff, 0x0f, 0, 0, 0], [4095, 0]),
                            ([2, 0, 0, 0, 0xff, 0x0f, 0], [0, 4095]),
                            ([2, 0, 0, 8, 0, 8, 0], [2048, 2048]),
                        ] {
                            absolute_neutral = report;
                            send_report(&mut session, command, &report)?;
                            target.expect_absolute_mouse(position, 0, &[])?;
                        }
                        // Right button plus -2 wheel at (1024, 3072).
                        absolute_neutral = [2, 0, 0, 4, 0, 12, 0];
                        send_report(&mut session, command, &[2, 2, 0, 4, 0, 12, 0xfe])?;
                        target.expect_absolute_mouse(
                            [1024, 3072],
                            -2,
                            &[(KeyCode::BTN_RIGHT, 1)],
                        )?;
                        send_report(&mut session, command, &absolute_neutral)?;
                        target.expect_absolute_mouse([1024, 3072], 0, &[(KeyCode::BTN_RIGHT, 0)])
                    }
                    Command::RelativeMouse => {
                        send_report(&mut session, command, &[1, 1, 0, 0, 0])?;
                        target.expect_relative_mouse([0; 3], &[(KeyCode::BTN_LEFT, 1)])?;
                        // Signed dx/dy/wheel, with the left button held throughout.
                        send_report(&mut session, command, &[1, 1, 40, 0xe2, 2])?;
                        target.expect_relative_mouse([40, -30, 2], &[])?;
                        send_report(&mut session, command, &[1, 1, 0xf1, 25, 0xff])?;
                        target.expect_relative_mouse([-15, 25, -1], &[])?;
                        send_report(&mut session, command, &[1, 0, 0, 0, 0])?;
                        target.expect_relative_mouse([0; 3], &[(KeyCode::BTN_LEFT, 0)])
                    }
                    _ => unreachable!("Mouse delivery requires a mouse command"),
                }
            })();
            // Keep the last requested absolute position while releasing buttons.
            let cleanup = release_mice(&mut session, &mut target, &absolute_neutral);
            drop(session);
            drop(target);
            assert!(
                result.is_ok() && cleanup.is_ok(),
                "{command:?} delivery: {result:?}; mouse cleanup: {cleanup:?}"
            );
        }

        #[test]
        #[ignore = "requires one supported HOST controller and TARGET USB connected to this PC, TARGET input-node and HOST tty access, and no other controller/input-grabbing clients; grabs TARGET nodes and sends absolute mouse position, wheel, and button reports"]
        fn ch9329_absolute_mouse_reaches_target() {
            verify_mouse_delivery(Command::AbsoluteMouse);
        }

        #[test]
        #[ignore = "requires one supported HOST controller and TARGET USB connected to this PC, TARGET input-node and HOST tty access, and no other controller/input-grabbing clients; grabs TARGET nodes and sends relative mouse movement, wheel, and button reports"]
        fn ch9329_relative_mouse_reaches_target() {
            verify_mouse_delivery(Command::RelativeMouse);
        }

        #[test]
        #[ignore = "requires both KVM-Go USB ends connected to this PC and access to TARGET event nodes; briefly grabs keyboard and both mouse interfaces, without sending input; close other input-grabbing clients"]
        fn ch9329_target_input_can_be_exclusively_grabbed() {
            init_logging();
            let fixture = UsbFixture::discover().expect("Connect both KVM-Go USB ends");
            let mut target = GrabbedTarget::discover_and_grab(&fixture)
                .expect("TARGET input discovery or exclusive grab failed");
            log::info!(
                "Exclusively grabbed {} TARGET event nodes",
                target.node_count()
            );
            let events = target
                .read_events(Instant::now() + Duration::from_millis(100))
                .expect("Bounded TARGET event read failed");
            for observation in events {
                log::debug!("TARGET node {}: {:?}", observation.node, observation.event);
            }
            drop(target);
            // Reacquiring every node verifies that dropping the owner releases grabs.
            GrabbedTarget::discover_and_grab(&fixture)
                .expect("Cannot reacquire TARGET input after dropping its previous owner");
        }

        #[test]
        #[ignore = "requires one supported HOST controller and TARGET USB connected to this PC, tty and TARGET input-node access, and no other controller/input-grabbing client; verifies keyboard delivery"]
        fn ch9329_basic_communication() {
            init_logging();
            let fixture = UsbFixture::discover().expect("Connect supported HOST and TARGET USB");
            let mut session = open_host_for_setup(&fixture).expect("HOST synchronization failed");
            check_basic_communication(&mut session, &fixture).expect("Basic communication failed");
        }

        #[test]
        #[ignore = "requires one supported HOST and TARGET USB connected to this PC, tty and TARGET input-node access, and no competing clients; sends one explicit reset, checks KVM-Go USB re-enumeration or CH9329 fresh communication, and verifies keyboard delivery"]
        fn ch9329_reboot_restores_communication_and_input() {
            init_logging();
            let fixture = UsbFixture::discover().expect("Connect supported HOST and TARGET USB");
            let kind = fixture.controller_kind();
            // Allow recovery only before the explicit reboot being tested.
            let mut session =
                open_host_for_setup(&fixture).expect("Baseline HOST synchronization failed");
            check_basic_communication(&mut session, &fixture)
                .expect("Baseline communication failed");

            // Subscribe before reset to retain KVM-Go's brief USB transitions.
            // A genuine CH9329's independent HOST serial adapter need not re-enumerate.
            let mut transitions = match kind {
                ControllerKind::KvmGo => Some(
                    UsbTransitions::new(&fixture, &[UsbEndpoint::Host, UsbEndpoint::Target])
                        .expect("Cannot observe reboot USB transitions"),
                ),
                ControllerKind::Ch9329 => None,
            };
            let acceptance = reboot_once(session).expect("Reboot request failed");
            if let Some(transitions) = transitions.as_mut() {
                transitions
                    .wait_for_return(Duration::from_secs(30))
                    .expect("KVM-Go reboot did not remove and restore both USB endpoints");
                for endpoint in [UsbEndpoint::Host, UsbEndpoint::Target] {
                    assert!(
                        fixture
                            .is_present(endpoint)
                            .expect("USB recovery discovery failed"),
                        "{endpoint:?} is absent after its USB return event"
                    );
                }
            }

            // No automatic reset fallback or mode writes may mask a failed reboot.
            let mut session = open_host_without_reset_recovery(&fixture)
                .expect("Fresh synchronization after reboot failed; further resets are disabled");
            // This rediscovers/regrabs current TARGET nodes before injecting input.
            check_basic_communication(&mut session, &fixture)
                .expect("Communication or keyboard delivery after reboot failed");
            log::info!(
                "{kind:?}: fresh communication and keyboard delivery passed; reset acceptance: {acceptance:?}"
            );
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
        #[ignore = "requires one supported HOST controller configured at 115200 baud for KVM-Go or 9600 for CH9329 via USB-to-serial, read/write tty permission, and no other controller client; sends read-only queries"]
        fn ch9329_get_info() {
            init_logging();
            let device = discover_controller();
            let kind = Ch9329HidTransport::controller_kind(device.usb_id().unwrap())
                .expect("Unsupported HOST controller");
            let mut session = open_session(&device);
            let reply = session
                .transact(Command::GetInfo, &[])
                .unwrap_or_else(|error| {
                    panic!(
                        "GetInfo failed on {}: {error:?}. This transaction is not retried",
                        device.devnode.display()
                    );
                });
            check_controller_identity(reply.payload[0], kind)
                .expect("Unexpected controller identity");
            log::info!(
                "{}: GetInfo payload {:02x?}; TARGET enumeration flag {}, keyboard LEDs {:02x}",
                device.devnode.display(),
                reply.payload,
                reply.payload[1],
                reply.payload[2] & 7
            );
            // A second distinct transaction checks that communication continues;
            // neither a reply nor this pass establishes TARGET input delivery.
            let second = session.transact(Command::GetInfo, &[]).expect("Second GetInfo failed; initial reply alone did not establish continued communication");
            check_controller_identity(second.payload[0], kind)
                .expect("Unexpected controller identity");
            assert_eq!(
                second.payload[0], reply.payload[0],
                "Controller identity changed between GetInfo queries"
            );
        }

        // Check the USB-string reply independently of session synchronization.
        #[test]
        #[ignore = "requires one supported HOST controller configured at 115200 baud for KVM-Go or 9600 for CH9329 via USB-to-serial, tty read/write permission, no other controller client, and an aligned request stream; queries USB serial string without changing settings"]
        fn ch9329_usb_string_barrier_probe() {
            init_logging();
            let device = discover_controller();
            let kind = Ch9329HidTransport::controller_kind(device.usb_id().unwrap())
                .expect("Unsupported HOST controller");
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
                    check_controller_identity(reply.payload[0], kind)
                        .expect("Unexpected controller identity");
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
