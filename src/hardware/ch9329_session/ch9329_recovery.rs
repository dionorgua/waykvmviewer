//! Startup alignment and bounded firmware stream recovery.

use super::{
    Ch9329Session, Command, ConnectionError, DEFAULT_TRANSACTION_TIMEOUT, RebootRecoveryOutcome,
    ReplyParser, RequestError, SessionCreationError, TransactionError, deadline_after, encode,
    read_reply, validate_reply, write_bytes,
};
use std::io;
use std::time::{Duration, Instant};

/// Per-operation budget for USB-string barriers and stream recovery steps.
const RECOVERY_TIMEOUT: Duration = Duration::from_millis(1000);

/// Idle timeout per read while draining startup and trailing barrier replies.
const DRAIN_READ_TIMEOUT: Duration = Duration::from_millis(100);

enum PrefixOutcome {
    Aligned,
    Exhausted,
}

/// Startup probes can recover alignment failures without replaying input.
enum ProbeOutcome {
    Aligned,
    NeedsRecovery(ConnectionError),
}

impl Ch9329Session {
    pub(super) fn synchronize(&mut self) -> Result<(), SessionCreationError> {
        self.drain_input()?;
        // A distinct reply aligns the stream before requesting GetInfo, whose
        // response otherwise looks identical to the unsolicited startup packet.
        match probe_outcome(self.query_usb_string_barrier())? {
            ProbeOutcome::Aligned => return self.query_board(self.connection_timeout()),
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
        self.recover_with_prefixes()
    }

    fn drain_input(&mut self) -> Result<(), SessionCreationError> {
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
                    return Err(synchronization_error(ConnectionError::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "EOF or invalid read count during input drain",
                    ))));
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
                Err(error) => return Err(synchronization_error(ConnectionError::Io(error))),
            }
        }
        Err(SessionCreationError::InputDrainLimitReached { bytes: discarded })
    }

    fn recover_with_prefixes(&mut self) -> Result<(), SessionCreationError> {
        if let PrefixOutcome::Aligned = self.prefix_probes(Command::GetInfo)? {
            return self.query_usb_string_barrier();
        }
        log::warn!("GetInfo recovery exhausted; trying to reboot HID");

        let reboot = match self.prefix_probes(Command::Reboot) {
            Ok(PrefixOutcome::Aligned) => RebootRecoveryOutcome::Acknowledged,
            Ok(PrefixOutcome::Exhausted) => RebootRecoveryOutcome::AttemptsExhausted,
            Err(SessionCreationError::Synchronization(TransactionError::ConnectionFailed(
                error @ ConnectionError::Io(_),
            ))) => RebootRecoveryOutcome::IoFailed(error),
            Err(error) => return Err(error),
        };
        log::debug!("Reboot recovery ended: {reboot:?}; a fresh I/O connection is required");
        Err(SessionCreationError::ReopenRequired { reboot })
    }

    fn prefix_probes(&mut self, command: Command) -> Result<PrefixOutcome, SessionCreationError> {
        for attempt in 1..=5 {
            log::debug!(
                "Prefix attempt {attempt}/5: sending one additional zero byte, then {command:?}; write deadline {} ms",
                RECOVERY_TIMEOUT.as_millis()
            );

            let deadline = self.setup_deadline(RECOVERY_TIMEOUT)?;
            match probe_outcome(
                write_bytes(self.io.as_mut(), &[0], deadline).map_err(synchronization_error),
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

    fn setup_deadline(&self, timeout: Duration) -> Result<Instant, SessionCreationError> {
        deadline_after(timeout).map_err(synchronization_error)
    }

    fn probe_command(
        &mut self,
        command: Command,
        prefix_attempt: usize,
    ) -> Result<ProbeOutcome, SessionCreationError> {
        let (attempt, total) = if command == Command::GetInfo {
            (prefix_attempt + 1, 6)
        } else {
            (prefix_attempt, 5)
        };
        log::debug!(
            "Recovery {command:?} probe {attempt}/{total}; deadline {} ms",
            RECOVERY_TIMEOUT.as_millis()
        );
        let result = if command == Command::GetInfo {
            self.query_board(RECOVERY_TIMEOUT)
        } else {
            let deadline = self.setup_deadline(RECOVERY_TIMEOUT)?;
            self.transact_until(command, &[], deadline)
                .map(|_| ())
                .map_err(SessionCreationError::Synchronization)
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

    fn query_board(&mut self, timeout: Duration) -> Result<(), SessionCreationError> {
        log::debug!(
            "Querying GetInfo to verify board; deadline {} ms",
            timeout.as_millis()
        );
        let deadline = self.setup_deadline(timeout)?;
        let reply = self
            .transact_until(Command::GetInfo, &[], deadline)
            .map_err(SessionCreationError::Synchronization)?;
        if reply.payload[0] != 1 {
            return Err(SessionCreationError::IncompatibleBoard {
                board: reply.payload[0],
            });
        }
        log::debug!(
            "GetInfo board verified: {}; TARGET enumeration flag {}",
            reply.payload[0],
            reply.payload[1]
        );
        Ok(())
    }

    fn pad_stream(&mut self) -> Result<(), SessionCreationError> {
        const PADDING_LENGTH: usize = 261;
        let padding = [0; PADDING_LENGTH];
        let deadline = self.setup_deadline(RECOVERY_TIMEOUT)?;
        log::debug!(
            "Stream synchronization needed; sending {PADDING_LENGTH} zero bytes in chunks of at most 16 bytes, with 10 ms pauses; total padding deadline {} ms",
            RECOVERY_TIMEOUT.as_millis()
        );
        for (index, chunk) in padding.chunks(16).enumerate() {
            write_bytes(self.io.as_mut(), chunk, deadline).map_err(synchronization_error)?;
            if index * 16 + chunk.len() < padding.len() {
                let remaining = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(Duration::from_millis(10).min(remaining));
            }
        }
        log::debug!("Stream padding completed: {PADDING_LENGTH} zero bytes sent");
        Ok(())
    }

    fn query_usb_string_barrier(&mut self) -> Result<(), SessionCreationError> {
        // Read the USB serial string (selector 2) without changing settings.
        // A validated normal reply or explicit unsupported-command reply forms
        // a barrier under the firmware's assumed FIFO response ordering.
        let frame = encode(Command::GetUsbString, &[2]).map_err(|error| {
            SessionCreationError::Synchronization(TransactionError::InvalidRequest(
                RequestError::Encode(error),
            ))
        })?;
        let deadline = self.setup_deadline(RECOVERY_TIMEOUT)?;
        log::debug!(
            "Sending USB-string query; draining preceding replies until 0x8A or 0xCA/E3; deadline {} ms",
            RECOVERY_TIMEOUT.as_millis()
        );
        write_bytes(self.io.as_mut(), &frame, deadline).map_err(synchronization_error)?;
        loop {
            let reply = read_reply(self.io.as_mut(), &mut self.parser, deadline)
                .map_err(synchronization_error)?;
            if reply.command == 0x8a || reply.command == 0xca {
                return match validate_reply(Command::GetUsbString, &[2], reply) {
                    Ok(_) => {
                        log::debug!("USB-string reply received; draining trailing replies");
                        self.drain_input()
                    }
                    Err(TransactionError::Rejected { status: 0xe3 }) => {
                        log::debug!(
                            "USB-string unsupported reply received; draining trailing replies"
                        );
                        self.drain_input()
                    }
                    Err(error) => Err(SessionCreationError::Synchronization(error)),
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

fn probe_outcome(
    result: Result<(), SessionCreationError>,
) -> Result<ProbeOutcome, SessionCreationError> {
    match result {
        Ok(()) => Ok(ProbeOutcome::Aligned),
        Err(SessionCreationError::Synchronization(TransactionError::ConnectionFailed(
            error @ (ConnectionError::Timeout
            | ConnectionError::Parse(_)
            | ConnectionError::UnexpectedReply { .. }
            | ConnectionError::MalformedReply),
        ))) => Ok(ProbeOutcome::NeedsRecovery(error)),
        Err(error) => Err(error),
    }
}

fn synchronization_error(error: ConnectionError) -> SessionCreationError {
    SessionCreationError::Synchronization(TransactionError::ConnectionFailed(error))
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
            session.synchronize().unwrap();
            assert!(trace.borrow().steps.is_empty());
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
            let error = session.synchronize().unwrap_err();
            match index {
                0 | 1 => assert!(matches!(
                    error,
                    SessionCreationError::Synchronization(TransactionError::ConnectionFailed(
                        ConnectionError::Io(_)
                    ))
                )),
                2 => assert!(matches!(
                    error,
                    SessionCreationError::InputDrainLimitReached { bytes: 4096 }
                )),
                3 => assert!(matches!(
                    error,
                    SessionCreationError::InputDrainLimitReached { bytes: 0 }
                )),
                _ => unreachable!(),
            }
            assert_eq!(trace.borrow().steps.len(), 1);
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
        session.synchronize().unwrap();
        assert!(trace.borrow().steps.is_empty());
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
            session.synchronize().unwrap();
            assert_eq!(trace.borrow().steps.len(), 1);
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
                session.synchronize(),
                Err(SessionCreationError::InputDrainLimitReached { bytes })
                    if bytes == expected_bytes
            ));
            assert_eq!(trace.borrow().steps.len(), 1);
            assert_disposed_by_owner(session, &trace);
        }
    }

    #[test]
    fn prefix_recovery_reuses_loop_and_requires_reopen_after_reboot() {
        let info = [0x57, 0xab, 0, 1, 0, 3];
        let reboot = [0x57, 0xab, 0, 0x31, 0, 0x33];
        let cases = [
            vec![
                write(&[0]),
                write(&reboot),
                read(&[0x57, 0xab, 0, 0xb1, 1, 0, 0xb4]),
            ],
            vec![
                write(&[0]),
                write(&reboot),
                Step::Read(Err(io::ErrorKind::NotConnected.into())),
            ],
            vec![Step::Write(
                vec![0],
                Err(io::ErrorKind::NotConnected.into()),
            )],
            prefix_timeouts(&reboot, 5),
        ];
        for (index, reboot_steps) in cases.into_iter().enumerate() {
            let mut steps = prefix_timeouts(&info, 5);
            steps.extend(reboot_steps);
            let (mut session, trace) = session(steps);
            let SessionCreationError::ReopenRequired { reboot } =
                session.recover_with_prefixes().unwrap_err()
            else {
                panic!("Reboot recovery must require reopening");
            };
            match index {
                0 => assert!(matches!(reboot, RebootRecoveryOutcome::Acknowledged)),
                1 | 2 => assert!(matches!(
                    reboot,
                    RebootRecoveryOutcome::IoFailed(ConnectionError::Io(_))
                )),
                3 => assert!(matches!(reboot, RebootRecoveryOutcome::AttemptsExhausted)),
                _ => unreachable!(),
            }
            // Every write is scripted: no second 261-byte padding block, no
            // sixth Reboot attempt, and no command after ACK or I/O failure.
            assert!(trace.borrow().steps.is_empty());
            assert_disposed_by_owner(session, &trace);
        }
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
        session.recover_with_prefixes().unwrap();
        assert!(trace.borrow().steps.is_empty());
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
            session.recover_with_prefixes(),
            Err(SessionCreationError::Synchronization(
                TransactionError::Rejected { status: 0xe3 }
            ))
        ));
        assert!(trace.borrow().steps.is_empty());
        assert_disposed_by_owner(session, &trace);
    }
}
