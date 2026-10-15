//! CH9329 session ownership and ordinary transactions.
//! Connection synchronization and recovery live in the private ch9329_recovery module.

use super::ch9329_io::Ch9329Io;
use super::ch9329_protocol::{Command, EncodeError, ParseError, Reply, ReplyParser, encode};
use std::io;
use std::time::{Duration, Instant};

mod ch9329_recovery;

#[cfg(test)]
mod test_support;

/// Default transaction timeout and minimum timeout for initial GetInfo verification.
pub const DEFAULT_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(3);

/// Pause after closing the session following an explicit reboot request. Open device immediately
/// after reboot causes internal lockup
const REBOOT_SETTLE_DELAY: Duration = Duration::from_secs(3);

#[derive(Debug)]
pub enum TransactionError {
    InvalidRequest(RequestError),
    /// A validated device rejection completes the transaction and leaves the
    /// connection usable. The status byte is preserved for the caller.
    Rejected {
        status: u8,
    },
    ConnectionFailed(ConnectionError),
}

/// These errors occur before any I/O and leave the session usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestError {
    InvalidLength { expected: usize, actual: usize },
    Encode(EncodeError),
}

/// The owner must dispose of the session after any of these failures.
#[derive(Debug)]
pub enum ConnectionError {
    Timeout,
    DeadlineOverflow,
    Parse(ParseError),
    Io(io::Error),
    UnexpectedReply { expected: u8, actual: u8 },
    MalformedReply,
}

#[derive(Debug)]
pub enum SessionCreationError {
    InvalidTimeout,
    InputDrainLimitReached {
        bytes: usize,
    },
    Synchronization(TransactionError),
    IncompatibleBoard {
        board: u8,
    },
    /// Recovery attempted firmware reboot. The owned I/O is dropped by new();
    /// the caller must observe USB recovery and open a fresh endpoint.
    ReopenRequired {
        reboot: RebootRecoveryOutcome,
    },
}

/// Observations from bounded reboot recovery, not proof of boot completion.
#[derive(Debug)]
pub enum RebootRecoveryOutcome {
    Acknowledged,
    IoFailed(ConnectionError),
    AttemptsExhausted,
}

/// Owns a freshly opened stream and serializes ordinary commands.
/// Construction synchronizes the stream before returning a session.
/// No device opening, reopening, input retry, or report conversion is performed here.
pub struct Ch9329Session {
    io: Box<dyn Ch9329Io>,
    parser: ReplyParser,
    timeout: Duration,
}

impl Ch9329Session {
    pub fn new(io: Box<dyn Ch9329Io>, timeout: Duration) -> Result<Self, SessionCreationError> {
        let mut session = Self::from_open_io(io, timeout)?;
        session.synchronize().map_err(|error| {
            log::debug!("Connection setup failed; dropping opened I/O: {error:?}");
            error
        })?;
        log::debug!("Connection synchronization completed; session ready");
        Ok(session)
    }

    fn from_open_io(
        io: Box<dyn Ch9329Io>,
        timeout: Duration,
    ) -> Result<Self, SessionCreationError> {
        if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err(SessionCreationError::InvalidTimeout);
        }
        Ok(Self {
            io,
            parser: ReplyParser::default(),
            timeout,
        })
    }

    /// Sends one empty-payload reboot request and waits for its acceptance ACK.
    /// Consumes this session, releasing its I/O on both success and failure.
    /// After closing I/O, waits REBOOT_SETTLE_DELAY before returning the result.
    /// Success does not mean USB recovery or boot completion. Firmware can reboot
    /// before replying; timeout or disconnect leaves acceptance uncertain.
    /// Never retry the request automatically. Recovery requires a fresh session.
    pub fn reboot(mut self) -> Result<(), TransactionError> {
        let result = self.transact(Command::Reboot, &[]).map(|_| ());
        drop(self);
        log::info!(
            "Explicit reboot session closed; waiting {} ms before returning",
            REBOOT_SETTLE_DELAY.as_millis()
        );
        std::thread::sleep(REBOOT_SETTLE_DELAY);
        result
    }

    /// Sends one complete command and validates its reply within one time budget.
    /// Success confirms protocol handling, not TARGET input delivery.
    /// InvalidRequest means no I/O occurred and the session remains usable.
    /// Rejected means the device returned a valid failure status; fresh commands
    /// may still use this connection. No rejected command is retried here.
    /// ConnectionFailed leaves the stream owned here; the caller must drop this session
    /// and establish a new synchronized stream before submitting fresh commands.
    /// Failed input must not be retried, since its effects may be uncertain.
    /// Use reboot() for reboot requests so the old session is always disposed.
    pub fn transact(
        &mut self,
        command: Command,
        payload: &[u8],
    ) -> Result<Reply, TransactionError> {
        let deadline = deadline_after(self.timeout).map_err(TransactionError::ConnectionFailed)?;
        self.transact_until(command, payload, deadline)
    }

    fn transact_until(
        &mut self,
        command: Command,
        payload: &[u8],
        deadline: Instant,
    ) -> Result<Reply, TransactionError> {
        let expected = match command {
            Command::GetInfo | Command::Reboot => 0,
            Command::Keyboard => 8,
            Command::AbsoluteMouse => 7,
            Command::RelativeMouse => 5,
            Command::GetUsbString => 1,
        };
        if payload.len() != expected {
            return Err(TransactionError::InvalidRequest(
                RequestError::InvalidLength {
                    expected,
                    actual: payload.len(),
                },
            ));
        }
        let frame = encode(command, payload)
            .map_err(|error| TransactionError::InvalidRequest(RequestError::Encode(error)))?;
        let reply = exchange(self.io.as_mut(), &mut self.parser, &frame, deadline)
            .map_err(TransactionError::ConnectionFailed)?;
        validate_reply(command, payload, reply)
    }
}

fn deadline_after(timeout: Duration) -> Result<Instant, ConnectionError> {
    Instant::now()
        .checked_add(timeout)
        .ok_or(ConnectionError::DeadlineOverflow)
}

fn check_deadline(deadline: Instant) -> Result<(), ConnectionError> {
    if Instant::now() >= deadline {
        Err(ConnectionError::Timeout)
    } else {
        Ok(())
    }
}

fn transfer_error(error: io::Error) -> ConnectionError {
    if error.kind() == io::ErrorKind::TimedOut {
        ConnectionError::Timeout
    } else {
        ConnectionError::Io(error)
    }
}

fn exchange(
    io: &mut dyn Ch9329Io,
    parser: &mut ReplyParser,
    frame: &[u8],
    deadline: Instant,
) -> Result<Reply, ConnectionError> {
    write_bytes(io, frame, deadline)?;
    read_reply(io, parser, deadline)
}

fn write_bytes(
    io: &mut dyn Ch9329Io,
    bytes: &[u8],
    deadline: Instant,
) -> Result<(), ConnectionError> {
    let mut offset = 0;
    while offset < bytes.len() {
        check_deadline(deadline)?;
        let count = io
            .write(&bytes[offset..], deadline)
            .map_err(transfer_error)?;
        if count == 0 || count > bytes.len() - offset {
            return Err(ConnectionError::Io(io::Error::new(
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
) -> Result<Reply, ConnectionError> {
    loop {
        check_deadline(deadline)?;
        if let Some(reply) = parser.next_reply().map_err(ConnectionError::Parse)? {
            return Ok(reply);
        }
        let mut bytes = [0; 64];
        let count = io.read(&mut bytes, deadline).map_err(transfer_error)?;
        if count == 0 || count > bytes.len() {
            return Err(ConnectionError::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "CH9329 I/O returned EOF or an invalid read count",
            )));
        }
        parser
            .append(&bytes[..count])
            .map_err(ConnectionError::Parse)?;
    }
}

fn validate_reply(
    command: Command,
    request: &[u8],
    reply: Reply,
) -> Result<Reply, TransactionError> {
    let expected = command as u8 | 0x80;
    if reply.command == command as u8 | 0xc0 {
        if reply.payload.len() != 1 {
            return Err(TransactionError::ConnectionFailed(
                ConnectionError::MalformedReply,
            ));
        }
        return Err(TransactionError::Rejected {
            status: reply.payload[0],
        });
    }
    if reply.command != expected {
        return Err(TransactionError::ConnectionFailed(
            ConnectionError::UnexpectedReply {
                expected,
                actual: reply.command,
            },
        ));
    }
    if command == Command::GetUsbString {
        if reply.payload.len() < 2
            || reply.payload[0] != request[0]
            || reply.payload[1] > 23
            || reply.payload.len() != usize::from(reply.payload[1]) + 2
        {
            return Err(TransactionError::ConnectionFailed(
                ConnectionError::MalformedReply,
            ));
        }
        return Ok(reply);
    }
    let length = if command == Command::GetInfo { 8 } else { 1 };
    if reply.payload.len() != length {
        return Err(TransactionError::ConnectionFailed(
            ConnectionError::MalformedReply,
        ));
    }
    if command == Command::GetInfo {
        if reply.payload[1] > 1 {
            return Err(TransactionError::ConnectionFailed(
                ConnectionError::MalformedReply,
            ));
        }
    } else if reply.payload[0] != 0 {
        return Err(TransactionError::Rejected {
            status: reply.payload[0],
        });
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::test_support::*;
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn invalid_timeout_is_a_construction_error_without_io() {
        for timeout in [Duration::ZERO, Duration::MAX] {
            let trace = Rc::new(RefCell::new(Trace::default()));
            let result = Ch9329Session::new(Box::new(FakeIo(Rc::clone(&trace))), timeout);
            assert!(matches!(result, Err(SessionCreationError::InvalidTimeout)));
            assert!(trace.borrow().deadlines.is_empty());
            assert_eq!(trace.borrow().closes, 1);
        }
    }

    #[test]
    fn reboot_disposes_session_after_success_or_failure() {
        // Disposal is specific to reboot: ordinary transactions retain their I/O.
        // Exercise success, connection failure, and a valid device rejection.
        for (reply, success) in [
            (read(&[0x57, 0xab, 0, 0xb1, 1, 0, 0xb4]), true),
            (Step::Read(Err(io::ErrorKind::TimedOut.into())), false),
            (read(&[0x57, 0xab, 0, 0xf1, 1, 0xe3, 0xd7]), false),
        ] {
            let (session, trace) = session(vec![write(&[0x57, 0xab, 0, 0x31, 0, 0x33]), reply]);
            assert_eq!(session.reboot().is_ok(), success);
            assert!(trace.borrow().steps.is_empty());
            assert_eq!(trace.borrow().closes, 1);
        }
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
        let trace = trace.borrow();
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
    fn repeated_reports_are_sent_without_merging() {
        let request = keyboard_request();
        let (mut session, trace) =
            session(vec![write(&request), read(ACK), write(&request), read(ACK)]);
        session.transact(Command::Keyboard, &[0; 8]).unwrap();
        session.transact(Command::Keyboard, &[0; 8]).unwrap();
        assert!(trace.borrow().steps.is_empty());
        drop(session);
        assert_eq!(trace.borrow().closes, 1);
    }

    #[test]
    fn invalid_request_does_not_touch_or_close_stream() {
        // A reboot payload [0] can reset the persistent BLE name; require empty.
        let cases: &[(Command, &[u8], usize)] =
            &[(Command::Keyboard, &[0; 7], 8), (Command::Reboot, &[0], 0)];
        for &(command, payload, expected_length) in cases {
            let (mut session, trace) = session(vec![write(&keyboard_request()), read(ACK)]);
            assert!(
                matches!(
                    session.transact(command, payload),
                    Err(TransactionError::InvalidRequest(RequestError::InvalidLength {
                        expected,
                        actual,
                    })) if expected == expected_length && actual == payload.len()
                ),
                "{command:?}"
            );
            assert!(trace.borrow().deadlines.is_empty());
            assert_eq!(trace.borrow().closes, 0);
            session.transact(Command::Keyboard, &[0; 8]).unwrap();
            assert!(trace.borrow().steps.is_empty());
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
            Err(TransactionError::ConnectionFailed(ConnectionError::Timeout))
        ));
        assert_disposed_by_owner(session, &trace);
        assert_eq!(trace.borrow().steps.len(), 1);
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
            Err(TransactionError::ConnectionFailed(ConnectionError::Io(_)))
        ));
        assert_disposed_by_owner(session, &trace);
        assert!(trace.borrow().steps.is_empty());
    }

    #[test]
    fn expired_deadline_fails_before_any_io() {
        let (mut session, trace) = session(vec![]);
        assert!(matches!(
            session.transact_until(Command::GetInfo, &[], Instant::now()),
            Err(TransactionError::ConnectionFailed(ConnectionError::Timeout))
        ));
        assert!(trace.borrow().deadlines.is_empty());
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
                Err(TransactionError::ConnectionFailed(
                    ConnectionError::MalformedReply
                ))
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
            let TransactionError::ConnectionFailed(error) =
                session.transact(Command::Keyboard, &[0; 8]).unwrap_err()
            else {
                panic!("Reply failure must be classified as ConnectionFailed");
            };
            match index {
                0 | 1 => assert!(matches!(error, ConnectionError::MalformedReply)),
                2 => assert!(matches!(
                    error,
                    ConnectionError::UnexpectedReply {
                        expected: 0x82,
                        actual: 0x85
                    }
                )),
                3 => assert!(matches!(
                    error,
                    ConnectionError::Parse(ParseError::UnexpectedAddress { address: 1 })
                )),
                _ => unreachable!(),
            }
            assert_disposed_by_owner(session, &trace);
        }
    }

    #[test]
    fn device_rejections_preserve_status_and_allow_fresh_commands() {
        let cases: &[(&[u8], u8)] = &[
            (&[0x57, 0xab, 0, 0x82, 1, 0xe5, 0x6a], 0xe5), // Negative normal status.
            (&[0x57, 0xab, 0, 0xc2, 1, 0xe3, 0xa8], 0xe3), // Error response.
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
            assert!(
                matches!(error, TransactionError::Rejected { status } if status == expected_status)
            );
            assert_eq!(trace.borrow().closes, 0);
            // The next scripted step is a new GetInfo command, not a keyboard retry.
            assert_eq!(
                session.transact(Command::GetInfo, &[]).unwrap().command,
                0x81
            );
            assert!(trace.borrow().steps.is_empty());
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
                Err(TransactionError::ConnectionFailed(ConnectionError::Io(_)))
            ));
            assert_disposed_by_owner(session, &trace);
        }
    }
}
