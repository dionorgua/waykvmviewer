//! CH9329 connection setup and ordinary transactions.
//! USB-string replies align startup traffic; bounded padding recovers stuck requests.

use super::ch9329_io::Ch9329Io;
use super::ch9329_protocol::{Command, EncodeError, ParseError, Reply, ReplyParser, encode};
use std::io;
use std::time::{Duration, Instant};

/// Default transaction timeout and minimum timeout for initial GetInfo verification.
pub const DEFAULT_TRANSACTION_TIMEOUT: Duration = Duration::from_secs(3);

/// Per-operation budget for USB-string barriers and stream recovery steps.
const RECOVERY_TIMEOUT: Duration = Duration::from_millis(1000);

/// Idle timeout per read while draining startup and trailing barrier replies.
const DRAIN_READ_TIMEOUT: Duration = Duration::from_millis(100);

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

enum PrefixOutcome {
    Aligned,
    Exhausted,
}

/// Startup probes can recover alignment failures without replaying input.
enum ProbeOutcome {
    Aligned,
    NeedsRecovery(ConnectionError),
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

    fn synchronize(&mut self) -> Result<(), SessionCreationError> {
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

    /// Sends one empty-payload reboot request and waits for its acceptance ACK.
    /// Consumes this session, releasing its I/O on both success and failure.
    /// Success does not mean USB recovery or boot completion. Firmware can reboot
    /// before replying; timeout or disconnect leaves acceptance uncertain.
    /// Never retry the request automatically. Recovery requires a fresh session.
    pub fn reboot(mut self) -> Result<(), TransactionError> {
        self.transact(Command::Reboot, &[]).map(|_| ())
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
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    const INFO: &[u8] = &[0x57, 0xab, 0, 0x81, 8, 1, 1, 0, 6, 0, 0, 0, 0, 0x93];
    const ACK: &[u8] = &[0x57, 0xab, 0, 0x82, 1, 0, 0x85];

    enum Step {
        Write(Vec<u8>, io::Result<usize>),
        Read(io::Result<Vec<u8>>),
    }

    #[derive(Default)]
    struct Trace {
        steps: VecDeque<Step>,
        deadlines: Vec<Instant>,
        closes: usize,
    }

    struct FakeIo(Rc<RefCell<Trace>>);

    impl FakeIo {
        fn copy_input(bytes: &mut [u8], result: io::Result<Vec<u8>>) -> io::Result<usize> {
            let input = result?;
            bytes[..input.len()].copy_from_slice(&input);
            Ok(input.len())
        }
    }

    impl Ch9329Io for FakeIo {
        fn write(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<usize> {
            let mut trace = self.0.borrow_mut();
            trace.deadlines.push(deadline);
            match trace.steps.pop_front().expect("Unexpected write") {
                Step::Write(expected, result) => {
                    assert_eq!(bytes, expected);
                    result
                }
                Step::Read(_) => panic!("Expected read, received write"),
            }
        }

        fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> io::Result<usize> {
            let mut trace = self.0.borrow_mut();
            trace.deadlines.push(deadline);
            match trace.steps.pop_front().expect("Unexpected read") {
                Step::Read(result) => Self::copy_input(bytes, result),
                Step::Write(_, _) => panic!("Expected write, received read"),
            }
        }
    }

    impl Drop for FakeIo {
        fn drop(&mut self) {
            self.0.borrow_mut().closes += 1;
        }
    }

    fn session(steps: Vec<Step>) -> (Ch9329Session, Rc<RefCell<Trace>>) {
        let trace = Rc::new(RefCell::new(Trace {
            steps: steps.into(),
            ..Trace::default()
        }));
        let session = Ch9329Session::from_open_io(
            Box::new(FakeIo(Rc::clone(&trace))),
            Duration::from_secs(60),
        )
        .unwrap();
        (session, trace)
    }

    fn write(packet: &[u8]) -> Step {
        Step::Write(packet.to_vec(), Ok(packet.len()))
    }

    fn read(packet: &[u8]) -> Step {
        Step::Read(Ok(packet.to_vec()))
    }

    fn keyboard_request() -> Vec<u8> {
        vec![0x57, 0xab, 0, 2, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0x0c]
    }

    fn assert_disposed_by_owner(session: Ch9329Session, trace: &Rc<RefCell<Trace>>) {
        assert_eq!(trace.borrow().closes, 0);
        drop(session);
        assert_eq!(trace.borrow().closes, 1);
    }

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
