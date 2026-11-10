//! CH9329 session ownership and ordinary transactions.
//! Connection synchronization and recovery live in the private ch9329_recovery module.

use super::ch9329_io::Ch9329Io;
use super::ch9329_protocol::{Command, ControllerKind, Reply, ReplyParser, encode};
use super::hid_error::{HidConnectionError, HidError};
use std::io;
use std::time::{Duration, Instant};

mod ch9329_recovery;

#[cfg(test)]
pub(super) mod test_support;

/// Default transaction timeout and minimum timeout for initial GetInfo verification.
pub const DEFAULT_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(3);

/// Pause after closing the session following an explicit reboot request. Open device immediately
/// after reboot causes internal lockup
const REBOOT_SETTLE_DELAY: Duration = Duration::from_secs(3);

const PARAMETER_CONFIG_LENGTH: usize = 50;

#[derive(Clone, Copy)]
enum ResetRecovery {
    Allowed,
    Forbidden,
}

/// Owns a freshly opened stream and serializes ordinary commands.
/// Construction synchronizes the stream before returning a session.
/// No device opening, reopening, input retry, or report conversion is performed here.
/// The owned I/O must be Send so the session can move to its hardware worker.
pub struct Ch9329Session {
    io: Box<dyn Ch9329Io + Send>,
    parser: ReplyParser,
    timeout: Duration,
    controller_kind: ControllerKind,
}

impl Ch9329Session {
    /// Starts with KVM-Go recovery commands until GetInfo identifies the controller.
    /// Use new_for_controller when the family is known before communication works.
    pub fn new(io: Box<dyn Ch9329Io + Send>, timeout: Duration) -> Result<Self, HidError> {
        Self::new_for_controller(io, timeout, ControllerKind::KvmGo)
    }

    /// The initial family selects recovery reset even if all GetInfo probes time
    /// out. A successful GetInfo updates the family from the validated identity.
    pub fn new_for_controller(
        io: Box<dyn Ch9329Io + Send>,
        timeout: Duration,
        controller_kind: ControllerKind,
    ) -> Result<Self, HidError> {
        Self::connect(io, timeout, controller_kind, ResetRecovery::Allowed)
    }

    /// Synchronizes with read-only probes and padding, without reset fallback or
    /// persistent configuration writes. Useful for verifying an explicit reset
    /// without allowing another reset to mask its failure.
    pub fn new_without_reset_recovery(
        io: Box<dyn Ch9329Io + Send>,
        timeout: Duration,
        controller_kind: ControllerKind,
    ) -> Result<Self, HidError> {
        Self::connect(io, timeout, controller_kind, ResetRecovery::Forbidden)
    }

    fn connect(
        io: Box<dyn Ch9329Io + Send>,
        timeout: Duration,
        controller_kind: ControllerKind,
        reset_recovery: ResetRecovery,
    ) -> Result<Self, HidError> {
        let mut session = Self::from_open_io(io, timeout)?;
        session.controller_kind = controller_kind;
        session.synchronize(reset_recovery).map_err(|error| {
            log::debug!("Connection setup failed; dropping opened I/O: {error:?}");
            error
        })?;
        log::debug!("Connection synchronization completed; session ready");
        Ok(session)
    }

    fn from_open_io(io: Box<dyn Ch9329Io + Send>, timeout: Duration) -> Result<Self, HidError> {
        if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err(HidError::InvalidRequest(
                "Invalid transaction timeout".into(),
            ));
        }
        Ok(Self {
            io,
            parser: ReplyParser::default(),
            timeout,
            controller_kind: ControllerKind::KvmGo,
        })
    }

    /// Sends one empty-payload reboot request and waits for its acceptance ACK.
    /// Consumes this session, releasing its I/O on both success and failure.
    /// After closing I/O, waits REBOOT_SETTLE_DELAY before returning the result.
    /// Success does not mean USB recovery or boot completion. Firmware can reboot
    /// before replying; timeout or disconnect leaves acceptance uncertain.
    /// Never retry the request automatically. Recovery requires a fresh session.
    pub fn reboot(mut self) -> Result<(), HidError> {
        let command = self.controller_kind.reboot_command();
        let result = self.transact(command, &[]).map(|_| ());
        drop(self);
        log::info!(
            "Explicit reboot session closed; waiting {} ms before returning",
            REBOOT_SETTLE_DELAY.as_millis()
        );
        std::thread::sleep(REBOOT_SETTLE_DELAY);
        result
    }

    /// Genuine CH9329 startup policy. Preserve the current configuration while
    /// selecting operating mode 2; KVM-Go must never receive these queries.
    /// A changed configuration needs reset and a fresh connection before input.
    pub(super) fn with_compatibility_mode(mut self) -> Result<Self, HidError> {
        if self.controller_kind != ControllerKind::Ch9329 {
            return Ok(self);
        }
        let reply = self.transact(Command::GetParameterConfig, &[])?;
        let Some(config) = compatibility_configuration(&reply.payload)? else {
            log::debug!("CH9329 already configured for compatibility operating mode 2");
            return Ok(self);
        };
        log::info!("Configuring CH9329 compatibility operating mode 2");
        self.transact(Command::SetParameterConfig, &config)?;
        // Retire this stream even if reset acceptance is uncertain. The owner
        // reconnects and reads configuration afresh instead of replaying writes.
        self.reboot()?;
        Err(HidError::ConnectionFailed(HidConnectionError::ReopenRequired(
            "CH9329 compatibility mode 2 saved and reset acknowledged; reopen to verify communication".into(),
        )))
    }

    /// Sends one complete command and validates its reply within one time budget.
    /// Success confirms protocol handling, not TARGET input delivery.
    /// InvalidRequest means no I/O occurred and the session remains usable.
    /// Rejected or UnsupportedCommand means the device returned a valid failure
    /// status; fresh commands may still use this connection. Neither is retried here.
    /// ConnectionFailed leaves the stream owned here; the caller must drop this session
    /// and establish a new synchronized stream before submitting fresh commands.
    /// Failed input must not be retried, since its effects may be uncertain.
    /// Use reboot() for reboot requests so the old session is always disposed.
    pub fn transact(&mut self, command: Command, payload: &[u8]) -> Result<Reply, HidError> {
        let deadline = deadline_after(self.timeout).map_err(HidError::ConnectionFailed)?;
        self.transact_until(command, payload, deadline)
    }

    fn transact_until(
        &mut self,
        command: Command,
        payload: &[u8],
        deadline: Instant,
    ) -> Result<Reply, HidError> {
        let expected = match command {
            Command::GetInfo | Command::Reboot | Command::Reset | Command::GetParameterConfig => 0,
            Command::SetParameterConfig => PARAMETER_CONFIG_LENGTH,
            Command::Keyboard => 8,
            Command::AbsoluteMouse => 7,
            Command::RelativeMouse => 5,
            Command::GetUsbString => 1,
        };
        if payload.len() != expected {
            return Err(HidError::InvalidRequest(format!(
                "Invalid payload length: expected {expected}, got {}",
                payload.len()
            )));
        }
        let frame = encode(command, payload)
            .map_err(|error| HidError::InvalidRequest(format!("{error:?}")))?;
        let reply = exchange(
            self.io.as_mut(),
            &mut self.parser,
            command,
            &frame,
            deadline,
        )?;
        validate_reply(command, payload, reply)
    }
}

fn compatibility_configuration(
    payload: &[u8],
) -> Result<Option<[u8; PARAMETER_CONFIG_LENGTH]>, HidError> {
    let mut config: [u8; PARAMETER_CONFIG_LENGTH] = payload.try_into().map_err(|_| {
        HidError::ConnectionFailed(HidConnectionError::Protocol(
            "Malformed CH9329 parameter configuration".into(),
        ))
    })?;
    // Readback can report hardware-selected modes (0x80..), but the write
    // command only documents software mode values 0..3 and serial modes 0..2.
    if !matches!(config[0], 0..=3 | 0x80..=0x83) || !matches!(config[1], 0 | 0x80) {
        return Err(HidError::ConnectionFailed(
            HidConnectionError::IncompatibleDevice(format!(
                "Unsupported CH9329 configuration: operating mode 0x{:02x}, serial mode 0x{:02x}; framed protocol mode 0 is required",
                config[0], config[1]
            )),
        ));
    }
    if matches!(config[0], 2 | 0x82) {
        return Ok(None);
    }
    config[0] = 2;
    config[1] = 0;
    Ok(Some(config))
}

fn deadline_after(timeout: Duration) -> Result<Instant, HidConnectionError> {
    Instant::now()
        .checked_add(timeout)
        .ok_or(HidConnectionError::DeadlineOverflow)
}

fn check_deadline(deadline: Instant) -> Result<(), HidConnectionError> {
    if Instant::now() >= deadline {
        Err(HidConnectionError::Timeout)
    } else {
        Ok(())
    }
}

fn exchange(
    io: &mut dyn Ch9329Io,
    parser: &mut ReplyParser,
    command: Command,
    frame: &[u8],
    deadline: Instant,
) -> Result<Reply, HidError> {
    write_bytes(io, frame, deadline).map_err(HidError::ConnectionFailed)?;
    loop {
        let reply = read_reply(io, parser, deadline).map_err(HidError::ConnectionFailed)?;
        if reply.command == (Command::GetInfo as u8 | 0x80) && command != Command::GetInfo {
            let status = validate_reply(Command::GetInfo, &[], reply)?;
            log::debug!(
                "Skipping GetInfo status while waiting for {command:?}: {:02x?}",
                status.payload
            );
            continue;
        }
        return Ok(reply);
    }
}

fn write_bytes(
    io: &mut dyn Ch9329Io,
    bytes: &[u8],
    deadline: Instant,
) -> Result<(), HidConnectionError> {
    let mut offset = 0;
    while offset < bytes.len() {
        check_deadline(deadline)?;
        let count = io
            .write(&bytes[offset..], deadline)
            .map_err(HidConnectionError::from)?;
        if count == 0 || count > bytes.len() - offset {
            return Err(HidConnectionError::Io(io::Error::new(
                io::ErrorKind::WriteZero,
                "CH9329 I/O returned an invalid write count",
            )));
        }
        offset += count;
    }
    Ok(())
}

fn read_reply(
    io: &mut dyn Ch9329Io,
    parser: &mut ReplyParser,
    deadline: Instant,
) -> Result<Reply, HidConnectionError> {
    loop {
        check_deadline(deadline)?;
        if let Some(reply) = parser
            .next_reply()
            .map_err(|error| HidConnectionError::Protocol(format!("{error:?}")))?
        {
            return Ok(reply);
        }
        let mut bytes = [0; 64];
        let count = io
            .read(&mut bytes, deadline)
            .map_err(HidConnectionError::from)?;
        if count == 0 || count > bytes.len() {
            return Err(HidConnectionError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "CH9329 I/O returned EOF or an invalid read count",
            )));
        }
        parser
            .append(&bytes[..count])
            .map_err(|error| HidConnectionError::Protocol(format!("{error:?}")))?;
    }
}

fn validate_reply(command: Command, request: &[u8], reply: Reply) -> Result<Reply, HidError> {
    let expected = command as u8 | 0x80;
    if reply.command == command as u8 | 0xc0 {
        if reply.payload.len() != 1 {
            return Err(HidError::ConnectionFailed(HidConnectionError::Protocol(
                "Malformed CH9329 reply".into(),
            )));
        }
        return Err(rejection_error(reply.payload[0]));
    }
    if reply.command != expected {
        return Err(HidError::ConnectionFailed(HidConnectionError::Protocol(
            format!(
                "Unexpected reply: expected 0x{expected:02x}, got 0x{:02x}",
                reply.command
            ),
        )));
    }
    if command == Command::GetUsbString {
        if reply.payload.len() < 2
            || reply.payload[0] != request[0]
            || reply.payload[1] > 23
            || reply.payload.len() != usize::from(reply.payload[1]) + 2
        {
            return Err(HidError::ConnectionFailed(HidConnectionError::Protocol(
                "Malformed CH9329 reply".into(),
            )));
        }
        return Ok(reply);
    }
    let length = match command {
        Command::GetInfo => 8,
        Command::GetParameterConfig => PARAMETER_CONFIG_LENGTH,
        _ => 1,
    };
    if reply.payload.len() != length {
        return Err(HidError::ConnectionFailed(HidConnectionError::Protocol(
            "Malformed CH9329 reply".into(),
        )));
    }
    if command == Command::GetInfo {
        if reply.payload[1] > 1 {
            return Err(HidError::ConnectionFailed(HidConnectionError::Protocol(
                "Malformed CH9329 reply".into(),
            )));
        }
    } else if command != Command::GetParameterConfig && reply.payload[0] != 0 {
        return Err(rejection_error(reply.payload[0]));
    }
    Ok(reply)
}

fn rejection_error(status: u8) -> HidError {
    match status {
        0xe3 => HidError::UnsupportedCommand,
        _ => HidError::Rejected { status },
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn compatibility_mode_skips_kvm_go_and_already_configured_genuine_devices() {
        let (session, trace) = session(vec![]);
        let session = session.with_compatibility_mode().unwrap();
        assert!(trace.lock().unwrap().deadlines.is_empty());
        assert_disposed_by_owner(session, &trace);
        for mode in [2, 0x82] {
            for serial_mode in [0, 0x80] {
                let config = parameter_config(mode, serial_mode);
                let (mut session, trace) = test_support::session(vec![
                    write(&[0x57, 0xab, 0, 8, 0, 0x0a]),
                    read(&config_packet(0x88, &config)),
                ]);
                session.controller_kind = ControllerKind::Ch9329;
                let session = session.with_compatibility_mode().unwrap();
                assert!(trace.lock().unwrap().steps.is_empty());
                assert_disposed_by_owner(session, &trace);
            }
        }
    }

    #[test]
    fn compatibility_mode_preserves_all_other_parameter_bytes() {
        for mode in [0, 1, 3, 0x80, 0x81, 0x83] {
            for serial_mode in [0, 0x80] {
                let original = parameter_config(mode, serial_mode);
                let updated = compatibility_configuration(&original).unwrap().unwrap();
                assert_eq!(&updated[..2], &[2, 0]);
                assert_eq!(&updated[2..], &original[2..]);
            }
        }
        for (mode, serial_mode) in [(0x84, 0), (0, 1), (0, 0x81), (2, 2), (2, 0x82)] {
            assert!(matches!(
                compatibility_configuration(&parameter_config(mode, serial_mode)),
                Err(HidError::ConnectionFailed(
                    HidConnectionError::IncompatibleDevice(_)
                ))
            ));
        }
    }

    #[test]
    fn compatibility_mode_writes_once_then_resets_and_requires_reopen() {
        let config = parameter_config(0x80, 0x80);
        let mut updated = config;
        updated[..2].copy_from_slice(&[2, 0]);
        for reset_ack in [true, false] {
            let (mut session, trace) = session(vec![
                write(&[0x57, 0xab, 0, 8, 0, 0x0a]),
                read(&config_packet(0x88, &config)),
                write(&config_packet(9, &updated)),
                read(&[0x57, 0xab, 0, 0x89, 1, 0, 0x8c]),
                write(&[0x57, 0xab, 0, 0x0f, 0, 0x11]),
                if reset_ack {
                    read(&[0x57, 0xab, 0, 0x8f, 1, 0, 0x92])
                } else {
                    Step::Read(Err(io::ErrorKind::TimedOut.into()))
                },
            ]);
            session.controller_kind = ControllerKind::Ch9329;
            let result = session.with_compatibility_mode();
            if reset_ack {
                assert!(matches!(
                    result,
                    Err(HidError::ConnectionFailed(
                        HidConnectionError::ReopenRequired(_)
                    ))
                ));
            } else {
                assert!(matches!(
                    result,
                    Err(HidError::ConnectionFailed(HidConnectionError::Timeout))
                ));
            }
            assert!(trace.lock().unwrap().steps.is_empty());
            assert_eq!(trace.lock().unwrap().closes, 1);
        }
    }

    #[test]
    fn compatibility_mode_failure_never_replays_write_or_resets() {
        let config = parameter_config(0, 0);
        let mut updated = config;
        updated[0] = 2;
        for rejection in [true, false] {
            let (mut session, trace) = session(vec![
                write(&[0x57, 0xab, 0, 8, 0, 0x0a]),
                read(&config_packet(0x88, &config)),
                write(&config_packet(9, &updated)),
                if rejection {
                    read(&[0x57, 0xab, 0, 0xc9, 1, 0xe5, 0xb1])
                } else {
                    Step::Read(Err(io::ErrorKind::TimedOut.into()))
                },
            ]);
            session.controller_kind = ControllerKind::Ch9329;
            let result = session.with_compatibility_mode();
            if rejection {
                assert!(matches!(result, Err(HidError::Rejected { status: 0xe5 })));
            } else {
                assert!(matches!(
                    result,
                    Err(HidError::ConnectionFailed(HidConnectionError::Timeout))
                ));
            }
            assert!(trace.lock().unwrap().steps.is_empty());
            assert_eq!(trace.lock().unwrap().closes, 1);
        }
        let (mut session, trace) = session(vec![
            write(&[0x57, 0xab, 0, 8, 0, 0x0a]),
            read(&config_packet(0x88, &config[..49])),
        ]);
        session.controller_kind = ControllerKind::Ch9329;
        assert!(matches!(
            session.with_compatibility_mode(),
            Err(HidError::ConnectionFailed(HidConnectionError::Protocol(_)))
        ));
        assert!(trace.lock().unwrap().steps.is_empty());
        assert_eq!(trace.lock().unwrap().closes, 1);
    }

    #[test]
    fn invalid_timeout_is_a_construction_error_without_io() {
        for timeout in [Duration::ZERO, Duration::MAX] {
            let trace = Arc::new(Mutex::new(Trace::default()));
            let result = Ch9329Session::new(Box::new(FakeIo(Arc::clone(&trace))), timeout);
            assert!(matches!(result, Err(HidError::InvalidRequest(_))));
            assert!(trace.lock().unwrap().deadlines.is_empty());
            assert_eq!(trace.lock().unwrap().closes, 1);
        }
    }

    #[test]
    fn reboot_disposes_session_after_success_or_failure() {
        // Independent wire vectors verify command selection and reply matching.
        for (kind, request, ack, rejected) in [
            (
                ControllerKind::KvmGo,
                [0x57, 0xab, 0, 0x31, 0, 0x33],
                [0x57, 0xab, 0, 0xb1, 1, 0, 0xb4],
                [0x57, 0xab, 0, 0xf1, 1, 0xe3, 0xd7],
            ),
            (
                ControllerKind::Ch9329,
                [0x57, 0xab, 0, 0x0f, 0, 0x11],
                [0x57, 0xab, 0, 0x8f, 1, 0, 0x92],
                [0x57, 0xab, 0, 0xcf, 1, 0xe3, 0xb5],
            ),
        ] {
            for (reply, success) in [
                (read(&ack), true),
                (Step::Read(Err(io::ErrorKind::TimedOut.into())), false),
                (read(&rejected), false),
            ] {
                let (mut session, trace) = session(vec![write(&request), reply]);
                session.controller_kind = kind;
                assert_eq!(session.reboot().is_ok(), success);
                assert!(trace.lock().unwrap().steps.is_empty());
                assert_eq!(trace.lock().unwrap().closes, 1);
            }
        }
    }

    #[test]
    fn genuine_reset_rejects_kvm_go_reply_and_nonempty_payload() {
        let (mut session, trace) = session(vec![
            write(&[0x57, 0xab, 0, 0x0f, 0, 0x11]),
            read(&[0x57, 0xab, 0, 0xb1, 1, 0, 0xb4]),
        ]);
        assert!(matches!(
            session.transact(Command::Reset, &[0]),
            Err(HidError::InvalidRequest(_))
        ));
        assert!(trace.lock().unwrap().deadlines.is_empty());
        assert!(matches!(
            session.transact(Command::Reset, &[]),
            Err(HidError::ConnectionFailed(HidConnectionError::Protocol(_)))
        ));
        assert!(trace.lock().unwrap().steps.is_empty());
        assert_disposed_by_owner(session, &trace);
    }

    #[test]
    fn partial_transfers_use_one_deadline() {
        let request = [0x57, 0xab, 0, 1, 0, 3];
        let mut steps = vec![Step::Write(request.to_vec(), Ok(2)), write(&request[2..])];
        steps.extend(INFO.iter().map(|byte| read(&[*byte])));
        let (mut session, trace) = session(steps);
        assert_eq!(
            session.transact(Command::GetInfo, &[]).unwrap().payload,
            [1, 1, 0, 6, 0, 0, 0, 0]
        );
        let trace = trace.lock().unwrap();
        assert!(trace.steps.is_empty());
        assert!(
            trace
                .deadlines
                .iter()
                .all(|deadline| *deadline == trace.deadlines[0])
        );
        assert_eq!(trace.closes, 0);
    }

    #[test]
    fn queued_extra_get_info_is_skipped_before_keyboard_ack() {
        let mut replies = INFO.to_vec();
        replies.extend_from_slice(INFO);
        let (mut session, trace) = session(vec![
            write(&[0x57, 0xab, 0, 1, 0, 3]),
            read(&replies),
            write(&keyboard_request()),
            read(ACK),
        ]);
        assert_eq!(
            session.transact(Command::GetInfo, &[]).unwrap().command,
            0x81
        );
        assert_eq!(
            session
                .transact(Command::Keyboard, &[0; 8])
                .unwrap()
                .command,
            0x82
        );
        assert!(trace.lock().unwrap().steps.is_empty());
        assert_disposed_by_owner(session, &trace);
    }

    #[test]
    fn fragmented_and_coalesced_get_info_do_not_complete_other_commands_or_restart_deadline() {
        let cases = &[
            (Command::Keyboard, &[0; 8][..], &keyboard_request()[..], ACK),
            (
                Command::AbsoluteMouse,
                &[2, 0, 0, 0, 0, 0, 0],
                &[0x57, 0xab, 0, 4, 7, 2, 0, 0, 0, 0, 0, 0, 0x0f],
                &[0x57, 0xab, 0, 0x84, 1, 0, 0x87],
            ),
            (
                Command::RelativeMouse,
                &[1, 0, 0, 0, 0],
                &[0x57, 0xab, 0, 5, 5, 1, 0, 0, 0, 0, 0x0d],
                &[0x57, 0xab, 0, 0x85, 1, 0, 0x88],
            ),
        ];
        for &(command, payload, request, ack) in cases {
            let mut combined = INFO.to_vec();
            combined.extend_from_slice(&ack[..3]);
            let (mut session, trace) = session(vec![
                write(request),
                read(&INFO[..4]),
                read(&INFO[4..]),
                read(&combined),
                read(&ack[3..]),
            ]);
            assert_eq!(session.transact(command, payload).unwrap().command, ack[3]);
            let trace = trace.lock().unwrap();
            assert!(trace.steps.is_empty());
            assert!(
                trace
                    .deadlines
                    .iter()
                    .all(|deadline| *deadline == trace.deadlines[0])
            );
        }
    }

    #[test]
    fn get_info_cannot_hide_keyboard_ack_or_other_error_when_waiting_for_absolute_mouse() {
        for unexpected in [ACK, &[0x57, 0xab, 0, 0xc1, 1, 0xe3, 0xa7][..]] {
            let (mut session, trace) = session(vec![
                write(&[0x57, 0xab, 0, 4, 7, 2, 0, 0, 0, 0, 0, 0, 0x0f]),
                read(INFO),
                read(unexpected),
                read(&[0x57, 0xab, 0, 0x84, 1, 0, 0x87]),
            ]);
            assert!(matches!(
                session.transact(Command::AbsoluteMouse, &[2, 0, 0, 0, 0, 0, 0]),
                Err(HidError::ConnectionFailed(HidConnectionError::Protocol(reason)))
                    if reason.contains(&format!("expected 0x84, got 0x{:02x}", unexpected[3]))
            ));
            // The later absolute ACK is never consumed after a mismatched reply.
            assert_eq!(trace.lock().unwrap().steps.len(), 1);
            assert_disposed_by_owner(session, &trace);
        }
    }

    #[test]
    fn malformed_get_info_is_not_silently_skipped() {
        for malformed in [
            &[0x57, 0xab, 0, 0x81, 0, 0x83][..],
            &[0x57, 0xab, 0, 0x81, 8, 1, 2, 0, 6, 0, 0, 0, 0, 0x94][..],
        ] {
            let (mut session, trace) =
                session(vec![write(&keyboard_request()), read(malformed), read(ACK)]);
            assert!(matches!(
                session.transact(Command::Keyboard, &[0; 8]),
                Err(HidError::ConnectionFailed(HidConnectionError::Protocol(_)))
            ));
            assert_eq!(trace.lock().unwrap().steps.len(), 1);
            assert_disposed_by_owner(session, &trace);
        }
    }

    #[test]
    fn get_info_followed_by_timeout_does_not_retry_input_or_count_as_ack() {
        let (mut session, trace) = session(vec![
            write(&keyboard_request()),
            read(INFO),
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
        ]);
        assert!(matches!(
            session.transact(Command::Keyboard, &[0; 8]),
            Err(HidError::ConnectionFailed(HidConnectionError::Timeout))
        ));
        {
            let trace = trace.lock().unwrap();
            assert!(trace.steps.is_empty());
            assert!(
                trace
                    .deadlines
                    .iter()
                    .all(|deadline| *deadline == trace.deadlines[0])
            );
        }
        assert_disposed_by_owner(session, &trace);
    }

    #[test]
    fn repeated_reports_are_sent_without_merging() {
        let request = keyboard_request();
        let (mut session, trace) =
            session(vec![write(&request), read(ACK), write(&request), read(ACK)]);
        session.transact(Command::Keyboard, &[0; 8]).unwrap();
        session.transact(Command::Keyboard, &[0; 8]).unwrap();
        assert!(trace.lock().unwrap().steps.is_empty());
        drop(session);
        assert_eq!(trace.lock().unwrap().closes, 1);
    }

    #[test]
    fn invalid_request_does_not_touch_or_close_stream() {
        // A reboot payload [0] can reset the persistent BLE name; require empty.
        let cases: &[(Command, &[u8], usize)] = &[
            (Command::Keyboard, &[0; 7], 8),
            (Command::Reboot, &[0], 0),
            (Command::GetParameterConfig, &[0], 0),
            (Command::SetParameterConfig, &[0; 49], 50),
        ];
        for &(command, payload, expected_length) in cases {
            let (mut session, trace) = session(vec![write(&keyboard_request()), read(ACK)]);
            assert!(
                matches!(
                    session.transact(command, payload),
                    Err(HidError::InvalidRequest(reason))
                        if reason == format!("Invalid payload length: expected {expected_length}, got {}", payload.len())
                ),
                "{command:?}"
            );
            assert!(trace.lock().unwrap().deadlines.is_empty());
            assert_eq!(trace.lock().unwrap().closes, 0);
            session.transact(Command::Keyboard, &[0; 8]).unwrap();
            assert!(trace.lock().unwrap().steps.is_empty());
        }
    }

    #[test]
    fn owner_disposes_after_partial_reply_timeout_without_reading_late_ack() {
        let (mut session, trace) = session(vec![
            write(&keyboard_request()),
            read(&ACK[..3]),
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
            read(&ACK[3..]),
        ]);
        assert!(matches!(
            session.transact(Command::Keyboard, &[0; 8]),
            Err(HidError::ConnectionFailed(HidConnectionError::Timeout))
        ));
        assert_disposed_by_owner(session, &trace);
        assert_eq!(trace.lock().unwrap().steps.len(), 1);
    }

    #[test]
    fn owner_disposes_after_partial_write_failure_without_neutralization() {
        let request = keyboard_request();
        let (mut session, trace) = session(vec![
            Step::Write(request.clone(), Ok(3)),
            Step::Write(request[3..].to_vec(), Err(io::ErrorKind::BrokenPipe.into())),
        ]);
        assert!(matches!(
            session.transact(Command::Keyboard, &[0; 8]),
            Err(HidError::ConnectionFailed(HidConnectionError::Disconnected))
        ));
        assert_disposed_by_owner(session, &trace);
        assert!(trace.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn expired_deadline_fails_before_any_io() {
        let (mut session, trace) = session(vec![]);
        assert!(matches!(
            session.transact_until(Command::GetInfo, &[], Instant::now()),
            Err(HidError::ConnectionFailed(HidConnectionError::Timeout))
        ));
        assert!(trace.lock().unwrap().deadlines.is_empty());
        assert_disposed_by_owner(session, &trace);
    }

    #[test]
    fn invalid_info_length_or_target_flag_is_connection_failure() {
        let packets: &[&[u8]] = &[
            &[0x57, 0xab, 0, 0x81, 1, 1, 0x85],
            &[0x57, 0xab, 0, 0x81, 8, 1, 2, 0, 6, 0, 0, 0, 0, 0x94],
        ];
        for packet in packets {
            let (mut session, trace) =
                session(vec![write(&[0x57, 0xab, 0, 1, 0, 3]), read(packet)]);
            assert!(matches!(
                session.transact(Command::GetInfo, &[]),
                Err(HidError::ConnectionFailed(HidConnectionError::Protocol(_)))
            ));
            assert_disposed_by_owner(session, &trace);
        }
    }

    #[test]
    fn malformed_replies_are_connection_failures() {
        let cases: &[&[u8]] = &[
            &[0x57, 0xab, 0, 0x82, 0, 0x84],    // Wrong normal length.
            &[0x57, 0xab, 0, 0xc2, 0, 0xc4],    // Wrong error length.
            &[0x57, 0xab, 0, 0x85, 1, 0, 0x88], // Wrong command.
            &[0x57, 0xab, 1, 0x82, 1, 0, 0x86], // Wrong address.
        ];
        for (index, packet) in cases.iter().enumerate() {
            let (mut session, trace) = session(vec![write(&keyboard_request()), read(packet)]);
            let HidError::ConnectionFailed(HidConnectionError::Protocol(reason)) =
                session.transact(Command::Keyboard, &[0; 8]).unwrap_err()
            else {
                panic!("Reply failure must be classified as a protocol failure");
            };
            let expected = [
                "Malformed CH9329 reply",
                "Malformed CH9329 reply",
                "expected 0x82, got 0x85",
                "UnexpectedAddress { address: 1 }",
            ];
            assert!(reason.contains(expected[index]), "{reason}");
            assert_disposed_by_owner(session, &trace);
        }
    }

    #[test]
    fn device_rejections_classify_unsupported_preserve_other_statuses_and_allow_fresh_commands() {
        let cases: &[(&[u8], u8)] = &[
            (&[0x57, 0xab, 0, 0x82, 1, 0xe5, 0x6a], 0xe5), // Negative normal status.
            (&[0x57, 0xab, 0, 0xc2, 1, 0xe5, 0xaa], 0xe5), // Other error status.
            (&[0x57, 0xab, 0, 0x82, 1, 0xe3, 0x68], 0xe3), // Unsupported normal status.
            (&[0x57, 0xab, 0, 0xc2, 1, 0xe3, 0xa8], 0xe3), // Error response.
            (&[0x57, 0xab, 0, 0xc2, 1, 0xee, 0xb3], 0xee), // Unknown status.
        ];
        for &(packet, expected_status) in cases {
            let request = keyboard_request();
            let (mut session, trace) = session(vec![
                write(&request),
                read(&packet[..3]),
                read(&packet[3..]),
                write(&[0x57, 0xab, 0, 1, 0, 3]),
                read(INFO),
            ]);
            let error = session.transact(Command::Keyboard, &[0; 8]).unwrap_err();
            if expected_status == 0xe3 {
                assert!(matches!(error, HidError::UnsupportedCommand));
            } else {
                assert!(
                    matches!(error, HidError::Rejected { status } if status == expected_status)
                );
            }
            assert_eq!(trace.lock().unwrap().closes, 0);
            // The next scripted step is a new GetInfo command, not a keyboard retry.
            assert_eq!(
                session.transact(Command::GetInfo, &[]).unwrap().command,
                0x81
            );
            assert!(trace.lock().unwrap().steps.is_empty());
            assert_disposed_by_owner(session, &trace);
        }
    }

    #[test]
    fn zero_progress_and_read_disconnect_are_connection_failures() {
        let scripts = [
            vec![Step::Write(keyboard_request(), Ok(0))],
            vec![write(&keyboard_request()), read(&[])],
            vec![
                write(&keyboard_request()),
                Step::Read(Err(io::ErrorKind::NotConnected.into())),
            ],
        ];
        for steps in scripts {
            let (mut session, trace) = session(steps);
            assert!(matches!(
                session.transact(Command::Keyboard, &[0; 8]),
                Err(HidError::ConnectionFailed(
                    HidConnectionError::Io(_) | HidConnectionError::Disconnected
                ))
            ));
            assert_disposed_by_owner(session, &trace);
        }
    }
}
