use super::super::{
    extron_sis::{self as sis, Query, Reply},
    scaler::*,
    serial_byte_io::SerialByteIo,
};
use std::{
    collections::VecDeque,
    io,
    time::{Duration, Instant},
};

const MAX_LINE: usize = 512;
const MAX_BYTES: usize = 8192;
const MAX_LINES: usize = 64;

struct StatusSnapshot {
    status: ScalerStatus,
    format_code: u8,
    /// Raw APIX/ALIN, kept separate from restored full TARGET dimensions.
    sampling_dimensions: Option<ScalerDimensions>,
}

/// Each broader scope includes the narrower scopes below it.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pending {
    None,
    Geometry,
    Sampling,
    Source,
}

#[derive(Clone, Copy, Default)]
enum Cached<T> {
    #[default]
    Unread,
    Known(T),
}

#[derive(Default)]
struct Configuration {
    output: Cached<Option<ScalerOutputTiming>>,
    overscan: [Cached<Option<sis::Overscan>>; 4],
}

pub(super) struct Session {
    io: Box<dyn SerialByteIo + Send>,
    bytes: VecDeque<u8>,
    changes: VecDeque<sis::Notification>,
    revision: u64,
    source_revision: u64,
    selection: Option<ScalerInput>,
    pending: Pending,
    status: Option<StatusSnapshot>,
    configuration: Configuration,
    pub identity: ScalerIdentity,
}

impl Session {
    pub fn open(io: Box<dyn SerialByteIo + Send>, deadline: Instant) -> Result<Self, ScalerError> {
        let mut session = Self {
            io,
            bytes: VecDeque::new(),
            changes: VecDeque::new(),
            revision: 0,
            source_revision: 0,
            selection: None,
            pending: Pending::Source,
            status: None,
            configuration: Configuration::default(),
            identity: ScalerIdentity {
                model: "Extron DSC 301 HD".into(),
                part_number: String::new(),
                firmware: String::new(),
                inputs: super::INPUTS,
            },
        };
        // Experimental command boundary before identification. Drain any reply
        // before sending N; this does not establish that the device parser reset.
        log::debug!("Extron TX startup boundary: CR");
        session.write_bytes(b"\r", deadline)?;
        // Bound stale-input draining by both bytes and the caller's overall budget.
        // A quiet interval is stream synchronization, not an intentional query delay.
        let mut count = 0;
        loop {
            check_deadline(deadline)?;
            let quiet = deadline.min(Instant::now() + Duration::from_millis(100));
            let mut buffer = [0; 256];
            match session.io.read(&mut buffer, quiet) {
                Ok(0) => return Err(ScalerError::Disconnected),
                Ok(n) => {
                    count += n;
                    if count > MAX_BYTES {
                        return Err(sis::invalid("startup drain limit"));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::TimedOut => break,
                Err(e) => return Err(e.into()),
            }
        }
        let Reply::Text(part) = session.query(Query::PartNumber, deadline)? else {
            return Err(sis::invalid("part number reply"));
        };
        if part != "60-1253-01" {
            return Err(ScalerError::IncompatibleDevice(part));
        }
        let Reply::Text(firmware) = session.query(Query::Firmware, deadline)? else {
            return Err(sis::invalid("firmware reply"));
        };
        session.identity.part_number = part;
        session.identity.firmware = firmware;
        if session.query(Query::EnableNotifications, deadline)? != Reply::NotificationsEnabled {
            return Err(sis::invalid("notification mode acknowledgement"));
        }
        Ok(session)
    }

    fn remember(&mut self, change: sis::Notification) -> Result<(), ScalerError> {
        if change.change_hint().is_none() {
            return Ok(());
        }
        let scope = match change {
            sis::Notification::OutputRate(code) => {
                let timing = sis::output_timing(code)?;
                self.configuration.output = Cached::Known(timing);
                if let Some(snapshot) = &mut self.status {
                    snapshot.status.output_timing = timing;
                }
                Pending::Geometry
            }
            sis::Notification::Aspect { input, .. } => {
                if self.selection.is_none_or(|selected| selected == input) {
                    Pending::Geometry
                } else {
                    Pending::None
                }
            }
            sis::Notification::Overscan { format, mode } => {
                self.configuration.overscan[usize::from(format - 1)] = Cached::Known(Some(mode));
                if self.pending == Pending::Source
                    || self
                        .status
                        .as_ref()
                        .is_some_and(|s| s.format_code == format)
                {
                    Pending::Sampling
                } else {
                    Pending::None
                }
            }
            sis::Notification::InputChanged(_) | sis::Notification::Reconfigured => {
                self.source_revision = self.source_revision.wrapping_add(1);
                self.selection = match change {
                    sis::Notification::InputChanged(input) => Some(input),
                    _ => None,
                };
                if let Some(snapshot) = &mut self.status {
                    if let Some(input) = self.selection {
                        snapshot.status.selected_input = input;
                    }
                    snapshot.status.signal = None;
                    snapshot.status.vertical_hz = None;
                }
                Pending::Source
            }
            sis::Notification::AutoImage | sis::Notification::SamplingChanged => Pending::Sampling,
            sis::Notification::GeometryChanged => Pending::Geometry,
            _ => Pending::None,
        };
        self.invalidate(scope);
        // One latest value per parameter/input/format keeps the queue bounded,
        // even for a notification flood with continuously changing values.
        if let Some(previous) = self
            .changes
            .iter_mut()
            .find(|previous| previous.same_parameter(change))
        {
            *previous = change;
        } else {
            self.changes.push_back(change);
        }
        Ok(())
    }

    fn invalidate(&mut self, scope: Pending) {
        if scope == Pending::None {
            return;
        }
        self.revision = self.revision.wrapping_add(1);
        self.pending = self.pending.max(scope);
        if let Some(snapshot) = &mut self.status {
            snapshot.status.geometry = None;
            if scope >= Pending::Sampling {
                snapshot.status.input_dimensions = None;
                snapshot.sampling_dimensions = None;
            }
        }
    }

    fn take_change(&mut self) -> Option<ScalerChange> {
        let hint = self.changes.pop_front()?.change_hint()?;
        // Public hints coalesce too; private invalidations retain the required
        // scope even when several setting notifications share one public hint.
        self.changes
            .retain(|change| change.change_hint() != Some(hint));
        Some(hint)
    }

    fn line(&mut self, deadline: Instant, received: &mut usize) -> Result<String, ScalerError> {
        loop {
            check_deadline(deadline)?;
            if let Some(end) = self.bytes.iter().position(|&b| b == b'\n') {
                if end == 0 || self.bytes[end - 1] != b'\r' {
                    return Err(sis::invalid("expected CRLF"));
                }
                if end > MAX_LINE {
                    return Err(sis::invalid("line too long"));
                }
                let mut line: Vec<_> = self.bytes.drain(..=end).collect();
                line.truncate(end - 1);
                // The copyright banner may contain a non-UTF8 copyright byte.
                if line.windows(9).any(|w| w == b"Copyright") {
                    return Ok(String::new());
                }
                let line = String::from_utf8(line).map_err(|_| sis::invalid("non-UTF8 reply"))?;
                log::debug!("Extron RX: {line:?}");
                return Ok(line);
            }
            if self.bytes.len() > MAX_LINE {
                return Err(sis::invalid("line too long"));
            }
            let mut buffer = [0; 256];
            let n = self.io.read(&mut buffer, deadline)?;
            if n == 0 {
                return Err(ScalerError::Disconnected);
            }
            *received += n;
            if *received > MAX_BYTES {
                return Err(sis::invalid("receive budget exceeded"));
            }
            self.bytes.extend(&buffer[..n]);
        }
    }

    fn drain_buffered(
        &mut self,
        deadline: Instant,
        received: &mut usize,
    ) -> Result<(), ScalerError> {
        // Any bytes already buffered precede this command. Only notifications
        // or banners can legitimately remain from the previous transaction.
        let mut lines = 0;
        while !self.bytes.is_empty() {
            lines += 1;
            if lines > MAX_LINES {
                return Err(sis::invalid("pending line budget exceeded"));
            }
            let line = self.line(deadline, received)?;
            if line.is_empty() {
                continue;
            }
            if let Some(change) = sis::change(&line)? {
                self.remember(change)?;
            } else {
                return Err(sis::invalid(format!(
                    "unsolicited reply before command: {line}"
                )));
            }
        }
        Ok(())
    }

    fn query(&mut self, query: Query, deadline: Instant) -> Result<Reply, ScalerError> {
        let mut received = 0;
        self.drain_buffered(deadline, &mut received)?;
        let command = query.command();
        log::debug!(
            "Extron TX {query:?}: {:?}",
            String::from_utf8_lossy(&command)
        );
        self.write_bytes(&command, deadline)?;
        for _ in 0..MAX_LINES {
            let line = self.line(deadline, &mut received)?;
            if line.is_empty() {
                continue;
            }
            if let Some(code) = sis::rejection(&line) {
                return Err(ScalerError::Rejected(code));
            }
            // Match this query's grammar before classifying other known lines as
            // notifications, including tagged replies to unrelated settings.
            match query.parse(&line) {
                Ok(reply) => return Ok(reply),
                Err(error) => {
                    if let Some(event) = sis::change(&line)? {
                        self.remember(event)?;
                    } else {
                        return Err(error);
                    }
                }
            }
        }
        Err(sis::invalid("too many lines before reply"))
    }

    fn write_bytes(&mut self, bytes: &[u8], deadline: Instant) -> Result<(), ScalerError> {
        let mut offset = 0;
        while offset < bytes.len() {
            check_deadline(deadline)?;
            let n = self.io.write(&bytes[offset..], deadline)?;
            if n == 0 {
                return Err(ScalerError::Disconnected);
            }
            offset += n;
        }
        Ok(())
    }

    fn ensure_revision(&self, revision: u64) -> Result<(), ScalerError> {
        if self.revision == revision {
            Ok(())
        } else {
            Err(ScalerError::ChangedDuringQuery)
        }
    }

    /// Finish the reply before rejecting an interrupted refresh, so the stream
    /// remains aligned. Also apply trailing buffered events before publication.
    fn refresh_reply(
        &mut self,
        query: Query,
        revision: u64,
        deadline: Instant,
    ) -> Result<Reply, ScalerError> {
        self.drain_buffered(deadline, &mut 0)?;
        self.ensure_revision(revision)?;
        let reply = self.query(query, deadline)?;
        self.drain_buffered(deadline, &mut 0)?;
        self.ensure_revision(revision)?;
        Ok(reply)
    }

    fn number(
        &mut self,
        query: Query,
        revision: u64,
        deadline: Instant,
    ) -> Result<u16, ScalerError> {
        match self.refresh_reply(query, revision, deadline)? {
            Reply::Number(n) => Ok(n),
            _ => Err(sis::invalid("expected numeric reply")),
        }
    }

    fn optional_number(
        &mut self,
        query: Query,
        revision: u64,
        deadline: Instant,
    ) -> Result<Option<u16>, ScalerError> {
        match self.number(query, revision, deadline) {
            Ok(n) => Ok(Some(n)),
            Err(ScalerError::Rejected(14 | 17)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    pub fn status(&self) -> Option<&ScalerStatus> {
        self.status.as_ref().map(|snapshot| &snapshot.status)
    }

    pub fn check_signal(&mut self, deadline: Instant) -> Result<ScalerSignalCheck, ScalerError> {
        let revision = self.source_revision;
        let Reply::Signals(signals) = self.query(Query::Signals, deadline)? else {
            return Err(sis::invalid("expected signal flags"));
        };
        self.drain_buffered(deadline, &mut 0)?;
        let sampled_at = Instant::now();
        let signal = self
            .status
            .as_mut()
            .filter(|snapshot| {
                self.source_revision == revision
                    && self.selection == Some(snapshot.status.selected_input)
            })
            .map(|snapshot| {
                let input = snapshot.status.selected_input;
                let present = signals[usize::from(input.number() - 1)];
                let changed = snapshot
                    .status
                    .signal
                    .is_none_or(|old| old.present != present);
                snapshot.status.signal = Some(ScalerSignalObservation {
                    present,
                    sampled_at,
                });
                (ScalerInputSignal { input, present }, changed)
            });
        if let Some((observation, true)) = signal {
            // Absence needs no timing reads. Presence return needs source timing,
            // reusing this 0LS result when selection remains the same.
            self.invalidate(if observation.present {
                Pending::Source
            } else {
                Pending::Sampling
            });
            if let Some(snapshot) = &mut self.status {
                snapshot.status.vertical_hz = None;
            }
        }
        Ok(ScalerSignalCheck {
            signal: signal.map(|(signal, _)| signal),
            sampled_at,
        })
    }

    fn output(
        &mut self,
        revision: u64,
        deadline: Instant,
    ) -> Result<Option<ScalerOutputTiming>, ScalerError> {
        if let Cached::Known(timing) = self.configuration.output {
            return Ok(timing);
        }
        let timing = sis::output_timing(self.number(Query::Output, revision, deadline)?)?;
        self.configuration.output = Cached::Known(timing);
        Ok(timing)
    }

    fn overscan(
        &mut self,
        format: u8,
        revision: u64,
        deadline: Instant,
    ) -> Result<Option<sis::Overscan>, ScalerError> {
        let index = usize::from(format - 1);
        if let Cached::Known(mode) = self.configuration.overscan[index] {
            return Ok(mode);
        }
        let mode = self
            .optional_number(Query::Overscan(format), revision, deadline)?
            .map(sis::overscan)
            .transpose()?;
        self.configuration.overscan[index] = Cached::Known(mode);
        Ok(mode)
    }

    pub fn refresh(&mut self, deadline: Instant) -> Result<(), ScalerError> {
        self.pending = Pending::Source;
        self.refresh_observations(deadline, true).map(|_| ())
    }

    pub fn refresh_pending(&mut self, deadline: Instant) -> Result<bool, ScalerError> {
        self.refresh_observations(deadline, false)
    }

    fn refresh_observations(
        &mut self,
        deadline: Instant,
        force_signal: bool,
    ) -> Result<bool, ScalerError> {
        self.drain_buffered(deadline, &mut 0)?;
        let scope = self.pending;
        if scope == Pending::None {
            return Ok(false);
        }
        let revision = self.revision;
        let (mut status, format_code, mut sampling_dimensions) = if scope == Pending::Source {
            let Reply::Information(info) =
                self.refresh_reply(Query::Information, revision, deadline)?
            else {
                return Err(sis::invalid("expected general information"));
            };
            self.selection = Some(info.input);
            if let Some(snapshot) = &mut self.status
                && (snapshot.status.selected_input != info.input
                    || snapshot.format_code != info.format_code)
            {
                snapshot.status.selected_input = info.input;
                snapshot.status.signal = None;
                snapshot.status.input_dimensions = None;
                snapshot.sampling_dimensions = None;
                snapshot.status.vertical_hz = None;
                snapshot.status.geometry = None;
            }
            let signal = self
                .status
                .as_ref()
                .filter(|old| old.status.selected_input == info.input)
                .and_then(|old| old.status.signal)
                .filter(|_| !force_signal);
            let signal = if let Some(signal) = signal {
                signal
            } else {
                let Reply::Signals(signals) =
                    self.refresh_reply(Query::Signals, revision, deadline)?
                else {
                    return Err(sis::invalid("expected signal flags"));
                };
                ScalerSignalObservation {
                    present: signals[usize::from(info.input.number() - 1)],
                    sampled_at: Instant::now(),
                }
            };
            (
                ScalerStatus {
                    selected_input: info.input,
                    signal: Some(signal),
                    input_dimensions: None,
                    vertical_hz: signal.present.then_some(info.vertical_hz).flatten(),
                    output_timing: None,
                    geometry: None,
                    sampled_at: Instant::now(),
                },
                info.format_code,
                None,
            )
        } else if let Some(snapshot) = &self.status {
            (
                snapshot.status.clone(),
                snapshot.format_code,
                snapshot.sampling_dimensions,
            )
        } else {
            return Err(sis::invalid("refresh scope without source context"));
        };
        let present = status.signal.is_some_and(|signal| signal.present);
        if present && scope >= Pending::Sampling {
            let width =
                self.optional_number(Query::Width(status.selected_input), revision, deadline)?;
            let height =
                self.optional_number(Query::Height(status.selected_input), revision, deadline)?;
            sampling_dimensions = match (width, height) {
                (Some(width), Some(height)) if width > 0 && height > 0 => {
                    Some(ScalerDimensions { width, height })
                }
                _ => None,
            };
        }
        status.output_timing = self.output(revision, deadline)?;
        status.geometry = if present {
            let image = match self.refresh_reply(Query::Image, revision, deadline) {
                Ok(Reply::Image(image)) => (image.width > 0 && image.height > 0).then_some(image),
                Err(ScalerError::Rejected(14 | 17)) => None,
                Err(e) => return Err(e),
                _ => return Err(sis::invalid("expected image rectangle")),
            };
            let overscan = self.overscan(format_code, revision, deadline)?;
            status.input_dimensions =
                super::geometry::source_dimensions(sampling_dimensions, overscan);
            super::geometry::target_geometry(
                sampling_dimensions,
                status.output_timing,
                image,
                overscan,
            )
        } else {
            None
        };
        self.ensure_revision(revision)?;
        if scope == Pending::Source {
            status.sampled_at = Instant::now();
        }
        self.status = Some(StatusSnapshot {
            status,
            format_code,
            sampling_dimensions,
        });
        self.pending = Pending::None;
        Ok(scope == Pending::Source || present)
    }

    pub fn wait_for_change(
        &mut self,
        deadline: Instant,
    ) -> Result<Option<ScalerChange>, ScalerError> {
        if let Some(change) = self.take_change() {
            return Ok(Some(change));
        }
        let mut received = 0;
        for _ in 0..MAX_LINES {
            let line = match self.line(deadline, &mut received) {
                Ok(line) => line,
                // Idle timeout is healthy. Keep any partial line for the next call.
                Err(ScalerError::Timeout) => return Ok(None),
                Err(e) => return Err(e),
            };
            if line.is_empty() {
                continue;
            }
            if let Some(change) = sis::change(&line)? {
                self.remember(change)?;
                if let Some(change) = self.take_change() {
                    return Ok(Some(change));
                }
                continue;
            }
            return Err(sis::invalid(line));
        }
        Err(sis::invalid("idle line budget exceeded"))
    }
}

fn check_deadline(deadline: Instant) -> Result<(), ScalerError> {
    if Instant::now() >= deadline {
        Err(ScalerError::Timeout)
    } else {
        Ok(())
    }
}
