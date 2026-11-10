//! Startup alignment and bounded firmware stream recovery.

use super::{
    Ch9329Session, Command, DEFAULT_TRANSACTION_TIMEOUT, HidConnectionError, HidError, ReplyParser,
    ResetRecovery, deadline_after, encode, read_reply, validate_reply, write_bytes,
};
use crate::hardware::ch9329_protocol::ControllerIdentity;
use std::io;
use std::time::{Duration, Instant};

/// Per-operation budget for USB-string barriers and stream recovery steps.
const RECOVERY_TIMEOUT: Duration = Duration::from_millis(1000);

/// Idle timeout per read while draining startup and trailing barrier replies.
const DRAIN_READ_TIMEOUT: Duration = Duration::from_millis(100);

/// Added while investigating genuine CH9329 stream lockups: a gap might let
/// an inter-byte packet timeout discard the prefix before the reset frame.
/// The 100 ms value is a diagnostic experiment, not a verified recovery fix or
/// protocol requirement. Queued USB-serial writes do not guarantee UART idle time.
const RESET_PREFIX_DELAY: Duration = Duration::from_millis(100);

enum PrefixOutcome {
    Aligned,
    Exhausted,
}

/// Startup probes can recover alignment failures without replaying input.
enum ProbeOutcome {
    Aligned,
    NeedsRecovery(HidConnectionError),
}

impl Ch9329Session {
    pub(super) fn synchronize(&mut self, reset_recovery: ResetRecovery) -> Result<(), HidError> {
        self.drain_input()?;
        // A distinct reply aligns the stream before requesting GetInfo, whose
        // response otherwise looks identical to the unsolicited startup packet.
        match probe_outcome(self.query_usb_string_barrier())? {
            ProbeOutcome::Aligned => return self.query_identity(self.connection_timeout()),
            ProbeOutcome::NeedsRecovery(error) => {
                log::warn!(
                    "Initial USB-string barrier failed: {error:?}. Starting stream recovery."
                );
                self.parser = ReplyParser::default();
            }
        }

        self.pad_stream()?;
        if let ProbeOutcome::Aligned = self.probe_command(Command::GetInfo, 0)? {
            return self.query_usb_string_barrier();
        }
        self.recover_with_prefixes(reset_recovery)
    }

    fn drain_input(&mut self) -> Result<(), HidError> {
        const MAX_READ_ATTEMPTS: usize = 64;
        let mut bytes = [0; 64];
        let mut discarded = 0;
        self.parser = ReplyParser::default();

        log::debug!(
            "Input drain: {} ms timeout per read",
            DRAIN_READ_TIMEOUT.as_millis()
        );
        for _ in 0..MAX_READ_ATTEMPTS {
            let deadline = self.setup_deadline(DRAIN_READ_TIMEOUT)?;
            match self.io.read(&mut bytes, deadline) {
                Ok(count) if count > 0 && count <= bytes.len() => {
                    discarded += count;
                    log::debug!("Discarding input: {:02x?}", &bytes[..count]);
                }
                Ok(_) => {
                    return Err(HidError::ConnectionFailed(HidConnectionError::Io(
                        io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "EOF or invalid read count during input drain",
                        ),
                    )));
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    log::debug!("Input drain completed: {discarded} bytes discarded");
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(HidError::ConnectionFailed(error.into())),
            }
        }
        Err(HidError::ConnectionFailed(
            HidConnectionError::InputDrainLimitReached { bytes: discarded },
        ))
    }

    fn recover_with_prefixes(&mut self, reset_recovery: ResetRecovery) -> Result<(), HidError> {
        if let PrefixOutcome::Aligned = self.prefix_probes(Command::GetInfo)? {
            return self.query_usb_string_barrier();
        }
        if matches!(reset_recovery, ResetRecovery::Forbidden) {
            return Err(HidError::ConnectionFailed(
                HidConnectionError::ReopenRequired(
                    "GetInfo recovery exhausted; reset recovery is disabled".into(),
                ),
            ));
        }
        log::warn!("GetInfo recovery exhausted; trying to reboot HID");

        let command = self.controller_kind.reboot_command();
        let reason = match self.reset_probes(command) {
            Ok(PrefixOutcome::Aligned) => "Reboot acknowledged".to_owned(),
            Ok(PrefixOutcome::Exhausted) => "Reboot attempts exhausted".to_owned(),
            Err(HidError::ConnectionFailed(
                error @ (HidConnectionError::Io(_) | HidConnectionError::Disconnected),
            )) => format!("Reboot recovery I/O failed: {error}"),
            Err(error) => return Err(error),
        };
        log::debug!("{reason}; a fresh I/O connection is required");
        Err(HidError::ConnectionFailed(
            HidConnectionError::ReopenRequired(reason),
        ))
    }

    fn reset_probes(&mut self, command: Command) -> Result<PrefixOutcome, HidError> {
        log::debug!("Trying unprefixed {command:?} before prefixed reset recovery");
        match self.probe_command(command, 0)? {
            ProbeOutcome::Aligned => Ok(PrefixOutcome::Aligned),
            ProbeOutcome::NeedsRecovery(_) => self.prefix_probes(command),
        }
    }

    fn prefix_probes(&mut self, command: Command) -> Result<PrefixOutcome, HidError> {
        for attempt in 1..=5 {
            log::debug!(
                "Prefix attempt {attempt}/5: sending one additional zero byte, then {command:?}; write deadline {} ms",
                RECOVERY_TIMEOUT.as_millis()
            );

            let deadline = self.setup_deadline(RECOVERY_TIMEOUT)?;
            match probe_outcome(
                write_bytes(self.io.as_mut(), &[0], deadline).map_err(HidError::ConnectionFailed),
            )? {
                ProbeOutcome::Aligned => {}
                ProbeOutcome::NeedsRecovery(error) => {
                    log::debug!(
                        "Prefix write for {command:?} attempt {attempt}/5 failed: {error:?}"
                    );
                    self.parser = ReplyParser::default();
                    continue;
                }
            }
            if matches!(command, Command::Reset | Command::Reboot) {
                log::debug!(
                    "Prefix written; waiting {} ms before {command:?}",
                    RESET_PREFIX_DELAY.as_millis()
                );
                std::thread::sleep(RESET_PREFIX_DELAY);
            }
            if let ProbeOutcome::Aligned = self.probe_command(command, attempt)? {
                return Ok(PrefixOutcome::Aligned);
            }
        }
        log::debug!("Prefixed {command:?} recovery exhausted after five attempts");
        Ok(PrefixOutcome::Exhausted)
    }

    fn connection_timeout(&self) -> Duration {
        self.timeout.max(DEFAULT_TRANSACTION_TIMEOUT)
    }

    fn setup_deadline(&self, timeout: Duration) -> Result<Instant, HidError> {
        deadline_after(timeout).map_err(HidError::ConnectionFailed)
    }

    fn probe_command(
        &mut self,
        command: Command,
        prefix_attempt: usize,
    ) -> Result<ProbeOutcome, HidError> {
        let (attempt, total) = (prefix_attempt + 1, 6);
        log::debug!(
            "Recovery {command:?} probe {attempt}/{total}; deadline {} ms",
            RECOVERY_TIMEOUT.as_millis()
        );
        let result = if command == Command::GetInfo {
            self.query_identity(RECOVERY_TIMEOUT)
        } else {
            let deadline = self.setup_deadline(RECOVERY_TIMEOUT)?;
            self.transact_until(command, &[], deadline).map(|_| ())
        };
        match probe_outcome(result)? {
            ProbeOutcome::Aligned => {
                log::debug!("Recovery {command:?} probe {attempt}/{total} acknowledged");
                Ok(ProbeOutcome::Aligned)
            }
            ProbeOutcome::NeedsRecovery(error) => {
                log::debug!("Recovery {command:?} probe {attempt}/{total} failed: {error:?}");
                // Discard incomplete/invalid replies before the next probe.
                self.parser = ReplyParser::default();
                Ok(ProbeOutcome::NeedsRecovery(error))
            }
        }
    }

    fn query_identity(&mut self, timeout: Duration) -> Result<(), HidError> {
        log::debug!(
            "Querying GetInfo to verify controller identity; deadline {} ms",
            timeout.as_millis()
        );
        let deadline = self.setup_deadline(timeout)?;
        let reply = self.transact_until(Command::GetInfo, &[], deadline)?;
        let identity = ControllerIdentity::from_info_byte(reply.payload[0]).ok_or_else(|| {
            HidError::ConnectionFailed(HidConnectionError::IncompatibleDevice(format!(
                "Unsupported GetInfo controller identity 0x{:02x}",
                reply.payload[0]
            )))
        })?;
        self.controller_kind = identity.kind();
        log::debug!(
            "GetInfo controller verified: {identity:?}; TARGET enumeration flag {}",
            reply.payload[1]
        );
        Ok(())
    }

    fn pad_stream(&mut self) -> Result<(), HidError> {
        const PADDING_LENGTH: usize = 261;
        let padding = [0; PADDING_LENGTH];
        let deadline = self.setup_deadline(RECOVERY_TIMEOUT)?;
        log::debug!(
            "Stream synchronization needed; sending {PADDING_LENGTH} zero bytes in chunks of at most 16 bytes, with 10 ms pauses; total padding deadline {} ms",
            RECOVERY_TIMEOUT.as_millis()
        );
        for (index, chunk) in padding.chunks(16).enumerate() {
            write_bytes(self.io.as_mut(), chunk, deadline).map_err(HidError::ConnectionFailed)?;
            if index * 16 + chunk.len() < padding.len() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(Duration::from_millis(10).min(remaining));
            }
        }
        log::debug!("Stream padding completed: {PADDING_LENGTH} zero bytes sent");
        Ok(())
    }

    fn query_usb_string_barrier(&mut self) -> Result<(), HidError> {
        // Read the USB serial string (selector 2) without changing settings.
        // A validated normal reply or explicit unsupported-command reply forms
        // a barrier under the firmware's assumed FIFO response ordering.
        let frame = encode(Command::GetUsbString, &[2])
            .map_err(|error| HidError::InvalidRequest(format!("{error:?}")))?;
        let deadline = self.setup_deadline(RECOVERY_TIMEOUT)?;
        log::debug!(
            "Sending USB-string query; draining preceding replies until 0x8A or 0xCA/E3; deadline {} ms",
            RECOVERY_TIMEOUT.as_millis()
        );
        write_bytes(self.io.as_mut(), &frame, deadline).map_err(HidError::ConnectionFailed)?;
        loop {
            let reply = read_reply(self.io.as_mut(), &mut self.parser, deadline)
                .map_err(HidError::ConnectionFailed)?;
            if reply.command == 0x8a || reply.command == 0xca {
                return match validate_reply(Command::GetUsbString, &[2], reply) {
                    Ok(_) => {
                        log::debug!("USB-string reply received; draining trailing replies");
                        self.drain_input()
                    }
                    Err(HidError::UnsupportedCommand) => {
                        log::debug!(
                            "USB-string unsupported reply received; draining trailing replies"
                        );
                        self.drain_input()
                    }
                    Err(error) => Err(error),
                };
            }
            log::debug!(
                "Discarding preceding reply 0x{:02x} ({} payload bytes)",
                reply.command,
                reply.payload.len()
            );
        }
    }
}

fn probe_outcome(result: Result<(), HidError>) -> Result<ProbeOutcome, HidError> {
    match result {
        Ok(()) => Ok(ProbeOutcome::Aligned),
        Err(HidError::ConnectionFailed(
            error @ (HidConnectionError::Timeout | HidConnectionError::Protocol(_)),
        )) => Ok(ProbeOutcome::NeedsRecovery(error)),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::*;
    use super::*;

    fn prefix_timeouts(request: &[u8], attempts: usize) -> Vec<Step> {
        (0..attempts)
            .flat_map(|_| {
                [
                    write(&[0]),
                    write(request),
                    Step::Read(Err(io::ErrorKind::TimedOut.into())),
                ]
            })
            .collect()
    }

    #[test]
    fn real_chip_synchronizes_and_answers_further_queries_without_recovery() {
        // Captured V1.8 GetInfo reply; an independent literal checksum vector.
        let info = [0x57, 0xab, 0, 0x81, 8, 0x38, 1, 0, 0, 0, 0, 0, 0, 0xc4];
        let request = [0x57, 0xab, 0, 1, 0, 3];
        let (io, trace) = scripted_io(vec![
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
            write(&[0x57, 0xab, 0, 0x0a, 1, 2, 0x0f]),
            read(&[0x57, 0xab, 0, 0xca, 1, 0xe3, 0xb0]),
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
            write(&request),
            read(&info[..7]),
            read(&info[7..]),
            write(&request),
            read(&info),
        ]);
        let mut session = Ch9329Session::new_without_reset_recovery(
            io,
            Duration::from_secs(1),
            crate::hardware::ch9329_protocol::ControllerKind::KvmGo,
        )
        .unwrap();
        assert_eq!(
            session.controller_kind,
            crate::hardware::ch9329_protocol::ControllerKind::Ch9329
        );
        assert_eq!(
            session.transact(Command::GetInfo, &[]).unwrap().payload,
            info[5..13]
        );
        assert!(trace.lock().unwrap().steps.is_empty());
        assert_disposed_by_owner(session, &trace);
    }

    #[test]
    fn startup_drains_stale_input_until_idle_before_first_query() {
        for idle in [io::ErrorKind::TimedOut, io::ErrorKind::WouldBlock] {
            let (mut session, trace) = session(vec![
                Step::Read(Ok(vec![0x57, 0xab, 0, 0xca, 1, 0xe3, 0xb0])),
                Step::Read(Ok(INFO.to_vec())),
                Step::Read(Err(idle.into())),
                write(&[0x57, 0xab, 0, 0x0a, 1, 2, 0x0f]),
                read(&[0x57, 0xab, 0, 0xca, 1, 0xe3, 0xb0]),
                Step::Read(Err(idle.into())),
                write(&[0x57, 0xab, 0, 1, 0, 3]),
                read(INFO),
            ]);
            session.parser.append(&[0x57, 0xab, 0]).unwrap();
            session.synchronize(ResetRecovery::Allowed).unwrap();
            assert!(trace.lock().unwrap().steps.is_empty());
        }
    }

    #[test]
    fn startup_drain_errors_and_limits_abort_before_commands() {
        let scripts = [
            vec![Step::Read(Ok(vec![]))],
            vec![Step::Read(Err(io::ErrorKind::BrokenPipe.into()))],
            (0..64).map(|_| Step::Read(Ok(vec![0; 64]))).collect(),
            (0..64)
                .map(|_| Step::Read(Err(io::ErrorKind::Interrupted.into())))
                .collect(),
        ];
        for (index, mut steps) in scripts.into_iter().enumerate() {
            steps.push(write(&[0x57, 0xab, 0, 0x0a, 1, 2, 0x0f]));
            let (mut session, trace) = session(steps);
            let error = session.synchronize(ResetRecovery::Allowed).unwrap_err();
            match index {
                0 | 1 => assert!(matches!(
                    error,
                    HidError::ConnectionFailed(
                        HidConnectionError::Io(_) | HidConnectionError::Disconnected
                    )
                )),
                2 => assert!(matches!(
                    error,
                    HidError::ConnectionFailed(HidConnectionError::InputDrainLimitReached {
                        bytes: 4096
                    })
                )),
                3 => assert!(matches!(
                    error,
                    HidError::ConnectionFailed(HidConnectionError::InputDrainLimitReached {
                        bytes: 0
                    })
                )),
                _ => unreachable!(),
            }
            assert_eq!(trace.lock().unwrap().steps.len(), 1);
            assert_disposed_by_owner(session, &trace);
        }
    }

    #[test]
    fn barrier_drains_buffered_and_fragmented_trailing_replies_before_get_info() {
        let unsupported = [0x57, 0xab, 0, 0xca, 1, 0xe3, 0xb0];
        let mut buffered = unsupported.to_vec();
        buffered.extend_from_slice(INFO);
        // A checksum-valid frame for another address must also be discarded.
        let wrong_address = [0x57, 0xab, 1, 0x82, 1, 0, 0x86];
        buffered.extend_from_slice(&wrong_address);
        let (mut session, trace) = session(vec![
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
            write(&[0x57, 0xab, 0, 0x0a, 1, 2, 0x0f]),
            read(&buffered),
            read(&unsupported[..3]),
            read(&unsupported[3..]),
            read(&wrong_address),
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
            write(&[0x57, 0xab, 0, 1, 0, 3]),
            read(INFO),
        ]);
        session.synchronize(ResetRecovery::Allowed).unwrap();
        assert!(trace.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn barrier_discards_incomplete_trailing_reply_on_idle() {
        for idle in [io::ErrorKind::TimedOut, io::ErrorKind::WouldBlock] {
            let (mut session, trace) = session(vec![
                Step::Read(Err(io::ErrorKind::TimedOut.into())),
                write(&[0x57, 0xab, 0, 0x0a, 1, 2, 0x0f]),
                read(&[0x57, 0xab, 0, 0xca, 1, 0xe3, 0xb0]),
                read(&[0x57, 0xab, 0]),
                Step::Read(Err(idle.into())),
                write(&[0x57, 0xab, 0, 1, 0, 3]),
                read(INFO),
                // A stale partial header would swallow INFO and cause a timeout.
                Step::Read(Err(io::ErrorKind::TimedOut.into())),
            ]);
            session.synchronize(ResetRecovery::Allowed).unwrap();
            assert_eq!(trace.lock().unwrap().steps.len(), 1);
        }
    }

    #[test]
    fn barrier_drain_limit_aborts_before_get_info() {
        let cases: [(Vec<Step>, usize); 3] = [
            ((0..64).map(|_| read(&[0])).collect(), 64),
            (
                (0..64)
                    .map(|_| Step::Read(Err(io::ErrorKind::Interrupted.into())))
                    .collect(),
                0,
            ),
            ((0..64).map(|_| read(INFO)).collect(), 64 * INFO.len()),
        ];
        for (drain_steps, expected_bytes) in cases {
            let mut steps = vec![
                Step::Read(Err(io::ErrorKind::TimedOut.into())),
                write(&[0x57, 0xab, 0, 0x0a, 1, 2, 0x0f]),
                read(&[0x57, 0xab, 0, 0xca, 1, 0xe3, 0xb0]),
            ];
            steps.extend(drain_steps);
            steps.push(write(&[0x57, 0xab, 0, 1, 0, 3]));
            let (mut session, trace) = session(steps);
            assert!(matches!(
                session.synchronize(ResetRecovery::Allowed),
                Err(HidError::ConnectionFailed(HidConnectionError::InputDrainLimitReached { bytes }))
                    if bytes == expected_bytes
            ));
            assert_eq!(trace.lock().unwrap().steps.len(), 1);
            assert_disposed_by_owner(session, &trace);
        }
    }

    #[test]
    fn prefix_recovery_reuses_loop_and_requires_reopen_after_reboot() {
        let info = [0x57, 0xab, 0, 1, 0, 3];
        for (kind, reboot, ack) in [
            (
                crate::hardware::ch9329_protocol::ControllerKind::KvmGo,
                [0x57, 0xab, 0, 0x31, 0, 0x33],
                [0x57, 0xab, 0, 0xb1, 1, 0, 0xb4],
            ),
            (
                crate::hardware::ch9329_protocol::ControllerKind::Ch9329,
                [0x57, 0xab, 0, 0x0f, 0, 0x11],
                [0x57, 0xab, 0, 0x8f, 1, 0, 0x92],
            ),
        ] {
            let timeout = || Step::Read(Err(io::ErrorKind::TimedOut.into()));
            let disconnected = || Step::Read(Err(io::ErrorKind::NotConnected.into()));
            let cases = [
                // A plain ACK ends recovery without any prefixed reset.
                (vec![write(&reboot), read(&ack)], "acknowledged"),
                // Timeout advances from the plain reset to one prefixed reset.
                (
                    vec![
                        write(&reboot),
                        timeout(),
                        write(&[0]),
                        write(&reboot),
                        read(&ack),
                    ],
                    "acknowledged",
                ),
                (
                    vec![
                        write(&reboot),
                        timeout(),
                        write(&[0]),
                        write(&reboot),
                        disconnected(),
                    ],
                    "I/O failed",
                ),
                (
                    vec![
                        write(&reboot),
                        timeout(),
                        Step::Write(vec![0], Err(io::ErrorKind::NotConnected.into())),
                    ],
                    "I/O failed",
                ),
                (
                    {
                        let mut steps = vec![write(&reboot), timeout()];
                        steps.extend(prefix_timeouts(&reboot, 5));
                        steps
                    },
                    "exhausted",
                ),
                // A disconnect on the plain attempt must not trigger prefixes.
                (vec![write(&reboot), disconnected()], "I/O failed"),
                // An unexpected non-status reply is recoverable, like a timeout.
                (
                    vec![
                        write(&reboot),
                        read(ACK),
                        write(&[0]),
                        write(&reboot),
                        read(&ack),
                    ],
                    "acknowledged",
                ),
            ];
            for (reboot_steps, expected_reason) in cases {
                let mut steps = prefix_timeouts(&info, 5);
                steps.extend(reboot_steps);
                let (mut session, trace) = session(steps);
                session.controller_kind = kind;
                let HidError::ConnectionFailed(HidConnectionError::ReopenRequired(reason)) =
                    session
                        .recover_with_prefixes(ResetRecovery::Allowed)
                        .unwrap_err()
                else {
                    panic!("Reboot recovery must require reopening");
                };
                assert!(reason.contains(expected_reason), "{reason}");
                // Exactly one plain reset and at most five prefixed resets.
                // No additional command follows an ACK or I/O failure.
                assert!(trace.lock().unwrap().steps.is_empty());
                assert_disposed_by_owner(session, &trace);
            }
            // Valid rejection is fatal and must not trigger prefixed resets.
            let mut rejected = vec![
                0x57_u8,
                0xab,
                0,
                kind.reboot_command() as u8 | 0xc0,
                1,
                0xe3,
            ];
            rejected.push(
                rejected
                    .iter()
                    .fold(0_u8, |sum, byte| sum.wrapping_add(*byte)),
            );
            let mut steps = prefix_timeouts(&info, 5);
            steps.extend([write(&reboot), read(&rejected)]);
            let (mut session, trace) = session(steps);
            session.controller_kind = kind;
            assert!(matches!(
                session.recover_with_prefixes(ResetRecovery::Allowed),
                Err(HidError::UnsupportedCommand)
            ));
            assert!(trace.lock().unwrap().steps.is_empty());
            assert_disposed_by_owner(session, &trace);
        }
    }

    fn unresponsive_startup() -> Vec<Step> {
        let mut steps = vec![
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
            write(&[0x57, 0xab, 0, 0x0a, 1, 2, 0x0f]),
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
        ];
        steps.extend((0..16).map(|_| write(&[0; 16])));
        steps.push(write(&[0; 5]));
        steps.push(write(&[0x57, 0xab, 0, 1, 0, 3]));
        steps.push(Step::Read(Err(io::ErrorKind::TimedOut.into())));
        steps.extend(prefix_timeouts(&[0x57, 0xab, 0, 1, 0, 3], 5));
        steps
    }

    #[test]
    fn read_only_startup_exhaustion_never_sends_reset_for_either_controller() {
        use crate::hardware::ch9329_protocol::ControllerKind;
        for kind in [ControllerKind::KvmGo, ControllerKind::Ch9329] {
            let (io, trace) = scripted_io(unresponsive_startup());
            assert!(matches!(
                Ch9329Session::new_without_reset_recovery(io, Duration::from_secs(1), kind),
                Err(HidError::ConnectionFailed(HidConnectionError::ReopenRequired(reason)))
                    if reason.contains("reset recovery is disabled")
            ));
            assert!(trace.lock().unwrap().steps.is_empty());
            assert_eq!(trace.lock().unwrap().closes, 1);
        }
    }

    #[test]
    fn silent_genuine_controller_uses_reset_hint_before_any_identity_reply() {
        use crate::hardware::ch9329_protocol::ControllerKind;
        let mut steps = unresponsive_startup();
        steps.extend([
            write(&[0x57, 0xab, 0, 0x0f, 0, 0x11]),
            read(&[0x57, 0xab, 0, 0x8f, 1, 0, 0x92]),
        ]);
        let (io, trace) = scripted_io(steps);
        assert!(matches!(
            Ch9329Session::new_for_controller(io, Duration::from_secs(1), ControllerKind::Ch9329),
            Err(HidError::ConnectionFailed(HidConnectionError::ReopenRequired(reason)))
                if reason.contains("acknowledged")
        ));
        assert!(trace.lock().unwrap().steps.is_empty());
        assert_eq!(trace.lock().unwrap().closes, 1);
    }

    #[test]
    fn successful_prefixed_get_info_uses_barrier_without_reboot() {
        let (mut session, trace) = session(vec![
            write(&[0]),
            write(&[0x57, 0xab, 0, 1, 0, 3]),
            read(INFO),
            write(&[0x57, 0xab, 0, 0x0a, 1, 2, 0x0f]),
            read(&[0x57, 0xab, 0, 0xca, 1, 0xe3, 0xb0]),
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
        ]);
        session
            .recover_with_prefixes(ResetRecovery::Allowed)
            .unwrap();
        assert!(trace.lock().unwrap().steps.is_empty());
        assert_disposed_by_owner(session, &trace);
    }

    #[test]
    fn rejected_get_info_aborts_prefix_recovery_without_reboot() {
        let (mut session, trace) = session(vec![
            write(&[0]),
            write(&[0x57, 0xab, 0, 1, 0, 3]),
            read(&[0x57, 0xab, 0, 0xc1, 1, 0xe3, 0xa7]),
        ]);
        assert!(matches!(
            session.recover_with_prefixes(ResetRecovery::Allowed),
            Err(HidError::UnsupportedCommand)
        ));
        assert!(trace.lock().unwrap().steps.is_empty());
        assert_disposed_by_owner(session, &trace);
    }
}
