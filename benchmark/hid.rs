//! HID loopback and visual end-to-end latency/tracking benchmark (`benchmark hid`).

use crate::{
    capture::WindowScreencast,
    capture_timing::{CapturePhase, CaptureReport, TimingStats},
    injection_timing::{InjectionReport, InjectionTiming},
    measurement::{Stats, jitter_delay, phase_jitter_delay, print_summary_labeled},
    progress_control::ProgressCommand,
    quality::{self, ChunkScore, ChunkStatus, Decision, QualityOptions},
    raw::{Input, RawLog},
    visual::{PassiveReport, VisualHandle, VisualStatsSnapshot, spawn_visual_worker},
};
use ashpd::desktop::{
    Session,
    remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions},
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
};
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSetRef, EventType, InputEvent, KeyCode,
    SynchronizationCode, raw_stream::RawDevice,
};
use gstreamer::glib;
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, fcntl},
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use std::{
    collections::BTreeSet,
    fmt::Write as _,
    future::Future,
    io,
    os::fd::{AsFd, AsRawFd, OwnedFd},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use waykvmviewer::{
    device::{Device, Subsystem},
    discovery::discover,
    hardware::{
        Ch9329HidTransport,
        ch9329_session::DEFAULT_TRANSACTION_TIMEOUT,
        hid_connection::HidConnection,
        hid_transport::{
            ABSOLUTE_COORDINATE_MAX, AbsoluteMouseReport, HidTransport, KeyboardReport,
            MouseButtons,
        },
    },
    hid_key::HidKey,
};

const MAX_BATCH_EVENTS: usize = 256;
const EVENT_CHANNEL_CAPACITY: usize = 16_384;
const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(50);
const EVDEV_QUIET_WINDOW: Duration = Duration::from_millis(100);
const VISUAL_QUIET_WINDOW: Duration = Duration::from_millis(250);
const KEY_HOLD: Duration = Duration::from_millis(20);
const PROGRESS_SETTLE: Duration = Duration::from_millis(500);
const EVDEV_TRANSITION_TIMEOUT: Duration = Duration::from_secs(1);
const VISUAL_TRANSITION_TIMEOUT: Duration = Duration::from_secs(2);
const FOCUS_TIMEOUT: Duration = Duration::from_secs(60);
const PORTAL_TIMEOUT: Duration = Duration::from_secs(120);
const ABS_SCALE: f64 = ABSOLUTE_COORDINATE_MAX as f64;
const ABS_ARRIVAL_TOLERANCE: f64 = 32.0;
const MIN_CALIBRATED_SPAN: f64 = 200.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidBackend {
    Direct,
    Portal,
    Visual,
}

impl HidBackend {
    fn uses_portal(self) -> bool {
        matches!(self, Self::Portal | Self::Visual)
    }

    fn timing(self) -> ObserverTiming {
        match self {
            Self::Direct | Self::Portal => ObserverTiming {
                quiet_window: EVDEV_QUIET_WINDOW,
                transition_timeout: EVDEV_TRANSITION_TIMEOUT,
            },
            Self::Visual => ObserverTiming {
                quiet_window: VISUAL_QUIET_WINDOW,
                transition_timeout: VISUAL_TRANSITION_TIMEOUT,
            },
        }
    }
}

#[derive(Clone, Copy)]
struct ObserverTiming {
    quiet_window: Duration,
    transition_timeout: Duration,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidOptions {
    pub quality: QualityOptions,
    pub diagnostic_only: bool,
    pub diagnostic_s: u64,
    pub capture_drop_pct: u8,
    pub capture_wait_s: u64,
    pub backend: HidBackend,
    pub host: Option<PathBuf>,
    pub targets: Vec<PathBuf>,
    pub trials: usize,
    pub duration_ms: u64,
    pub move_durations_ms: Vec<u64>,
    pub move_repeats: usize,
    pub hz: u32,
    pub passive_s: u64,
    pub json: Option<PathBuf>,
}

#[derive(Clone)]
struct SummarySeries {
    label: &'static str,
    status: &'static str,
    planned: usize,
    attempted: usize,
    timeouts: usize,
    samples: Vec<Duration>,
}

impl SummarySeries {
    fn print(&self) {
        print_summary_labeled(
            self.label,
            self.status,
            self.planned,
            self.attempted,
            self.timeouts,
            &self.samples,
        );
    }
}

pub fn run(options: HidOptions) -> io::Result<()> {
    if options.diagnostic_only {
        return run_diagnostic(&options);
    }
    let raw = RawLog::new(options.json.is_some());
    let timing = options.backend.timing();
    // Locals drop in reverse declaration order: `target` first (stopping any
    // PipeWire GStreamer pipeline), then `sender` (RemoteDesktop session), then
    // the standalone capture ScreenCast session.
    let _screencast: Option<WindowScreencast>;
    let mut sender: Sender;
    let mut target: TargetStream;
    let mut progress = TargetProgress::default();
    let mut setup_result = Ok(());
    match options.backend {
        HidBackend::Direct => {
            _screencast = None;
            let evdev = TargetStream::start_evdev(&options.targets, timing, raw.clone())?;
            sender = Sender::new(
                SenderBackend::Direct(DirectSender::open(options.host.as_deref())?),
                raw.clone(),
            );
            target = evdev;
            sender.reset()?;
            target.drain_until_quiet()?;
        }
        HidBackend::Portal => {
            _screencast = None;
            let evdev = TargetStream::start_evdev(&options.targets, timing, raw.clone())?;
            sender = Sender::new(SenderBackend::Portal(PortalSender::open()?), raw.clone());
            target = evdev;
            eprintln!(
                "Portal ready. Focus the KVM client window (ensure it is unoccluded) and press Space to start (60-second timeout)..."
            );
            target.wait_key_tap(KeyCode::KEY_SPACE, FOCUS_TIMEOUT)?;
            target.drain_until_quiet()?;
        }
        HidBackend::Visual => {
            sender = Sender::new(SenderBackend::Portal(PortalSender::open()?), raw.clone());
            eprintln!(
                "Select the target/viewer window, or Share region around its entire binary panel (keep the viewer fixed and visible; 120-second timeout)..."
            );
            let mut screencast = WindowScreencast::open_visual(&AtomicBool::new(false))?;
            let (fd, node) = screencast.take_pipewire()?;
            match screencast.size() {
                Some((width, height)) => {
                    eprintln!("Capture window stream {node} size: {width}x{height}")
                }
                None => eprintln!("Capture window stream {node} size: unknown"),
            }
            _screencast = Some(screencast);
            target = TargetStream::start_visual(fd, node, timing, raw.clone())?;
            eprintln!(
                "Portal ready. Run benchmark-target on target, focus the window (ensure it is unoccluded), and press Space to start (60-second timeout)..."
            );
            target.wait_key_tap(KeyCode::KEY_SPACE, FOCUS_TIMEOUT)?;
            setup_result = (|| {
                target.show_progress(&mut sender, &mut progress, 0)?;
                target.lock_visual_grid()?;
                if let Some(visual) = &target.visual {
                    visual.reset_capture_reference(
                        options.capture_drop_pct,
                        options.quality.capture_timing,
                    )?;
                }
                target.drain_until_quiet()
            })();
        }
    }

    let mut accepted = Measurements::default();
    let mut scenarios = Vec::new();
    let mut outcome = setup_result.and_then(|()| {
        if target.health()?.is_some_and(|h| h.counter.is_none()) {
            eprintln!("Target health monitoring unavailable; using chunk consistency and video freshness checks");
        }
        target.wait_capture_ready(options.capture_wait_s)
    })
        .and_then(|()| {
            run_sequence(
                &options,
                &mut sender,
                &mut target,
                &mut accepted,
                &mut scenarios,
                &mut progress,
            )
        });
    let passive_report =
        if outcome.is_ok() && options.passive_s > 0 && options.backend == HidBackend::Visual {
            match target
                .drain_until_quiet()
                .and_then(|()| target.collect_passive_video(Duration::from_secs(options.passive_s)))
            {
                Ok(report) => report,
                Err(error) => {
                    outcome = Err(error);
                    None
                }
            }
        } else {
            None
        };
    for summary in &accepted.summaries {
        summary.print();
    }
    for (duration_ms, hz, report, tag) in &accepted.moves {
        print_move(*duration_ms, *hz, report, *tag);
    }
    if let Some(ref passive) = passive_report {
        print_passive(passive);
    }
    let capture_report = match target.capture_report() {
        Ok(report) => report,
        Err(error) => {
            if outcome.is_ok() {
                outcome = Err(error);
            }
            None
        }
    };
    if let Some(report) = &capture_report {
        print_capture_report(report);
    }
    let run_error = outcome.as_ref().err().map(ToString::to_string);
    finish_run(
        outcome,
        &scenarios,
        || {
            if let Some(ref path) = options.json {
                write_json(
                    path,
                    &options,
                    &accepted.summaries,
                    Some(&accepted.moves),
                    passive_report.as_ref(),
                    &scenarios,
                    SessionRecording {
                        capture: capture_report.as_ref(),
                        raw: &raw,
                        error: run_error.as_deref(),
                    },
                )?;
            }
            Ok(())
        },
        |succeeded| {
            let reset = sender.reset();
            let signal = target.control_progress(
                &mut sender,
                &mut progress,
                if succeeded {
                    ProgressCommand::Step(9)
                } else {
                    ProgressCommand::Failed
                },
            );
            reset.and(signal)
        },
    )
}

fn finish_run(
    outcome: io::Result<()>,
    scenarios: &[ScenarioReport],
    save: impl FnOnce() -> io::Result<()>,
    finished: impl FnOnce(bool) -> io::Result<()>,
) -> io::Result<()> {
    // Preserve data even for a failed run. A green bar additionally requires
    // all scenarios, passive capture and report saving to have succeeded.
    let result = save().and(outcome).and_then(|()| {
        if scenarios.iter().any(|s| s.selected_attempt.is_none()) {
            Err(io::Error::other("One or more scenarios remained unstable"))
        } else {
            Ok(())
        }
    });
    let signal = finished(result.is_ok());
    match result {
        Ok(()) => signal,
        Err(error) => {
            if let Err(signal_error) = signal {
                log::warn!("Cannot display failed target status: {signal_error}");
            }
            Err(error)
        }
    }
}

#[derive(Debug)]
struct CaptureRateDrop;
impl std::fmt::Display for CaptureRateDrop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("capture frame rate dropped")
    }
}
impl std::error::Error for CaptureRateDrop {}
fn is_capture_rate_drop(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|error| error.is::<CaptureRateDrop>())
}

#[derive(Debug)]
struct CaptureTimingDrop;
impl std::fmt::Display for CaptureTimingDrop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("capture mapping or arrival pacing exceeded budget")
    }
}
impl std::error::Error for CaptureTimingDrop {}
fn is_capture_timing_drop(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|error| error.is::<CaptureTimingDrop>())
}

fn is_retryable_capture(error: &io::Error) -> bool {
    is_capture_rate_drop(error) || is_capture_timing_drop(error)
}

fn run_diagnostic(options: &HidOptions) -> io::Result<()> {
    eprintln!(
        "Select the target/viewer window or Share region around its entire panel; no input access or Space press is required."
    );
    let mut screencast = WindowScreencast::open_visual(&AtomicBool::new(false))?;
    let (fd, node) = screencast.take_pipewire()?;
    let raw = RawLog::new(options.json.is_some());
    let mut target = TargetStream::start_visual(fd, node, options.backend.timing(), raw.clone())?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while target.health()?.is_none_or(|h| h.arrived_at.is_none()) {
        if Instant::now() >= deadline {
            return Err(io::Error::other(
                "No valid visual target panel observed within 10 seconds",
            ));
        }
        target.observe_until((Instant::now() + Duration::from_millis(100)).min(deadline))?;
    }
    target.lock_visual_grid()?;
    if let Some(visual) = &target.visual {
        visual.reset_capture_reference(options.capture_drop_pct, options.quality.capture_timing)?;
    }
    target.begin_capture_scope()?;
    let result = target.collect_passive_video(Duration::from_secs(options.diagnostic_s));
    target.end_capture_scope()?;
    let report = target.capture_report()?;
    if let Some(report) = &report {
        print_capture_report(report);
    }
    if let Some(path) = &options.json {
        write_json(
            path,
            options,
            &[],
            Some(&[]),
            result.as_ref().ok().and_then(Option::as_ref),
            &[],
            SessionRecording {
                capture: report.as_ref(),
                raw: &raw,
                error: result.as_ref().err().map(ToString::to_string).as_deref(),
            },
        )?;
    }
    result?;
    if report.as_ref().is_none_or(|r| r.unique_frames < 2) {
        return Err(io::Error::other(
            "Diagnostic capture observed fewer than two unique target frames",
        ));
    }
    Ok(())
}

fn print_capture_report(report: &CaptureReport) {
    eprintln!(
        "capture duration_s={:.1} frames={} skipped_buffers={} unique_frames={} unique_fps={:.2} mapping_mean_ms={:.3} mapping_max_ms={:.3} processing_mean_ms={:.3} processing_max_ms={:.3} age_samples={} age_unknown={} age_mean_ms={} age_max_ms={} reference_fps={:?} last_window_fps={:?} low_windows={}",
        report.duration_s,
        report.frames,
        report.skipped_buffers,
        report.unique_frames,
        report.unique_fps,
        report.mapping_ms.mean_ms,
        report.mapping_ms.max_ms,
        report.processing_ms.mean_ms,
        report.processing_ms.max_ms,
        report.frame_age_ms.count,
        report.frame_age_unknown,
        if report.frame_age_ms.count > 0 {
            format!("{:.3}", report.frame_age_ms.mean_ms)
        } else {
            "unknown".into()
        },
        if report.frame_age_ms.count > 0 {
            format!("{:.3}", report.frame_age_ms.max_ms)
        } else {
            "unknown".into()
        },
        report.rate.reference_fps,
        report.rate.window_fps,
        report.low_windows
    );
    eprintln!(
        "capture_timing bad_windows={} ready={} window_mapping_ms={:?} window_long_gap_pct={:?}",
        report.bad_timing_windows,
        report.rate.timing.ready,
        report.rate.timing.mapping_mean_ms,
        report.rate.timing.long_gap_pct
    );
}

fn write_capture_report(out: &mut String, report: Option<&CaptureReport>) {
    let Some(report) = report else {
        out.push_str("null");
        return;
    };
    let _ = write!(
        out,
        "{{\"duration_s\": {:.3}, \"frames\": {}, \"skipped_buffers\": {}, \"unique_frames\": {}, \"unique_fps\": {:.3}, \"frame_age_unknown\": {}, \"low_windows\": {}, \"reference_fps\": {}, \"last_window_fps\": {}, \"rate_ready\": {}",
        report.duration_s,
        report.frames,
        report.skipped_buffers,
        report.unique_frames,
        report.unique_fps,
        report.frame_age_unknown,
        report.low_windows,
        report
            .rate
            .reference_fps
            .map_or("null".into(), |fps| format!("{fps:.3}")),
        report
            .rate
            .window_fps
            .map_or("null".into(), |fps| format!("{fps:.3}")),
        report.rate.ready
    );
    let _ = write!(
        out,
        ", \"bad_timing_windows\": {}, \"timing_ready\": {}",
        report.bad_timing_windows, report.rate.timing.ready
    );
    for (name, value) in [
        ("window_mapping_ms", report.rate.timing.mapping_mean_ms),
        ("window_long_gap_pct", report.rate.timing.long_gap_pct),
    ] {
        let _ = write!(
            out,
            ", \"{name}\": {}",
            value.map_or("null".into(), |v| format!("{v:.3}"))
        );
    }
    for (name, stats) in [
        ("arrival_interval_ms", report.interval_ms),
        ("mapping_ms", report.mapping_ms),
        ("processing_ms", report.processing_ms),
        ("pipeline_frame_age_ms", report.frame_age_ms),
    ] {
        let _ = write!(out, ", \"{name}\": ");
        write_timing_stats(out, stats);
    }
    let _ = write!(
        out,
        ", \"start_ms\": {:.3}, \"end_ms\": {:.3}, \"transport\": \"dmabuf_linear_rgb\"",
        report.start_ms, report.end_ms
    );
    out.push_str(", \"size\": ");
    if let Some((width, height)) = report.size {
        let _ = write!(out, "{{\"width\": {width}, \"height\": {height}}}");
    } else {
        out.push_str("null");
    }
    if let Some(timeline) = &report.timeline {
        let _ = write!(
            out,
            ", \"timeline\": {{\"duration_ms\": {:.3}, \"columns\": [\"t_ms\", \"unique\", \"mapping_ms\", \"processing_ms\", \"skipped\"], \"samples\": [",
            timeline.duration_ms
        );
        for (index, sample) in timeline.samples.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "[{:.3},{},{:.3},{:.3},{}]",
                sample.t_ms, sample.unique, sample.mapping_ms, sample.processing_ms, sample.skipped
            );
        }
        out.push_str("], \"phases\": [");
        for (index, phase) in timeline.phases.iter().enumerate() {
            if index > 0 {
                out.push(',');
            }
            let _ = write!(
                out,
                "{{\"phase\": \"{}\", \"start_ms\": {:.3}, \"end_ms\": {:.3}}}",
                phase.phase.as_str(),
                phase.start_ms,
                phase.end_ms
            );
        }
        out.push_str("]}");
    }
    out.push('}');
}

fn write_timing_stats(out: &mut String, stats: TimingStats) {
    if stats.count == 0 {
        out.push_str("null");
    } else {
        let _ = write!(
            out,
            "{{\"count\": {}, \"mean\": {:.3}, \"max\": {:.3}}}",
            stats.count, stats.mean_ms, stats.max_ms
        );
    }
}

fn write_injection_report(out: &mut String, report: Option<InjectionReport>) {
    let Some(report) = report else {
        out.push_str("null");
        return;
    };
    let _ = write!(
        out,
        "{{\"valid\": {}, \"missed_deadlines\": {}, \"short_intervals\": {}, \"slow_sends\": {}",
        !report.failed(),
        report.missed_deadlines,
        report.short_intervals,
        report.slow_sends
    );
    for (name, stats) in [
        ("deadline_lateness_ms", report.deadline_lateness_ms),
        ("interval_ms", report.interval_ms),
        ("send_ms", report.send_ms),
    ] {
        let _ = write!(out, ", \"{name}\": ");
        write_timing_stats(out, stats);
    }
    out.push('}');
}

type MoveResult = (u64, u32, MoveReport, Option<(usize, usize)>);
type MoveResults = Vec<MoveResult>;

#[derive(Clone, Default)]
struct Measurements {
    summaries: Vec<SummarySeries>,
    moves: MoveResults,
}

impl Measurements {
    /// Equal weight for chunks, and for movements within a chunk, rather than
    /// treating correlated per-frame movement observations as independent.
    fn means(&self) -> Vec<f64> {
        if !self.summaries.is_empty() {
            self.summaries
                .iter()
                .filter_map(|series| {
                    Stats::from_durations_ms(&series.samples).map(|stats| stats.mean)
                })
                .collect()
        } else {
            let means: Vec<_> = self
                .moves
                .iter()
                .filter_map(|m| Stats::from_durations_ms(&m.2.latencies).map(|stats| stats.mean))
                .collect();
            Stats::from_values(&means)
                .map(|stats| vec![stats.mean])
                .unwrap_or_default()
        }
    }

    fn append(&mut self, other: &Self) {
        for series in &other.summaries {
            if let Some(existing) = self.summaries.iter_mut().find(|s| s.label == series.label) {
                existing.planned += series.planned;
                existing.attempted += series.attempted;
                existing.timeouts += series.timeouts;
                existing.samples.extend_from_slice(&series.samples);
            } else {
                self.summaries.push(series.clone());
            }
        }
        self.moves.extend(other.moves.iter().cloned());
    }

    fn delivery_pct(&self) -> Option<f64> {
        if self.moves.is_empty() {
            return None;
        }
        let mut sum = 0.0;
        for (_, _, report, _) in &self.moves {
            if report.sent == 0 {
                return None;
            }
            let delivered = report
                .visual
                .map_or(report.matched as f64, |v| v.target_moves as f64);
            sum += delivered / report.sent as f64 * 100.0;
        }
        Some(sum / self.moves.len() as f64)
    }

    fn medians(&self) -> Vec<f64> {
        if !self.summaries.is_empty() {
            if self.summaries.iter().any(|s| s.samples.len() != s.planned) {
                return Vec::new();
            }
            self.summaries
                .iter()
                .filter_map(|s| Stats::from_durations_ms(&s.samples).map(|s| s.median))
                .collect()
        } else {
            // Give every movement repetition equal weight, irrespective of capture rate.
            if self.moves.iter().any(|m| m.2.latencies.is_empty()) {
                return Vec::new();
            }
            let medians: Vec<_> = self
                .moves
                .iter()
                .filter_map(|m| Stats::from_durations_ms(&m.2.latencies).map(|s| s.median))
                .collect();
            Stats::from_values(&medians)
                .map(|s| vec![s.median])
                .unwrap_or_default()
        }
    }

    fn consistency(&self) -> Vec<f64> {
        // A median of three short sweeps can select either frame-latency mode.
        // Average sweep means instead, retaining equal weight per repetition.
        if self.moves.is_empty() {
            self.medians()
        } else if self.moves.iter().any(|m| m.2.latencies.is_empty()) {
            Vec::new()
        } else {
            self.means()
        }
    }
}

struct ChunkRecord {
    raw_window: Option<usize>,
    error: Option<String>,
    data: Measurements,
    score: ChunkScore,
    health_before: Option<crate::visual::HealthSnapshot>,
    health_after: Option<crate::visual::HealthSnapshot>,
    capture: Option<CaptureReport>,
}

struct ScenarioAttempt {
    status: &'static str,
    chunks: Vec<ChunkRecord>,
    uncertainty: Vec<quality::Uncertainty>,
}

fn chunk_uncertainty(chunks: &[ChunkRecord]) -> Vec<quality::Uncertainty> {
    let means: Vec<_> = chunks
        .iter()
        .filter(|chunk| chunk.score.status == ChunkStatus::Accepted)
        .map(|chunk| chunk.data.means())
        .collect();
    let dimensions = means.first().map_or(0, Vec::len);
    if means.iter().any(|values| values.len() != dimensions) {
        return Vec::new();
    }
    (0..dimensions)
        .filter_map(|i| {
            quality::uncertainty(&means.iter().map(|values| values[i]).collect::<Vec<_>>())
        })
        .collect()
}

struct ScenarioReport {
    name: &'static str,
    duration_ms: Option<u64>,
    selected_attempt: Option<usize>,
    attempts: Vec<ScenarioAttempt>,
}

struct ScenarioOutcome {
    report: ScenarioReport,
    accepted: Option<Measurements>,
    error: Option<io::Error>,
}

/// Hardware-independent orchestration: only a fresh chunk invokes the collector.
fn measure_scenario(
    name: &'static str,
    duration_ms: Option<u64>,
    options: QualityOptions,
    mut collect: impl FnMut() -> (ChunkRecord, Option<io::Error>),
) -> ScenarioOutcome {
    let mut report = ScenarioReport {
        name,
        duration_ms,
        selected_attempt: None,
        attempts: Vec::new(),
    };
    for attempt_index in 0..=options.scenario_retries {
        let mut attempt = ScenarioAttempt {
            status: "unstable",
            chunks: Vec::new(),
            uncertainty: Vec::new(),
        };
        loop {
            let (chunk, error) = collect();
            attempt.chunks.push(chunk);
            if let Some(error) = error {
                attempt.status = "interrupted";
                report.attempts.push(attempt);
                return ScenarioOutcome {
                    report,
                    accepted: None,
                    error: Some(error),
                };
            }
            let mut scores: Vec<_> = attempt
                .chunks
                .iter()
                .map(|c| ChunkScore {
                    latencies_ms: c.score.latencies_ms.clone(),
                    delivery_pct: c.score.delivery_pct,
                    status: c.score.status,
                })
                .collect();
            quality::classify(&mut scores, options);
            let mut decision = quality::decision(&scores, options);
            for (chunk, score) in attempt.chunks.iter_mut().zip(scores) {
                chunk.score = score;
            }
            attempt.uncertainty = chunk_uncertainty(&attempt.chunks);
            if decision == Decision::Complete {
                let precise = !attempt.uncertainty.is_empty()
                    && attempt
                        .uncertainty
                        .iter()
                        .all(|u| u.half_width_ms <= options.uncertainty.as_secs_f64() * 1000.0);
                if !precise {
                    let accepted = attempt
                        .chunks
                        .iter()
                        .filter(|c| c.score.status == ChunkStatus::Accepted)
                        .count();
                    let candidates = attempt
                        .chunks
                        .iter()
                        .filter(|c| c.score.status.is_candidate())
                        .count();
                    decision = if candidates < options.chunks + options.extra_chunks {
                        Decision::Collect
                    } else {
                        attempt.status = "uncertain";
                        Decision::Restart
                    };
                    eprintln!(
                        "scenario={name} accepted_chunks={accepted} uncertainty_half_width_ms={:?} target_ms={} action={decision:?}",
                        attempt
                            .uncertainty
                            .iter()
                            .map(|u| u.half_width_ms)
                            .collect::<Vec<_>>(),
                        options.uncertainty.as_millis()
                    );
                }
            }
            eprintln!(
                "scenario={name} duration_ms={duration_ms:?} attempt={} chunk={} status={}",
                attempt_index + 1,
                attempt.chunks.len(),
                attempt
                    .chunks
                    .last()
                    .map_or("unresolved", |c| c.score.status.as_str())
            );
            match decision {
                Decision::Complete => {
                    attempt.status = "complete";
                    let mut accepted = Measurements::default();
                    for chunk in &attempt.chunks {
                        if chunk.score.status == ChunkStatus::Accepted {
                            accepted.append(&chunk.data);
                        }
                    }
                    let total_moves = accepted.moves.len();
                    for (index, movement) in accepted.moves.iter_mut().enumerate() {
                        movement.3 = Some((index + 1, total_moves));
                    }
                    report.selected_attempt = Some(attempt_index + 1);
                    report.attempts.push(attempt);
                    return ScenarioOutcome {
                        report,
                        accepted: Some(accepted),
                        error: None,
                    };
                }
                Decision::Restart => break,
                Decision::Collect => {}
            }
        }
        report.attempts.push(attempt);
        eprintln!(
            "scenario={name} attempt={} unstable; {}",
            attempt_index + 1,
            if attempt_index < options.scenario_retries {
                "restarting scenario"
            } else {
                "retry limit reached"
            }
        );
    }
    ScenarioOutcome {
        report,
        accepted: None,
        error: None,
    }
}

#[derive(Clone, Copy)]
enum Scenario {
    Key,
    JumpClick,
    Move { duration_ms: u64, repeats: usize },
}

fn collect_chunk(
    scenario: Scenario,
    options: &HidOptions,
    sender: &mut Sender,
    target: &mut TargetStream,
    endpoints: ([f64; 2], [f64; 2]),
) -> (ChunkRecord, Option<io::Error>) {
    let raw_scope = sender.raw.scope("chunk", Instant::now(), None);
    let raw_window = raw_scope.as_ref().ok().and_then(|s| s.id);
    let mut data = Measurements::default();
    let mut health_before = None;
    let mut health_after = None;
    let mut status = ChunkStatus::Pending;
    let mut outcome = (|| -> io::Result<()> {
        let _ = raw_scope
            .as_ref()
            .map_err(|e| io::Error::other(e.to_string()))?;
        target.wait_capture_ready(options.capture_wait_s)?;
        target.begin_capture_scope()?;
        target.drain_until_quiet()?;
        // Settle and establish fresh feedback before the baseline as well as after the chunk.
        let baseline_started = Instant::now();
        target.settle_visual()?;
        health_before = target.health()?;
        if health_before.is_some_and(|h| h.arrived_at.is_none_or(|at| at < baseline_started)) {
            status = ChunkStatus::StaleVideo;
            return Ok(());
        }
        let mut chunk_options = options.clone();
        chunk_options.trials = options.trials.div_ceil(options.quality.chunks);
        let complete = match scenario {
            Scenario::Key => run_key(&chunk_options, sender, target, &mut data.summaries)?,
            Scenario::JumpClick => {
                reset_pointer(sender, target, endpoints.0)?;
                run_click(
                    &chunk_options,
                    sender,
                    target,
                    endpoints.0,
                    endpoints.1,
                    &mut data.summaries,
                )?
                .is_some()
            }
            Scenario::Move {
                duration_ms,
                repeats,
            } => {
                for repeat in 1..=repeats {
                    target.check_capture_rate()?;
                    reset_pointer(sender, target, endpoints.0)?;
                    target.wait_quiet(jitter_delay(repeat))?;
                    let (movement, rate_dropped) = run_move(
                        duration_ms,
                        options.hz,
                        sender,
                        target,
                        endpoints,
                        (repeat, repeats),
                    )?;
                    let injection_failed = movement.injection.is_some_and(InjectionReport::failed);
                    data.moves
                        .push((duration_ms, options.hz, movement, Some((repeat, repeats))));
                    if injection_failed {
                        status = ChunkStatus::InjectionTiming;
                        return Ok(());
                    }
                    if rate_dropped {
                        return Err(io::Error::other(CaptureRateDrop));
                    }
                }
                true
            }
        };
        if !complete {
            return Err(io::Error::other(
                "Input transition was not confirmed; stopping without retrying input",
            ));
        }
        let settling_started = Instant::now();
        target.settle_visual()?;
        health_after = target.health()?;
        status = chunk_health_status(health_before, health_after, settling_started);
        Ok(())
    })();
    let capture = match target.end_capture_scope() {
        Ok(report) => report,
        Err(error) => {
            outcome = Err(error);
            None
        }
    };
    let rate_dropped = outcome.as_ref().err().is_some_and(is_capture_rate_drop)
        || capture.as_ref().is_some_and(|r| r.low_windows > 0);
    let timing_dropped = outcome.as_ref().err().is_some_and(is_capture_timing_drop)
        || capture.as_ref().is_some_and(|r| r.bad_timing_windows > 0);
    let latencies_ms = data.consistency();
    let delivery_pct = data.delivery_pct();
    if outcome
        .as_ref()
        .err()
        .is_some_and(|error| !is_retryable_capture(error))
    {
        status = ChunkStatus::Interrupted;
    } else if status == ChunkStatus::InjectionTiming {
        // An invalid stimulus restarts the whole attempt, independently of
        // capture diagnostics recorded while draining the partial movement.
    } else if timing_dropped {
        status = ChunkStatus::CaptureTimingDrop;
    } else if rate_dropped {
        status = ChunkStatus::CaptureRateDrop;
    } else if (latencies_ms.is_empty() || !data.moves.is_empty() && delivery_pct.is_none())
        && status == ChunkStatus::Pending
    {
        status = ChunkStatus::NoSamples;
    }
    (
        ChunkRecord {
            raw_window,
            error: outcome.as_ref().err().map(ToString::to_string),
            data,
            score: ChunkScore {
                latencies_ms,
                delivery_pct,
                status,
            },
            health_before,
            health_after,
            capture,
        },
        outcome.err().filter(|error| !is_retryable_capture(error)),
    )
}

fn chunk_health_status(
    before: Option<crate::visual::HealthSnapshot>,
    after: Option<crate::visual::HealthSnapshot>,
    settling_started: Instant,
) -> ChunkStatus {
    match (before, after) {
        (Some(before), Some(after))
            if after.changes != before.changes || after.counter != before.counter =>
        {
            ChunkStatus::TargetDisturbed
        }
        (Some(_), Some(after)) if after.arrived_at.is_none_or(|at| at < settling_started) => {
            ChunkStatus::StaleVideo
        }
        _ => ChunkStatus::Pending,
    }
}

fn reset_pointer(sender: &mut Sender, target: &mut TargetStream, p0: [f64; 2]) -> io::Result<()> {
    // Force a position change, including when the previous chunk ended at p0.
    sender.move_abs(0.5)?;
    target.drain_until_quiet()?;
    let start = move_and_settle(sender, target, 0.0, "chunk reset 1/3")?;
    if distance(start, p0) > ABS_ARRIVAL_TOLERANCE {
        return Err(io::Error::other(
            "Pointer did not return to calibrated chunk start",
        ));
    }
    Ok(())
}

fn run_sequence(
    options: &HidOptions,
    sender: &mut Sender,
    target: &mut TargetStream,
    accepted: &mut Measurements,
    scenarios: &mut Vec<ScenarioReport>,
    progress: &mut TargetProgress,
) -> io::Result<()> {
    let mut endpoints = ([0.0; 2], [0.0; 2]);
    let ladder = if options.move_durations_ms.is_empty() {
        vec![options.duration_ms]
    } else {
        options.move_durations_ms.clone()
    };
    let mut plan = vec![
        ("key", None, Scenario::Key),
        ("jump_click", None, Scenario::JumpClick),
    ];
    plan.extend(ladder.into_iter().map(|duration_ms| {
        (
            "move",
            Some(duration_ms),
            Scenario::Move {
                duration_ms,
                repeats: options.move_repeats.div_ceil(options.quality.chunks),
            },
        )
    }));
    let total =
        plan.len() + usize::from(options.backend == HidBackend::Visual && options.passive_s > 0);
    for (index, (name, duration_ms, scenario)) in plan.into_iter().enumerate() {
        if matches!(scenario, Scenario::JumpClick) {
            target.set_capture_phase(CapturePhase::Calibration)?;
            endpoints = calibrate_abs(sender, target)?;
            target.set_capture_phase(CapturePhase::Idle)?;
        }
        let outcome = measure_scenario(name, duration_ms, options.quality, || {
            collect_chunk(scenario, options, sender, target, endpoints)
        });
        if let Some(data) = outcome.accepted {
            accepted.append(&data);
        }
        scenarios.push(outcome.report);
        if let Some(error) = outcome.error {
            return Err(error);
        }
        if scenarios
            .last()
            .is_some_and(|report| report.selected_attempt.is_none())
        {
            target.control_progress(sender, progress, ProgressCommand::Warning)?;
        }
        target.show_progress(
            sender,
            progress,
            TargetProgress::fraction_step(index + 1, total),
        )?;
    }
    Ok(())
}

fn run_key(
    options: &HidOptions,
    sender: &mut Sender,
    target: &mut TargetStream,
    summaries: &mut Vec<SummarySeries>,
) -> io::Result<bool> {
    eprintln!("Starting {} key trials...", options.trials);
    let mut attempted = 0;
    let mut timeouts = 0;
    let mut samples = Vec::with_capacity(options.trials);

    let outcome = (|| -> io::Result<&'static str> {
        for attempt in 0..options.trials {
            target.wait_quiet(jitter_delay(attempt))?;
            target.check_capture_rate()?;

            let _trial = sender.raw.scope("key_trial", Instant::now(), None)?;
            let press_sent_at = Instant::now();
            sender.set_key_a(true)?;
            let Some(press_latency) = target.wait_key(press_sent_at, KeyCode::KEY_A, 1)? else {
                attempted += 1;
                timeouts += 1;
                sender.reset()?;
                if options.backend.uses_portal() {
                    println!(
                        "key_trial={attempted} timeout phase=press; stopping so portal keys are not sent to an unfocused window"
                    );
                    return Ok("press_timeout");
                }
                println!("key_trial={attempted} timeout phase=press");
                target.drain_until_quiet()?;
                continue;
            };

            target.wait_quiet(KEY_HOLD)?;

            let release_sent_at = Instant::now();
            sender.set_key_a(false)?;
            let Some(release_latency) = target.wait_key(release_sent_at, KeyCode::KEY_A, 0)? else {
                attempted += 1;
                timeouts += 1;
                println!(
                    "key_trial={attempted} timeout phase=release; stopping because target did not confirm key release"
                );
                return Ok("release_timeout");
            };

            attempted += 1;
            samples.push(press_latency);
            println!(
                "key_trial={attempted} latency_ms={:.3} release_ms={:.3}",
                press_latency.as_secs_f64() * 1000.0,
                release_latency.as_secs_f64() * 1000.0
            );
        }
        Ok("complete")
    })();

    let status = match &outcome {
        Ok(status) => *status,
        Err(error) if is_capture_rate_drop(error) => "capture_rate_drop",
        Err(error) if is_capture_timing_drop(error) => "capture_timing_drop",
        Err(_) => "interrupted",
    };
    summaries.push(SummarySeries {
        label: "key_summary",
        status,
        planned: options.trials,
        attempted,
        timeouts,
        samples,
    });
    outcome.map(|status| status == "complete")
}

fn run_click(
    options: &HidOptions,
    sender: &mut Sender,
    target: &mut TargetStream,
    p0: [f64; 2],
    p1: [f64; 2],
    summaries: &mut Vec<SummarySeries>,
) -> io::Result<Option<f64>> {
    eprintln!("Starting {} jump+click trials...", options.trials);

    let mut current_u = 0.0;
    let mut attempted = 0;
    let mut jump_timeouts = 0;
    let mut click_timeouts = 0;
    let mut jump_samples = Vec::with_capacity(options.trials);
    let mut click_samples = Vec::with_capacity(options.trials);

    let outcome = (|| -> io::Result<&'static str> {
        for attempt in 0..options.trials {
            target.wait_quiet(jitter_delay(attempt))?;
            target.check_capture_rate()?;

            let next_u = if current_u < 0.5 { 1.0 } else { 0.0 };
            let expected_pos = if next_u > 0.5 { p1 } else { p0 };
            let _trial = sender.raw.scope("jump_click_trial", Instant::now(), None)?;
            let jump_sent_at = Instant::now();
            sender.move_abs(next_u)?;
            current_u = next_u;

            let Some(jump_latency) = target.wait_abs_near(jump_sent_at, expected_pos)? else {
                attempted += 1;
                jump_timeouts += 1;
                click_timeouts += 1;
                if options.backend.uses_portal() {
                    println!(
                        "click_trial={attempted} timeout phase=jump; stopping because target did not reach calibrated position"
                    );
                    return Ok("jump_timeout");
                }
                println!("click_trial={attempted} timeout phase=jump");
                target.drain_until_quiet()?;
                continue;
            };

            // Jump feedback arrives at a video-frame boundary. Dither again
            // here so that the click is not locked to that boundary plus 20 ms.
            target.wait_quiet(KEY_HOLD + phase_jitter_delay())?;

            let press_sent_at = Instant::now();
            sender.set_left_button(true)?;
            let Some(click_latency) = target.wait_key(press_sent_at, KeyCode::BTN_LEFT, 1)? else {
                attempted += 1;
                click_timeouts += 1;
                sender.reset()?;
                if options.backend.uses_portal() {
                    println!(
                        "click_trial={attempted} timeout phase=click; stopping so portal clicks are not sent to another window"
                    );
                    return Ok("click_timeout");
                }
                println!("click_trial={attempted} timeout phase=click");
                target.drain_until_quiet()?;
                continue;
            };

            target.wait_quiet(KEY_HOLD)?;

            let release_sent_at = Instant::now();
            sender.set_left_button(false)?;
            let Some(release_latency) = target.wait_key(release_sent_at, KeyCode::BTN_LEFT, 0)?
            else {
                attempted += 1;
                click_timeouts += 1;
                println!(
                    "click_trial={attempted} timeout phase=release; stopping because target did not confirm button release"
                );
                return Ok("release_timeout");
            };

            attempted += 1;
            jump_samples.push(jump_latency);
            click_samples.push(click_latency);
            println!(
                "click_trial={attempted} jump_ms={:.3} click_ms={:.3} release_ms={:.3}",
                jump_latency.as_secs_f64() * 1000.0,
                click_latency.as_secs_f64() * 1000.0,
                release_latency.as_secs_f64() * 1000.0
            );
        }
        Ok("complete")
    })();

    let status = match &outcome {
        Ok(status) => *status,
        Err(error) if is_capture_rate_drop(error) => "capture_rate_drop",
        Err(error) if is_capture_timing_drop(error) => "capture_timing_drop",
        Err(_) => "interrupted",
    };
    summaries.push(SummarySeries {
        label: "jump_summary",
        status,
        planned: options.trials,
        attempted,
        timeouts: jump_timeouts,
        samples: jump_samples,
    });
    summaries.push(SummarySeries {
        label: "click_summary",
        status,
        planned: options.trials,
        attempted,
        timeouts: click_timeouts,
        samples: click_samples,
    });
    outcome.map(|status| (status == "complete").then_some(current_u))
}

fn run_move(
    duration_ms: u64,
    hz: u32,
    sender: &mut Sender,
    target: &mut TargetStream,
    endpoints: ([f64; 2], [f64; 2]),
    progress: (usize, usize),
) -> io::Result<(MoveReport, bool)> {
    let (p0, p1) = endpoints;
    let (trial_num, total_trials) = progress;
    let duration = Duration::from_millis(duration_ms);
    let interval = Duration::from_secs_f64(1.0 / f64::from(hz));
    let expected_steps = ((duration_ms as usize) * (hz as usize)) / 1_000 + 4;
    let mut sent = Vec::with_capacity(expected_steps);
    let mut received = Vec::with_capacity(expected_steps);

    if total_trials > 1 {
        eprintln!(
            "[{trial_num}/{total_trials}] Moving 1/3 -> 2/3 over {duration_ms} ms at {hz} Hz...",
        );
    } else {
        eprintln!("Moving 1/3 -> 2/3 over {duration_ms} ms at {hz} Hz...");
    }

    target.check_capture_rate()?;
    let visual_before = target.visual_stats();
    let t0 = Instant::now();
    let movement_scope =
        sender
            .raw
            .scope("movement", t0, Some((p0, p1, duration.as_micros() as u64)))?;
    let mut next_rate_check = t0 + Duration::from_millis(100);
    let mut rate_dropped = false;
    let mut injection = InjectionTiming::new(interval);
    let mut step: u32 = 1;
    loop {
        if Instant::now() >= next_rate_check {
            match target.check_capture_rate() {
                Ok(()) => next_rate_check = Instant::now() + Duration::from_millis(100),
                Err(error) if is_retryable_capture(&error) => {
                    rate_dropped = true;
                    break;
                }
                Err(error) => return Err(error),
            }
        }
        target.drain_abs_nonblocking(t0, &mut received)?;
        let next_tick = t0 + interval.saturating_mul(step);
        let now = Instant::now();
        if now < next_tick {
            thread::sleep(next_tick - now);
        }
        let sent_at = Instant::now();
        if !injection.before_send(next_tick, sent_at) {
            break;
        }
        let u = (sent_at.duration_since(t0).as_secs_f64() / duration.as_secs_f64()).min(1.0);
        sender.move_abs(u)?;
        injection.after_send(sent_at, Instant::now());
        sent.push(SentMove { u, sent_at });
        if u >= 1.0 || injection.report.failed() {
            break;
        }
        step = step.saturating_add(1);
    }

    drop(movement_scope);
    target.collect_abs_until_quiet(t0, &mut received)?;
    let visual = visual_before
        .zip(target.visual_stats())
        .map(|(before, after)| after.delta_since(before));
    let mut report = analyze_move(t0, duration, p0, p1, &sent, &received);
    report.visual = visual;
    report.injection = Some(injection.report);
    if injection.report.failed() {
        eprintln!(
            "Movement stimulus invalid: missed_deadlines={} short_intervals={} slow_sends={} lateness_max_ms={:.3} send_max_ms={:.3}; restarting scenario attempt",
            injection.report.missed_deadlines,
            injection.report.short_intervals,
            injection.report.slow_sends,
            injection.report.deadline_lateness_ms.max_ms,
            injection.report.send_ms.max_ms
        );
    }
    Ok((report, rate_dropped))
}

fn print_move(duration_ms: u64, hz: u32, report: &MoveReport, trial_tag: Option<(usize, usize)>) {
    let skipped_pct = if report.sent == 0 {
        0.0
    } else {
        (report.skipped as f64 / report.sent as f64) * 100.0
    };
    let tag = match trial_tag {
        Some((i, n)) => format!(" trial={i}/{n}"),
        None => String::new(),
    };
    println!(
        "move{tag} status=complete duration_ms={duration_ms} hz={hz} sent={} received={} matched={} skipped={} skipped_pct={skipped_pct:.1}",
        report.sent, report.received, report.matched, report.skipped
    );
    match Stats::from_durations_ms(&report.latencies) {
        None => {
            println!("move_latency{tag} min_ms=n/a mean_ms=n/a median_ms=n/a p95_ms=n/a max_ms=n/a")
        }
        Some(stats) => println!(
            "move_latency{tag} min_ms={:.3} mean_ms={:.3} median_ms={:.3} p95_ms={:.3} max_ms={:.3}",
            stats.min, stats.mean, stats.median, stats.p95, stats.max
        ),
    }
    match Stats::from_values(&report.distances) {
        None => println!(
            "move_distance{tag} unit=abs4095 mean=n/a median=n/a p95=n/a max=n/a peak_before_update_max=n/a"
        ),
        Some(stats) => println!(
            "move_distance{tag} unit=abs4095 mean={:.1} median={:.1} p95={:.1} max={:.1} peak_before_update_max={:.1}",
            stats.mean, stats.median, stats.p95, stats.max, report.peak_pre_update_distance
        ),
    }
    if let Some(visual) = report.visual {
        println!(
            "move_visual{tag} target_moves={} target_frames={} captured_frames={} rejected_frames={}",
            visual.target_moves,
            visual.target_frames,
            visual.captured_frames,
            visual.rejected_frames
        );
    }
}

fn print_passive(report: &PassiveReport) {
    let dropped_pct = if report.target_frames == 0 {
        0.0
    } else {
        (report.dropped_frames as f64 / report.target_frames as f64) * 100.0
    };
    println!(
        "passive_video duration_s={:.1} target_frames={} captured_frames={} missing={} ({:.2}%) duplicates={} min_ms={:.3} mean_ms={:.3} median_ms={:.3} p95_ms={:.3} max_ms={:.3}",
        report.duration_s,
        report.target_frames,
        report.captured_frames,
        report.dropped_frames,
        dropped_pct,
        report.duplicate_frames,
        report.min_interval_ms,
        report.mean_interval_ms,
        report.median_interval_ms,
        report.p95_interval_ms,
        report.max_interval_ms,
    );
}

struct SessionRecording<'a> {
    capture: Option<&'a CaptureReport>,
    raw: &'a RawLog,
    error: Option<&'a str>,
}

fn write_json(
    path: &Path,
    options: &HidOptions,
    summaries: &[SummarySeries],
    moves: Option<&[MoveResult]>,
    passive: Option<&PassiveReport>,
    scenarios: &[ScenarioReport],
    recording: SessionRecording<'_>,
) -> io::Result<()> {
    let mut out = String::new();
    let backend_str = match options.backend {
        HidBackend::Direct => "direct",
        HidBackend::Portal => "portal",
        HidBackend::Visual => "visual",
    };
    out.push_str("{\n");
    let _ = writeln!(out, "  \"version\": 3,");
    let _ = writeln!(out, "  \"backend\": \"{backend_str}\",");
    let _ = writeln!(out, "  \"trials\": {},", options.trials);
    let _ = writeln!(out, "  \"hz\": {},", options.hz);
    let _ = writeln!(out, "  \"passive_s\": {},", options.passive_s);

    let _ = writeln!(
        out,
        "  \"quality\": {{\"chunks\": {}, \"bad_chunks\": {}, \"scenario_retries\": {}, \"threshold_ms\": {}, \"delivery_threshold_pct\": {}, \"extra_chunks\": {}, \"uncertainty_ms\": {}, \"capture_map_ms\": {}, \"capture_gap_pct\": {}}},",
        options.quality.chunks,
        options.quality.bad_chunks,
        options.quality.scenario_retries,
        options.quality.threshold.as_millis(),
        options.quality.delivery_threshold_pct,
        options.quality.extra_chunks,
        options.quality.uncertainty.as_millis(),
        options.quality.capture_timing.mapping_ms,
        options.quality.capture_timing.gap_pct
    );
    let _ = writeln!(
        out,
        "  \"mode\": \"{}\",",
        if options.diagnostic_only {
            "diagnostic"
        } else {
            "benchmark"
        }
    );
    let _ = writeln!(out, "  \"diagnostic_s\": {},", options.diagnostic_s);
    let _ = writeln!(out, "  \"capture_drop_pct\": {},", options.capture_drop_pct);
    let _ = writeln!(out, "  \"capture_wait_s\": {},", options.capture_wait_s);
    out.push_str("  \"capture\": ");
    write_capture_report(&mut out, recording.capture);
    out.push_str(",\n");
    write_measurements(&mut out, summaries, moves, passive);
    out.push_str(",\n  \"run_error\": ");
    if let Some(error) = recording.error {
        crate::raw::write_string(&mut out, error);
    } else {
        out.push_str("null");
    }
    out.push_str(",\n  \"raw\": ");
    recording.raw.write_json(&mut out)?;
    write_scenarios(&mut out, scenarios);
    out.push_str("}\n");

    std::fs::write(path, out)?;
    eprintln!("Wrote benchmark results to {}", path.display());
    Ok(())
}

fn write_measurements(
    out: &mut String,
    summaries: &[SummarySeries],
    moves: Option<&[MoveResult]>,
    passive: Option<&PassiveReport>,
) {
    out.push_str("  \"series\": {\n");
    for (i, series) in summaries.iter().enumerate() {
        let comma = if i + 1 < summaries.len() { "," } else { "" };
        let name = match series.label {
            "key_summary" => "key",
            "jump_summary" => "jump",
            "click_summary" => "click",
            other => other,
        };
        let _ = writeln!(out, "    \"{name}\": {{");
        let _ = writeln!(out, "      \"status\": \"{}\",", series.status);
        let _ = writeln!(out, "      \"planned\": {},", series.planned);
        let _ = writeln!(out, "      \"attempted\": {},", series.attempted);
        let _ = writeln!(out, "      \"successful\": {},", series.samples.len());
        let _ = writeln!(out, "      \"timeouts\": {},", series.timeouts);
        if let Some(stats) = Stats::from_durations_ms(&series.samples) {
            let _ = writeln!(out, "      \"stats\": {{");
            let _ = writeln!(out, "        \"min\": {:.3},", stats.min);
            let _ = writeln!(out, "        \"mean\": {:.3},", stats.mean);
            let _ = writeln!(out, "        \"median\": {:.3},", stats.median);
            let _ = writeln!(out, "        \"p95\": {:.3},", stats.p95);
            let _ = writeln!(out, "        \"max\": {:.3}", stats.max);
            out.push_str("      },\n");
        } else {
            out.push_str("      \"stats\": null,\n");
        }
        out.push_str("      \"samples_ms\": [");
        for (j, sample) in series.samples.iter().enumerate() {
            if j > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "{:.3}", sample.as_secs_f64() * 1000.0);
        }
        out.push_str("]\n");
        let _ = writeln!(out, "    }}{comma}");
    }
    out.push_str("  },\n");

    out.push_str("  \"moves\": [");
    if let Some(moves) = moves {
        if !moves.is_empty() {
            out.push('\n');
        }
        for (i, (duration_ms, hz, report, tag)) in moves.iter().enumerate() {
            let comma = if i + 1 < moves.len() { "," } else { "" };
            let (repeat, total_repeats) = tag.unwrap_or((1, 1));
            let skipped_pct = if report.sent == 0 {
                0.0
            } else {
                (report.skipped as f64 / report.sent as f64) * 100.0
            };
            out.push_str("    {\n");
            let _ = writeln!(out, "      \"duration_ms\": {duration_ms},");
            let _ = writeln!(out, "      \"hz\": {hz},");
            let _ = writeln!(out, "      \"repeat\": {repeat},");
            let _ = writeln!(out, "      \"total_repeats\": {total_repeats},");
            let _ = writeln!(out, "      \"sent\": {},", report.sent);
            let _ = writeln!(out, "      \"received\": {},", report.received);
            let _ = writeln!(out, "      \"matched\": {},", report.matched);
            let _ = writeln!(out, "      \"skipped\": {},", report.skipped);
            let _ = writeln!(out, "      \"skipped_pct\": {:.1},", skipped_pct);
            out.push_str("      \"injection\": ");
            write_injection_report(out, report.injection);
            out.push_str(",\n");

            if let Some(stats) = Stats::from_durations_ms(&report.latencies) {
                let _ = writeln!(out, "      \"latency_stats\": {{");
                let _ = writeln!(out, "        \"min\": {:.3},", stats.min);
                let _ = writeln!(out, "        \"mean\": {:.3},", stats.mean);
                let _ = writeln!(out, "        \"median\": {:.3},", stats.median);
                let _ = writeln!(out, "        \"p95\": {:.3},", stats.p95);
                let _ = writeln!(out, "        \"max\": {:.3}", stats.max);
                out.push_str("      },\n");
            } else {
                out.push_str("      \"latency_stats\": null,\n");
            }

            if let Some(stats) = Stats::from_values(&report.distances) {
                let _ = writeln!(out, "      \"distance_stats\": {{");
                let _ = writeln!(out, "        \"mean\": {:.1},", stats.mean);
                let _ = writeln!(out, "        \"median\": {:.1},", stats.median);
                let _ = writeln!(out, "        \"p95\": {:.1},", stats.p95);
                let _ = writeln!(out, "        \"max\": {:.1},", stats.max);
                let _ = writeln!(
                    out,
                    "        \"peak_before_update_max\": {:.1}",
                    report.peak_pre_update_distance
                );
                out.push_str("      },\n");
            } else {
                out.push_str("      \"distance_stats\": null,\n");
            }

            if let Some(visual) = report.visual {
                let _ = writeln!(out, "      \"visual\": {{");
                let _ = writeln!(out, "        \"target_moves\": {},", visual.target_moves);
                let _ = writeln!(out, "        \"target_frames\": {},", visual.target_frames);
                let _ = writeln!(
                    out,
                    "        \"captured_frames\": {},",
                    visual.captured_frames
                );
                let _ = writeln!(
                    out,
                    "        \"rejected_frames\": {}",
                    visual.rejected_frames
                );
                out.push_str("      },\n");
            } else {
                out.push_str("      \"visual\": null,\n");
            }

            out.push_str("      \"samples_ms\": [");
            for (j, sample) in report.latencies.iter().enumerate() {
                if j > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "{:.3}", sample.as_secs_f64() * 1000.0);
            }
            out.push_str("]\n");

            let _ = writeln!(out, "    }}{comma}");
        }
        if !moves.is_empty() {
            out.push_str("  ");
        }
    }
    out.push(']');

    if let Some(passive) = passive {
        out.push_str(",\n");
        let dropped_pct = if passive.target_frames == 0 {
            0.0
        } else {
            (passive.dropped_frames as f64 / passive.target_frames as f64) * 100.0
        };
        out.push_str("  \"passive_video\": {\n");
        let _ = writeln!(out, "    \"duration_s\": {:.3},", passive.duration_s);
        let _ = writeln!(out, "    \"target_frames\": {},", passive.target_frames);
        let _ = writeln!(out, "    \"captured_frames\": {},", passive.captured_frames);
        let _ = writeln!(out, "    \"dropped_frames\": {},", passive.dropped_frames);
        let _ = writeln!(
            out,
            "    \"duplicate_frames\": {},",
            passive.duplicate_frames
        );
        let _ = writeln!(out, "    \"dropped_pct\": {dropped_pct:.2},");
        let _ = writeln!(out, "    \"rejected_frames\": {},", passive.rejected_frames);
        out.push_str("    \"interval_stats\": {\n");
        let _ = writeln!(out, "      \"min\": {:.3},", passive.min_interval_ms);
        let _ = writeln!(out, "      \"max\": {:.3},", passive.max_interval_ms);
        let _ = writeln!(out, "      \"mean\": {:.3},", passive.mean_interval_ms);
        let _ = writeln!(out, "      \"median\": {:.3},", passive.median_interval_ms);
        let _ = writeln!(out, "      \"p95\": {:.3}", passive.p95_interval_ms);
        out.push_str("    },\n");
        out.push_str("    \"samples\": [");
        if !passive.samples.is_empty() {
            out.push('\n');
        }
        for (i, s) in passive.samples.iter().enumerate() {
            let comma = if i + 1 < passive.samples.len() {
                ","
            } else {
                ""
            };
            let _ = writeln!(
                out,
                "      {{\"t_ms\": {:.3}, \"seq\": {}}}{comma}",
                s.t_ms, s.seq
            );
        }
        if !passive.samples.is_empty() {
            out.push_str("    ");
        }
        out.push_str("]\n");
        out.push_str("  }\n");
    } else {
        out.push('\n');
    }
}

fn write_scenarios(out: &mut String, scenarios: &[ScenarioReport]) {
    out.push_str(",\n  \"scenarios\": [\n");
    for (index, scenario) in scenarios.iter().enumerate() {
        if index > 0 {
            out.push_str(",\n");
        }
        let _ = writeln!(
            out,
            "    {{\"name\": \"{}\", \"duration_ms\": {}, \"selected_attempt\": {}, \"status\": \"{}\", \"attempts\": [",
            scenario.name,
            scenario
                .duration_ms
                .map_or("null".into(), |d| d.to_string()),
            scenario
                .selected_attempt
                .map_or("null".into(), |a| a.to_string()),
            if scenario.selected_attempt.is_some() {
                "complete"
            } else {
                scenario.attempts.last().map_or("unstable", |a| a.status)
            }
        );
        for (attempt_index, attempt) in scenario.attempts.iter().enumerate() {
            if attempt_index > 0 {
                out.push_str(",\n");
            }
            let _ = writeln!(
                out,
                "      {{\"attempt\": {}, \"status\": \"{}\", \"uncertainty\": [",
                attempt_index + 1,
                attempt.status
            );
            for (index, u) in attempt.uncertainty.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                let metric = if scenario.name == "jump_click" {
                    ["jump", "click"].get(index).copied().unwrap_or("unknown")
                } else {
                    scenario.name
                };
                let _ = write!(
                    out,
                    "{{\"metric\": \"{}\", \"method\": \"chunk_means_t95\", \"chunks\": {}, \"mean_ms\": {:.3}, \"half_width_ms\": {:.3}}}",
                    metric, u.chunks, u.mean_ms, u.half_width_ms
                );
            }
            out.push_str("], \"chunks\": [\n");
            for (chunk_index, chunk) in attempt.chunks.iter().enumerate() {
                if chunk_index > 0 {
                    out.push_str(",\n");
                }
                let _ = writeln!(
                    out,
                    "        {{\"chunk\": {}, \"status\": \"{}\",",
                    chunk_index + 1,
                    chunk.score.status.as_str()
                );
                let _ = writeln!(
                    out,
                    "          \"raw_window\": {},",
                    chunk.raw_window.map_or("null".into(), |v| v.to_string())
                );
                out.push_str("          \"error\": ");
                if let Some(error) = &chunk.error {
                    crate::raw::write_string(out, error);
                } else {
                    out.push_str("null");
                }
                out.push_str(",\n");
                out.push_str("          \"medians_ms\": [");
                for (i, value) in chunk.data.medians().iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{value:.3}");
                }
                out.push_str("],\n");
                let metric = if chunk.data.moves.is_empty() {
                    "median"
                } else {
                    "mean_of_movement_means"
                };
                let _ = write!(
                    out,
                    "          \"consistency_metric\": \"{metric}\", \"consistency_ms\": ["
                );
                for (i, value) in chunk.score.latencies_ms.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{value:.3}");
                }
                out.push_str("],\n");
                let _ = writeln!(
                    out,
                    "          \"delivery_pct\": {},",
                    chunk
                        .score
                        .delivery_pct
                        .map_or("null".into(), |value| format!("{value:.3}"))
                );
                for (name, snapshot) in [
                    ("health_before", chunk.health_before),
                    ("health_after", chunk.health_after),
                ] {
                    let _ = write!(out, "          \"{name}\": ");
                    if let Some(snapshot) = snapshot {
                        let _ = write!(
                            out,
                            "{{\"counter\": {}, \"changes\": {}}}",
                            snapshot.counter.map_or("null".into(), |v| v.to_string()),
                            snapshot.changes
                        );
                    } else {
                        out.push_str("null");
                    }
                    out.push_str(",\n");
                }
                out.push_str("          \"capture\": ");
                write_capture_report(out, chunk.capture.as_ref());
                out.push_str(",\n");
                write_measurements(out, &chunk.data.summaries, Some(&chunk.data.moves), None);
                out.push_str("        }");
            }
            out.push_str("\n      ]}");
        }
        out.push_str("\n    ]}");
    }
    out.push_str("\n  ]\n");
}

/// Calibrates `(1/3, 1/3)` and `(2/3, 2/3)` in TARGET `0..4095` coordinates and leaves cursor at `p0`.
fn calibrate_abs(
    sender: &mut Sender,
    target: &mut TargetStream,
) -> io::Result<([f64; 2], [f64; 2])> {
    // Nudge to 1/2 first so moving to 1/3 is guaranteed not to be deduplicated.
    sender.move_abs(0.5)?;
    target.drain_until_quiet()?;

    let p0 = move_and_settle(sender, target, 0.0, "top-left 1/3")?;
    let p1 = move_and_settle(sender, target, 1.0, "bottom-right 2/3")?;
    let span = distance(p0, p1);
    if span < MIN_CALIBRATED_SPAN {
        return Err(io::Error::other(format!(
            "Calibrated target span is too small ({span:.1}/4095); ensure KVM client is in absolute mouse mode and unoccluded"
        )));
    }
    let start = move_and_settle(sender, target, 0.0, "start 1/3")?;
    if distance(start, p0) > ABS_ARRIVAL_TOLERANCE {
        return Err(io::Error::other(format!(
            "Target start position ({:.1}, {:.1}) did not return to calibrated p0 ({:.1}, {:.1})",
            start[0], start[1], p0[0], p0[1]
        )));
    }
    eprintln!(
        "Calibrated target ABS: ({:.1}, {:.1}) -> ({:.1}, {:.1}) (span={span:.1}/4095)",
        p0[0], p0[1], p1[0], p1[1]
    );
    Ok((p0, p1))
}

fn move_and_settle(
    sender: &mut Sender,
    target: &mut TargetStream,
    u: f64,
    label: &str,
) -> io::Result<[f64; 2]> {
    let sent_at = Instant::now();
    sender.move_abs(u)?;
    let mut received = Vec::new();
    let Some(first) = target.wait_first_abs(sent_at)? else {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            format!(
                "No target ABS event received for {label}; ensure KVM client is in absolute mouse mode and unoccluded"
            ),
        ));
    };
    received.push(first);
    target.collect_abs_until_quiet(sent_at, &mut received)?;
    Ok(received.last().map_or(first.pos, |sample| sample.pos))
}

#[derive(Clone, Copy, Debug)]
struct SentMove {
    u: f64,
    sent_at: Instant,
}

#[derive(Clone, Copy, Debug)]
struct AbsSample {
    arrived_at: Instant,
    pos: [f64; 2],
}

#[derive(Clone)]
struct MoveReport {
    sent: usize,
    received: usize,
    matched: usize,
    skipped: usize,
    latencies: Vec<Duration>,
    distances: Vec<f64>,
    peak_pre_update_distance: f64,
    visual: Option<VisualStatsSnapshot>,
    injection: Option<InjectionReport>,
}

fn analyze_move(
    t0: Instant,
    duration: Duration,
    p0: [f64; 2],
    p1: [f64; 2],
    sent: &[SentMove],
    received: &[AbsSample],
) -> MoveReport {
    let dx = p1[0] - p0[0];
    let dy = p1[1] - p0[1];
    let span_sq = dx * dx + dy * dy;
    let duration_secs = duration.as_secs_f64();

    let mut prev_pos = p0;
    let mut matched_indices = BTreeSet::new();
    let mut latencies = Vec::with_capacity(received.len());
    let mut distances = Vec::with_capacity(received.len());
    let mut peak_pre_update_distance = 0.0_f64;
    let mut causal_end = 0;

    for sample in received {
        while causal_end < sent.len() && sent[causal_end].sent_at <= sample.arrived_at {
            causal_end += 1;
        }
        if causal_end == 0 || span_sq <= 0.0 {
            continue;
        }
        let u_desired =
            (sample.arrived_at.duration_since(t0).as_secs_f64() / duration_secs).clamp(0.0, 1.0);
        let desired = [p0[0] + dx * u_desired, p0[1] + dy * u_desired];

        peak_pre_update_distance = peak_pre_update_distance.max(distance(desired, prev_pos));
        distances.push(distance(desired, sample.pos));
        prev_pos = sample.pos;

        let u_actual = (((sample.pos[0] - p0[0]) * dx + (sample.pos[1] - p0[1]) * dy) / span_sq)
            .clamp(0.0, 1.0);
        let split = sent[..causal_end].partition_point(|entry| entry.u < u_actual);
        let best_idx = match (split.checked_sub(1), (split < causal_end).then_some(split)) {
            (Some(left), Some(right)) => {
                if (u_actual - sent[left].u).abs() <= (sent[right].u - u_actual).abs() {
                    left
                } else {
                    right
                }
            }
            (Some(left), None) => left,
            (None, Some(right)) => right,
            (None, None) => continue,
        };
        latencies.push(sample.arrived_at.duration_since(sent[best_idx].sent_at));
        matched_indices.insert(best_idx);
    }

    let matched = matched_indices.len();
    MoveReport {
        sent: sent.len(),
        received: latencies.len(),
        matched,
        skipped: sent.len().saturating_sub(matched),
        latencies,
        distances,
        peak_pre_update_distance,
        visual: None,
        injection: None,
    }
}

fn distance(a: [f64; 2], b: [f64; 2]) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

/// Maps `u in [0.0, 1.0]` onto `[1/3, 2/3]` of the full coordinate range.
fn move_fraction(u: f64) -> f64 {
    (1.0 + u.clamp(0.0, 1.0)) / 3.0
}

enum SenderBackend {
    Direct(DirectSender),
    Portal(PortalSender),
}

/// A coarse display, updated only outside measurement scopes. No time estimate
/// or extra work is credited for retries; step 9 is reserved for final success.
#[derive(Default)]
struct TargetProgress {
    last: Option<ProgressCommand>,
}

impl TargetProgress {
    fn fraction_step(completed: usize, total: usize) -> u8 {
        if total == 0 {
            return 0;
        }
        ((completed.min(total) as u128 * 9 / total as u128).min(8)) as u8
    }

    fn control(
        &mut self,
        command: ProgressCommand,
        mut send: impl FnMut(KeyCode, bool) -> io::Result<()>,
        mut wait: impl FnMut(Duration) -> io::Result<()>,
    ) -> io::Result<()> {
        let key = match command {
            ProgressCommand::Warning => KeyCode::KEY_Y,
            ProgressCommand::Failed => KeyCode::KEY_R,
            ProgressCommand::Step(step) => [
                KeyCode::KEY_0,
                KeyCode::KEY_1,
                KeyCode::KEY_2,
                KeyCode::KEY_3,
                KeyCode::KEY_4,
                KeyCode::KEY_5,
                KeyCode::KEY_6,
                KeyCode::KEY_7,
                KeyCode::KEY_8,
                KeyCode::KEY_9,
            ]
            .get(usize::from(step))
            .copied()
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, "Invalid target progress step")
            })?,
        };
        if self.last == Some(command) {
            return Ok(());
        }
        let pressed = send(key, true);
        let held = if pressed.is_ok() {
            wait(KEY_HOLD)
        } else {
            Ok(())
        };
        // Release even when press delivery or the observation wait failed.
        // Do not retry a press whose delivery is uncertain.
        let released = send(key, false);
        pressed?;
        held?;
        released?;
        // Drain legacy/HTML echoes and let the bar propagate through reusable
        // buffers before any scored input or passive observation starts.
        wait(PROGRESS_SETTLE)?;
        self.last = Some(command);
        Ok(())
    }
}

struct Sender {
    backend: SenderBackend,
    raw: RawLog,
}

impl Sender {
    fn new(backend: SenderBackend, raw: RawLog) -> Self {
        Self { backend, raw }
    }
    fn set_key_a(&mut self, pressed: bool) -> io::Result<()> {
        self.raw.submit(Input::Key(KeyCode::KEY_A.0, pressed), || {
            match &mut self.backend {
                SenderBackend::Direct(s) => s.set_key_a(pressed),
                SenderBackend::Portal(s) => s.set_key_a(pressed),
            }
        })
    }
    fn move_abs(&mut self, u: f64) -> io::Result<()> {
        let frac = move_fraction(u);
        let (x, y) = match &self.backend {
            SenderBackend::Direct(_) => {
                let coord = (frac * ABS_SCALE).round();
                (coord, coord)
            }
            SenderBackend::Portal(s) => (frac * s.stream.width, frac * s.stream.height),
        };
        self.raw
            .submit(Input::Move { u, x, y }, || match &mut self.backend {
                SenderBackend::Direct(s) => s.move_abs(u),
                SenderBackend::Portal(s) => s.move_abs(u),
            })
    }
    fn set_left_button(&mut self, pressed: bool) -> io::Result<()> {
        self.raw.submit(
            Input::Key(KeyCode::BTN_LEFT.0, pressed),
            || match &mut self.backend {
                SenderBackend::Direct(s) => s.set_left_button(pressed),
                SenderBackend::Portal(s) => s.set_left_button(pressed),
            },
        )
    }
    fn reset(&mut self) -> io::Result<()> {
        self.raw.submit(Input::Reset, || match &mut self.backend {
            SenderBackend::Direct(s) => s.reset(),
            SenderBackend::Portal(s) => s.reset(),
        })
    }
}

struct DirectSender {
    transport: Ch9329HidTransport,
    last_abs: (u16, u16),
    key_down: bool,
    left_down: bool,
}

impl DirectSender {
    fn open(explicit_host: Option<&Path>) -> io::Result<Self> {
        let device = match explicit_host {
            Some(path) => Device {
                subsystem: Subsystem::Tty,
                devnode: path.to_path_buf(),
                usb: None,
                name: None,
            },
            None => {
                let devices = discover()?;
                select_discovered_host(&devices)?
            }
        };
        let mut transport =
            Ch9329HidTransport::new(DEFAULT_TRANSACTION_TIMEOUT).map_err(io::Error::other)?;
        transport.open(&device).map_err(|error| {
            io::Error::other(format!(
                "Cannot open host {}: {error}",
                device.devnode.display()
            ))
        })?;
        eprintln!("Host: {} (direct CH9329)", device.devnode.display());
        Ok(Self {
            transport,
            last_abs: (2048, 2048),
            key_down: false,
            left_down: false,
        })
    }

    fn set_key_a(&mut self, pressed: bool) -> io::Result<()> {
        if pressed {
            self.key_down = true;
        }
        self.transport
            .send_keyboard(&keyboard_report(pressed))
            .map_err(|error| io::Error::other(error.to_string()))?;
        if !pressed {
            self.key_down = false;
        }
        Ok(())
    }

    fn move_abs(&mut self, u: f64) -> io::Result<()> {
        let coord = (move_fraction(u) * ABS_SCALE).round() as u16;
        self.last_abs = (coord, coord);
        self.send_abs_report(self.left_down)
    }

    fn set_left_button(&mut self, pressed: bool) -> io::Result<()> {
        if pressed {
            self.left_down = true;
        }
        self.send_abs_report(pressed)?;
        if !pressed {
            self.left_down = false;
        }
        Ok(())
    }

    fn send_abs_report(&mut self, left: bool) -> io::Result<()> {
        let report = AbsoluteMouseReport {
            x: self.last_abs.0,
            y: self.last_abs.1,
            buttons: MouseButtons {
                left,
                right: false,
                middle: false,
            },
            wheel: 0,
        };
        self.transport
            .send_absolute_mouse(&report)
            .map_err(|error| io::Error::other(error.to_string()))
    }

    fn reset(&mut self) -> io::Result<()> {
        self.set_key_a(false)?;
        if self.left_down {
            self.set_left_button(false)?;
        }
        Ok(())
    }
}

impl Drop for DirectSender {
    fn drop(&mut self) {
        if self.key_down {
            let _ = self.transport.send_keyboard(&keyboard_report(false));
        }
        if self.left_down {
            let _ = self.send_abs_report(false);
        }
    }
}

fn keyboard_report(pressed: bool) -> KeyboardReport {
    KeyboardReport {
        modifiers: 0,
        keys: [pressed.then_some(HidKey::A), None, None, None, None, None],
    }
}

#[derive(Clone, Copy)]
struct PortalStream {
    node_id: u32,
    width: f64,
    height: f64,
}

struct PortalSender {
    context: glib::MainContext,
    proxy: RemoteDesktop,
    session: Session<RemoteDesktop>,
    stream: PortalStream,
    key_down: Option<KeyCode>,
    left_down: bool,
}

impl PortalSender {
    fn open() -> io::Result<Self> {
        let context = glib::MainContext::new();
        let proxy = block_with_timeout(
            &context,
            PORTAL_TIMEOUT,
            "Timed out connecting to RemoteDesktop portal",
            RemoteDesktop::new(),
        )?;
        let required_devices = DeviceType::Keyboard | DeviceType::Pointer;
        let available = block_with_timeout(
            &context,
            PORTAL_TIMEOUT,
            "Timed out querying RemoteDesktop device types",
            proxy.available_device_types(),
        )?;
        if !available.contains(required_devices) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "RemoteDesktop portal does not support required devices ({required_devices:?}); available={available:?}"
                ),
            ));
        }
        let screencast = block_with_timeout(
            &context,
            PORTAL_TIMEOUT,
            "Timed out connecting to ScreenCast portal",
            Screencast::new(),
        )?;
        let session = block_with_timeout(
            &context,
            PORTAL_TIMEOUT,
            "Timed out creating RemoteDesktop session",
            proxy.create_session(Default::default()),
        )?;
        eprintln!(
            "Select the KVM client window and approve keyboard + pointer access in the portal dialog (120-second timeout)..."
        );
        let setup = block_with_timeout(
            &context,
            PORTAL_TIMEOUT,
            "RemoteDesktop portal dialog did not complete within 120 seconds",
            async {
                proxy
                    .select_devices(
                        &session,
                        SelectDevicesOptions::default().set_devices(Some(required_devices)),
                    )
                    .await?
                    .response()?;
                let sources = screencast.available_source_types().await?;
                if !sources.contains(SourceType::Window) {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "ScreenCast portal does not support window selection",
                    )
                    .into());
                }
                screencast
                    .select_sources(
                        &session,
                        SelectSourcesOptions::default()
                            .set_sources(Some(SourceType::Window.into()))
                            .set_multiple(false)
                            .set_cursor_mode(CursorMode::Hidden),
                    )
                    .await?
                    .response()?;
                proxy
                    .start(&session, None, Default::default())
                    .await?
                    .response()
            },
        );
        let selected = match setup {
            Ok(selected) => selected,
            Err(error) => {
                close_portal_session(&context, &session);
                return Err(error);
            }
        };
        if !selected.devices().contains(required_devices) {
            close_portal_session(&context, &session);
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "RemoteDesktop session did not grant required devices ({required_devices:?}); granted={:?}",
                    selected.devices()
                ),
            ));
        }
        let [stream] = selected.streams() else {
            close_portal_session(&context, &session);
            return Err(io::Error::other(
                "Portal must return exactly one selected window stream",
            ));
        };
        let Some((width, height)) = stream.size().filter(|(w, h)| *w > 0 && *h > 0) else {
            close_portal_session(&context, &session);
            return Err(io::Error::other(format!(
                "Portal window stream {} did not report a valid logical size: {:?}",
                stream.pipe_wire_node_id(),
                stream.size()
            )));
        };
        eprintln!(
            "Portal window stream {} size: {width}x{height}",
            stream.pipe_wire_node_id()
        );
        Ok(Self {
            context,
            proxy,
            session,
            stream: PortalStream {
                node_id: stream.pipe_wire_node_id(),
                width: f64::from(width),
                height: f64::from(height),
            },
            key_down: None,
            left_down: false,
        })
    }

    fn set_key_a(&mut self, pressed: bool) -> io::Result<()> {
        self.set_key(KeyCode::KEY_A, pressed)
    }

    fn set_key(&mut self, key: KeyCode, pressed: bool) -> io::Result<()> {
        if pressed && self.key_down.is_some_and(|held| held != key) {
            return Err(io::Error::other(
                "Cannot overlap target progress and measurement keys",
            ));
        }
        if pressed {
            self.key_down = Some(key);
        }
        let state = key_state(pressed);
        block_with_timeout(
            &self.context,
            EVDEV_TRANSITION_TIMEOUT,
            "Timed out sending key event through RemoteDesktop portal",
            self.proxy.notify_keyboard_keycode(
                &self.session,
                i32::from(key.0),
                state,
                Default::default(),
            ),
        )?;
        if !pressed && self.key_down == Some(key) {
            self.key_down = None;
        }
        Ok(())
    }

    fn move_abs(&mut self, u: f64) -> io::Result<()> {
        let frac = move_fraction(u);
        let x = frac * self.stream.width;
        let y = frac * self.stream.height;
        block_with_timeout(
            &self.context,
            EVDEV_TRANSITION_TIMEOUT,
            "Timed out sending absolute pointer motion through RemoteDesktop portal",
            self.proxy.notify_pointer_motion_absolute(
                &self.session,
                self.stream.node_id,
                x,
                y,
                Default::default(),
            ),
        )
    }

    fn set_left_button(&mut self, pressed: bool) -> io::Result<()> {
        if pressed {
            self.left_down = true;
        }
        let state = key_state(pressed);
        block_with_timeout(
            &self.context,
            EVDEV_TRANSITION_TIMEOUT,
            "Timed out sending pointer button through RemoteDesktop portal",
            self.proxy.notify_pointer_button(
                &self.session,
                i32::from(KeyCode::BTN_LEFT.0),
                state,
                Default::default(),
            ),
        )?;
        if !pressed {
            self.left_down = false;
        }
        Ok(())
    }

    fn reset(&mut self) -> io::Result<()> {
        if let Some(key) = self.key_down {
            self.set_key(key, false)?;
        }
        if self.left_down {
            self.set_left_button(false)?;
        }
        Ok(())
    }
}

impl Drop for PortalSender {
    fn drop(&mut self) {
        if let Some(key) = self.key_down {
            let _ = self.set_key(key, false);
        }
        if self.left_down {
            let _ = self.set_left_button(false);
        }
        close_portal_session(&self.context, &self.session);
    }
}

fn key_state(pressed: bool) -> KeyState {
    if pressed {
        KeyState::Pressed
    } else {
        KeyState::Released
    }
}

fn block_with_timeout<T>(
    context: &glib::MainContext,
    timeout: Duration,
    timeout_message: &str,
    future: impl Future<Output = ashpd::Result<T>>,
) -> io::Result<T> {
    match context.block_on(glib::future_with_timeout(timeout, future)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(io::Error::other(error.to_string())),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            timeout_message.to_owned(),
        )),
    }
}

fn close_portal_session(context: &glib::MainContext, session: &Session<RemoteDesktop>) {
    match context.block_on(glib::future_with_timeout(
        Duration::from_secs(2),
        session.close(),
    )) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => log::debug!("RemoteDesktop session close: {error}"),
        Err(error) => log::warn!("Timed out closing RemoteDesktop session: {error}"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum TargetPayload {
    Key(KeyCode, i32),
    Abs([f64; 2]),
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct TargetEvent {
    pub(crate) arrived_at: Instant,
    pub(crate) payload: TargetPayload,
}

struct TargetStream {
    events: Receiver<TargetEvent>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<io::Result<()>>>,
    visual: Option<VisualHandle>,
    timing: ObserverTiming,
}

impl TargetStream {
    fn start_evdev(
        explicit_targets: &[PathBuf],
        timing: ObserverTiming,
        raw: RawLog,
    ) -> io::Result<Self> {
        let mut target = TargetHid::open(explicit_targets)?;
        if !target.has_abs_node() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "Target has no absolute X/Y input node; check --target or hardware",
            ));
        }
        eprintln!("Target: {}", target.describe_nodes());
        let (sender, events) = mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = thread::Builder::new()
            .name("benchmark-hid-target".into())
            .spawn(move || {
                while !worker_stop.load(Ordering::Relaxed) {
                    let deadline = Instant::now() + WORKER_POLL_INTERVAL;
                    for observed in target.read_batch(deadline)? {
                        raw.event(observed)?;
                        if sender.try_send(observed).is_err() {
                            return Err(io::Error::other(
                                "Target event queue overflowed; results are incomplete",
                            ));
                        }
                    }
                }
                Ok(())
            })?;
        Ok(Self {
            events,
            stop,
            worker: Some(worker),
            visual: None,
            timing,
        })
    }

    fn start_visual(
        fd: OwnedFd,
        node: u32,
        timing: ObserverTiming,
        raw: RawLog,
    ) -> io::Result<Self> {
        let (sender, events) = mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        let stop = Arc::new(AtomicBool::new(false));
        let (worker, visual) = spawn_visual_worker(fd, node, stop.clone(), sender, raw)?;
        Ok(Self {
            events,
            stop,
            worker: Some(worker),
            visual: Some(visual),
            timing,
        })
    }

    fn lock_visual_grid(&self) -> io::Result<()> {
        let handle = self
            .visual
            .as_ref()
            .ok_or_else(|| io::Error::other("Missing visual handle"))?;
        handle.lock_grid()
    }

    fn health(&self) -> io::Result<Option<crate::visual::HealthSnapshot>> {
        self.visual.as_ref().map(VisualHandle::health).transpose()
    }

    fn settle_visual(&mut self) -> io::Result<()> {
        if self.visual.is_some() {
            self.wait_quiet(Duration::from_millis(500))?;
        }
        Ok(())
    }

    fn visual_stats(&self) -> Option<VisualStatsSnapshot> {
        self.visual.as_ref().map(VisualHandle::stats)
    }

    fn capture_report(&self) -> io::Result<Option<CaptureReport>> {
        self.visual
            .as_ref()
            .map(VisualHandle::capture_report)
            .transpose()
    }

    fn begin_capture_scope(&self) -> io::Result<()> {
        if let Some(visual) = &self.visual {
            visual.begin_capture_scope()?;
        }
        Ok(())
    }

    fn end_capture_scope(&self) -> io::Result<Option<CaptureReport>> {
        self.visual
            .as_ref()
            .map(VisualHandle::end_capture_scope)
            .transpose()
            .map(Option::flatten)
    }

    fn observe_until(&mut self, deadline: Instant) -> io::Result<()> {
        while Instant::now() < deadline {
            self.recv_until((Instant::now() + Duration::from_millis(100)).min(deadline))?;
        }
        Ok(())
    }

    fn show_progress(
        &mut self,
        sender: &mut Sender,
        progress: &mut TargetProgress,
        step: u8,
    ) -> io::Result<()> {
        self.control_progress(sender, progress, ProgressCommand::Step(step))
    }

    fn control_progress(
        &mut self,
        sender: &mut Sender,
        progress: &mut TargetProgress,
        command: ProgressCommand,
    ) -> io::Result<()> {
        if self.visual.is_none() {
            return Ok(());
        }
        let SenderBackend::Portal(portal) = &mut sender.backend else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Visual progress requires the portal sender",
            ));
        };
        progress.control(
            command,
            |key, pressed| {
                sender
                    .raw
                    .submit(Input::Key(key.0, pressed), || portal.set_key(key, pressed))
            },
            |duration| self.observe_until(Instant::now() + duration),
        )
    }

    fn check_capture_rate(&self) -> io::Result<()> {
        if let Some(visual) = &self.visual {
            let state = visual.capture_rate()?;
            if !state.timing.ready {
                eprintln!(
                    "Capture timing exceeded budget: mapping_mean_ms={:?} long_gap_pct={:?}",
                    state.timing.mapping_mean_ms, state.timing.long_gap_pct
                );
                return Err(io::Error::other(CaptureTimingDrop));
            }
            if !state.ready {
                return Err(io::Error::other(CaptureRateDrop));
            }
        }
        Ok(())
    }

    fn set_capture_phase(&self, phase: CapturePhase) -> io::Result<()> {
        if let Some(visual) = &self.visual {
            visual.set_capture_phase(phase)?;
        }
        Ok(())
    }

    fn wait_capture_ready(&mut self, wait_s: u64) -> io::Result<()> {
        if self.visual.is_none() {
            return Ok(());
        }
        self.set_capture_phase(CapturePhase::RateWait)?;
        let deadline = Instant::now() + Duration::from_secs(wait_s);
        let mut announced = false;
        loop {
            let state = match &self.visual {
                Some(visual) => visual.capture_rate()?,
                None => return Ok(()),
            };
            if state.ready {
                self.set_capture_phase(CapturePhase::Idle)?;
                if announced {
                    eprintln!(
                        "Capture ready: reference_fps={:?} window_fps={:?} mapping_mean_ms={:?} long_gap_pct={:?}",
                        state.reference_fps,
                        state.window_fps,
                        state.timing.mapping_mean_ms,
                        state.timing.long_gap_pct
                    );
                }
                return Ok(());
            }
            if !announced {
                eprintln!(
                    "Waiting up to {wait_s}s for stable capture rate and timing: reference_fps={:?} window_fps={:?} mapping_mean_ms={:?} long_gap_pct={:?}",
                    state.reference_fps,
                    state.window_fps,
                    state.timing.mapping_mean_ms,
                    state.timing.long_gap_pct
                );
                announced = true;
            }
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "Capture did not stabilize/recover within {wait_s}s: reference_fps={:?} window_fps={:?} mapping_mean_ms={:?} long_gap_pct={:?}; check capture region and host load, or adjust --capture-map-ms / --capture-gap-pct",
                        state.reference_fps,
                        state.window_fps,
                        state.timing.mapping_mean_ms,
                        state.timing.long_gap_pct
                    ),
                ));
            }
            self.observe_until((Instant::now() + Duration::from_millis(100)).min(deadline))?;
        }
    }

    fn collect_passive_video(&mut self, duration: Duration) -> io::Result<Option<PassiveReport>> {
        let Some(ref visual) = self.visual else {
            return Ok(None);
        };
        eprintln!(
            "Observing passive video stream for {:.1}s (no movements or inputs)...",
            duration.as_secs_f64()
        );
        let start_rejected = visual.rejected_frames();
        visual.set_capture_phase(CapturePhase::Passive)?;
        visual.start_passive(duration)?;
        let outcome = (|| {
            self.observe_until(Instant::now() + duration)?;
            self.observe_until(Instant::now() + Duration::from_millis(50))?;
            self.visual
                .as_ref()
                .ok_or_else(|| io::Error::other("Missing visual handle"))?
                .finish_passive(start_rejected)
        })();
        self.set_capture_phase(CapturePhase::Idle)?;
        outcome
    }

    fn recv_until(&mut self, deadline: Instant) -> io::Result<Option<TargetEvent>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        match self.events.recv_timeout(remaining) {
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                self.join()?;
                Err(io::Error::other("Target event reader stopped unexpectedly"))
            }
        }
    }

    fn drain_until_quiet(&mut self) -> io::Result<()> {
        let quiet = self.timing.quiet_window;
        let deadline = Instant::now() + self.timing.transition_timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Target input did not become quiet before starting trial",
                ));
            }
            let quiet_deadline = (now + quiet).min(deadline);
            if self.recv_until(quiet_deadline)?.is_none() && Instant::now() < deadline {
                return Ok(());
            }
        }
    }

    fn wait_first_abs(&mut self, since: Instant) -> io::Result<Option<AbsSample>> {
        let deadline = since + self.timing.transition_timeout;
        while let Some(observed) = self.recv_until(deadline)? {
            if observed.arrived_at < since {
                continue;
            }
            return match observed.payload {
                TargetPayload::Abs(pos) => Ok(Some(AbsSample {
                    arrived_at: observed.arrived_at,
                    pos,
                })),
                TargetPayload::Key(key, value) => Err(io::Error::other(format!(
                    "Unexpected target key/button transition ({key:?}, {value}) during motion"
                ))),
            };
        }
        Ok(None)
    }

    fn collect_abs_until_quiet(
        &mut self,
        since: Instant,
        out: &mut Vec<AbsSample>,
    ) -> io::Result<()> {
        let quiet = self.timing.quiet_window;
        let deadline = Instant::now() + self.timing.transition_timeout;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Target input did not become quiet after motion",
                ));
            }
            let quiet_deadline = (now + quiet).min(deadline);
            match self.recv_until(quiet_deadline)? {
                None if Instant::now() < deadline => return Ok(()),
                None => {}
                Some(observed) if observed.arrived_at >= since => match observed.payload {
                    TargetPayload::Abs(pos) => out.push(AbsSample {
                        arrived_at: observed.arrived_at,
                        pos,
                    }),
                    TargetPayload::Key(key, value) => {
                        return Err(io::Error::other(format!(
                            "Unexpected target key/button transition ({key:?}, {value}) during motion"
                        )));
                    }
                },
                Some(_) => {}
            }
        }
    }

    fn drain_abs_nonblocking(
        &mut self,
        since: Instant,
        out: &mut Vec<AbsSample>,
    ) -> io::Result<()> {
        loop {
            match self.events.try_recv() {
                Ok(observed) => {
                    if observed.arrived_at < since {
                        continue;
                    }
                    match observed.payload {
                        TargetPayload::Abs(pos) => out.push(AbsSample {
                            arrived_at: observed.arrived_at,
                            pos,
                        }),
                        TargetPayload::Key(key, value) => {
                            return Err(io::Error::other(format!(
                                "Unexpected target key/button transition ({key:?}, {value}) during sweep"
                            )));
                        }
                    }
                }
                Err(TryRecvError::Empty) => return Ok(()),
                Err(TryRecvError::Disconnected) => {
                    self.join()?;
                    return Err(io::Error::other("Target event reader stopped unexpectedly"));
                }
            }
        }
    }

    fn wait_key_tap(&mut self, expected: KeyCode, timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now() + timeout;
        let mut saw_press = false;
        while let Some(observed) = self.recv_until(deadline)? {
            match observed.payload {
                TargetPayload::Key(key, 1) if key == expected => saw_press = true,
                TargetPayload::Key(key, 0) if key == expected && saw_press => return Ok(()),
                _ => {}
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Timed out waiting for Space on target; ensure the KVM/target window is focused and visible",
        ))
    }

    fn wait_quiet(&mut self, duration: Duration) -> io::Result<()> {
        let deadline = Instant::now() + duration;
        while let Some(observed) = self.recv_until(deadline)? {
            if let TargetPayload::Key(key, value) = observed.payload {
                return Err(io::Error::other(format!(
                    "Unexpected target key/button transition ({key:?}, {value}) between stimuli"
                )));
            }
        }
        Ok(())
    }

    fn wait_key(
        &mut self,
        sent_at: Instant,
        expected_key: KeyCode,
        expected_value: i32,
    ) -> io::Result<Option<Duration>> {
        let deadline = sent_at + self.timing.transition_timeout;
        while let Some(observed) = self.recv_until(deadline)? {
            if observed.arrived_at < sent_at {
                continue;
            }
            if let TargetPayload::Key(key, value) = observed.payload {
                if key == expected_key && value == expected_value {
                    return Ok(Some(observed.arrived_at.duration_since(sent_at)));
                }
                return Err(io::Error::other(format!(
                    "Unexpected target key/button transition ({key:?}, {value}) while waiting for ({expected_key:?}, {expected_value})"
                )));
            }
        }
        Ok(None)
    }

    fn wait_abs_near(
        &mut self,
        sent_at: Instant,
        expected_pos: [f64; 2],
    ) -> io::Result<Option<Duration>> {
        let deadline = sent_at + self.timing.transition_timeout;
        while let Some(observed) = self.recv_until(deadline)? {
            if observed.arrived_at < sent_at {
                continue;
            }
            match observed.payload {
                TargetPayload::Abs(pos) if distance(pos, expected_pos) <= ABS_ARRIVAL_TOLERANCE => {
                    return Ok(Some(observed.arrived_at.duration_since(sent_at)));
                }
                TargetPayload::Abs(_) => {}
                TargetPayload::Key(key, value) => {
                    return Err(io::Error::other(format!(
                        "Unexpected target key/button transition ({key:?}, {value}) while waiting for ABS move"
                    )));
                }
            }
        }
        Ok(None)
    }

    fn join(&mut self) -> io::Result<()> {
        match self.worker.take() {
            Some(worker) => worker
                .join()
                .map_err(|_| io::Error::other("Target event worker panicked"))?,
            None => Ok(()),
        }
    }
}

impl Drop for TargetStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Err(error) = self.join() {
            log::warn!("Target event shutdown failed: {error}");
        }
    }
}

#[derive(Clone, Debug)]
struct AbsTracker {
    min: [i32; 2],
    span: [f64; 2],
    raw: [i32; 2],
    dirty: bool,
}

impl AbsTracker {
    fn from_axes(axes: &[(AbsoluteAxisCode, AbsInfo)]) -> Option<Self> {
        let (_, x) = axes
            .iter()
            .find(|(code, _)| *code == AbsoluteAxisCode::ABS_X)?;
        let (_, y) = axes
            .iter()
            .find(|(code, _)| *code == AbsoluteAxisCode::ABS_Y)?;
        let span_x = f64::from(x.maximum()) - f64::from(x.minimum());
        let span_y = f64::from(y.maximum()) - f64::from(y.minimum());
        if span_x <= 0.0 || span_y <= 0.0 {
            return None;
        }
        Some(Self {
            min: [x.minimum(), y.minimum()],
            span: [span_x, span_y],
            raw: [x.value(), y.value()],
            dirty: false,
        })
    }

    fn observe(&mut self, event: InputEvent) -> Option<[f64; 2]> {
        match event.event_type() {
            EventType::ABSOLUTE => {
                match AbsoluteAxisCode(event.code()) {
                    AbsoluteAxisCode::ABS_X => {
                        self.raw[0] = event.value();
                        self.dirty = true;
                    }
                    AbsoluteAxisCode::ABS_Y => {
                        self.raw[1] = event.value();
                        self.dirty = true;
                    }
                    _ => {}
                }
                None
            }
            EventType::SYNCHRONIZATION
                if event.code() == SynchronizationCode::SYN_REPORT.0 && self.dirty =>
            {
                self.dirty = false;
                Some([
                    ((f64::from(self.raw[0]) - f64::from(self.min[0])) / self.span[0]) * ABS_SCALE,
                    ((f64::from(self.raw[1]) - f64::from(self.min[1])) / self.span[1]) * ABS_SCALE,
                ])
            }
            _ => None,
        }
    }
}

struct TargetNode {
    path: PathBuf,
    device: RawDevice,
    abs: Option<AbsTracker>,
}

struct TargetHid {
    nodes: Vec<TargetNode>,
}

impl TargetHid {
    fn open(explicit_targets: &[PathBuf]) -> io::Result<Self> {
        let mut nodes = if explicit_targets.is_empty() {
            let devices = discover()?;
            let paths = select_discovered_event_nodes(&devices)?;
            let mut nodes = Vec::new();
            for path in paths {
                let device = open_device(&path)?;
                let abs = read_abs_tracker(&device, &path)?;
                if abs.is_some() || is_keyboard_or_mouse(device.supported_keys()) {
                    nodes.push(TargetNode { path, device, abs });
                } else {
                    log::debug!("Skipping non-keyboard/mouse target node {}", path.display());
                }
            }
            if nodes.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Discovered KVM-Go TARGET has no keyboard or mouse event nodes",
                ));
            }
            nodes
        } else {
            let mut seen = BTreeSet::new();
            let mut nodes = Vec::with_capacity(explicit_targets.len());
            for path in explicit_targets {
                if seen.insert(path.clone()) {
                    let device = open_device(path)?;
                    let abs = read_abs_tracker(&device, path)?;
                    nodes.push(TargetNode {
                        path: path.clone(),
                        device,
                        abs,
                    });
                }
            }
            nodes
        };

        for node in &mut nodes {
            set_nonblocking(&node.device, &node.path)?;
            node.device.grab().map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "Cannot grab {}: {error}; check permissions and close other grabbing clients",
                        node.path.display()
                    ),
                )
            })?;
        }
        Ok(Self { nodes })
    }

    fn has_abs_node(&self) -> bool {
        self.nodes.iter().any(|node| node.abs.is_some())
    }

    fn describe_nodes(&self) -> String {
        self.nodes
            .iter()
            .map(|node| match node.device.name() {
                Some(name) => format!("{} ({name:?})", node.path.display()),
                None => node.path.display().to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn read_batch(&mut self, deadline: Instant) -> io::Result<Vec<TargetEvent>> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(Vec::new());
            }
            let timeout = PollTimeout::try_from(remaining.max(Duration::from_millis(1)))
                .unwrap_or(PollTimeout::MAX);

            let (arrived_at, ready) = {
                let mut descriptors: Vec<_> = self
                    .nodes
                    .iter()
                    .map(|node| PollFd::new(node.device.as_fd(), PollFlags::POLLIN))
                    .collect();
                match poll(&mut descriptors, timeout) {
                    Ok(0) | Err(Errno::EINTR) => continue,
                    Err(error) => {
                        return Err(io::Error::other(format!(
                            "Poll target event nodes: {error}"
                        )));
                    }
                    Ok(_) => {}
                }
                // Stamp arrival immediately on poll wakeup before reading or decoding.
                let arrived_at = Instant::now();
                let mut ready = Vec::new();
                for (index, descriptor) in descriptors.iter().enumerate() {
                    let flags = descriptor.revents().ok_or_else(|| {
                        io::Error::other(format!(
                            "Invalid poll flags for {}",
                            self.nodes[index].path.display()
                        ))
                    })?;
                    if flags
                        .intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!(
                                "Target {} disconnected ({flags:?})",
                                self.nodes[index].path.display()
                            ),
                        ));
                    }
                    if flags.contains(PollFlags::POLLIN) {
                        ready.push(index);
                    }
                }
                (arrived_at, ready)
            };

            let mut batch = Vec::new();
            let mut saw_raw = false;
            for index in ready {
                let node = &mut self.nodes[index];
                match node.device.fetch_events() {
                    Ok(events) => {
                        saw_raw |= append_events(
                            &mut batch,
                            arrived_at,
                            &node.path,
                            &mut node.abs,
                            events,
                        )?;
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) => {
                        return Err(io::Error::new(
                            error.kind(),
                            format!("Read {}: {error}", node.path.display()),
                        ));
                    }
                }
            }
            if !batch.is_empty() {
                return Ok(batch);
            }
            if !saw_raw {
                continue;
            }
        }
    }
}

fn open_device(path: &Path) -> io::Result<RawDevice> {
    RawDevice::open(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Cannot open {}: {error}", path.display()),
        )
    })
}

fn read_abs_tracker(device: &RawDevice, path: &Path) -> io::Result<Option<AbsTracker>> {
    if device.supported_absolute_axes().is_none() {
        return Ok(None);
    }
    let axes: Vec<_> = device
        .get_absinfo()
        .map_err(|error| io::Error::other(format!("Read absinfo for {}: {error}", path.display())))?
        .collect();
    Ok(AbsTracker::from_axes(&axes))
}

fn set_nonblocking(device: &RawDevice, path: &Path) -> io::Result<()> {
    let fd = device.as_raw_fd();
    let flags = fcntl(fd, FcntlArg::F_GETFL).map_err(|error| {
        io::Error::other(format!("Read fd flags for {}: {error}", path.display()))
    })?;
    fcntl(
        fd,
        FcntlArg::F_SETFL(OFlag::from_bits_retain(flags) | OFlag::O_NONBLOCK),
    )
    .map_err(|error| io::Error::other(format!("Set O_NONBLOCK on {}: {error}", path.display())))?;
    Ok(())
}

fn append_events(
    batch: &mut Vec<TargetEvent>,
    arrived_at: Instant,
    path: &Path,
    abs: &mut Option<AbsTracker>,
    events: impl Iterator<Item = InputEvent>,
) -> io::Result<bool> {
    let mut raw_count = 0;
    for event in events {
        raw_count += 1;
        if event.event_type() == EventType::SYNCHRONIZATION
            && event.code() == SynchronizationCode::SYN_DROPPED.0
        {
            return Err(io::Error::other(format!(
                "Target {} dropped kernel events (SYN_DROPPED)",
                path.display()
            )));
        }
        if raw_count > MAX_BATCH_EVENTS {
            return Err(io::Error::other(format!(
                "Target event batch exceeded {MAX_BATCH_EVENTS} raw events"
            )));
        }
        log::debug!("Observed {} {:?}", path.display(), event);
        if let Some((key, value)) = key_transition(event) {
            batch.push(TargetEvent {
                arrived_at,
                payload: TargetPayload::Key(key, value),
            });
        }
        if let Some(tracker) = abs
            && let Some(pos) = tracker.observe(event)
        {
            batch.push(TargetEvent {
                arrived_at,
                payload: TargetPayload::Abs(pos),
            });
        }
    }
    if raw_count == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("EOF while reading {}", path.display()),
        ));
    }
    Ok(true)
}

fn key_transition(event: InputEvent) -> Option<(KeyCode, i32)> {
    if event.event_type() == EventType::KEY && event.value() != 2 {
        Some((KeyCode(event.code()), event.value()))
    } else {
        None
    }
}

fn select_discovered_host(devices: &[Device]) -> io::Result<Device> {
    let candidates = Ch9329HidTransport::find(devices);
    match candidates.as_slice() {
        [] => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No KVM-Go HOST serial device found; connect HOST USB or pass --host /dev/tty...",
        )),
        [device] => Ok((*device).clone()),
        many => {
            let paths: Vec<_> = many.iter().map(|device| &device.devnode).collect();
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Multiple KVM-Go HOST serial devices found ({paths:?}); pass --host explicitly"
                ),
            ))
        }
    }
}

fn select_discovered_event_nodes(devices: &[Device]) -> io::Result<Vec<PathBuf>> {
    let mut syspaths = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for endpoint in Ch9329HidTransport::find_target_inputs(devices) {
        let usb = endpoint.usb.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("TARGET endpoint has no USB identity: {endpoint:?}"),
            )
        })?;
        syspaths.insert(usb.syspath.as_path());
        if is_event_node(&endpoint.devnode) {
            paths.insert(endpoint.devnode.clone());
        }
    }
    if syspaths.len() > 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Multiple KVM-Go TARGET USB devices found ({syspaths:?}); pass --target explicitly"
            ),
        ));
    }
    if paths.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No KVM-Go TARGET event nodes found; connect TARGET USB or pass --target /dev/input/eventX",
        ));
    }
    Ok(paths.into_iter().collect())
}

fn is_event_node(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("event"))
        .is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn is_keyboard_or_mouse(keys: Option<&AttributeSetRef<KeyCode>>) -> bool {
    keys.is_some_and(|keys| keys.contains(KeyCode::KEY_A) || keys.contains(KeyCode::BTN_LEFT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use waykvmviewer::device::{UsbId, UsbIdentity};

    #[derive(Debug, PartialEq, Eq)]
    enum ProgressEvent {
        Key(KeyCode, bool),
        Wait(Duration),
    }

    #[test]
    fn progress_taps_hold_release_and_settle_and_skip_unchanged_steps() {
        let events = std::cell::RefCell::new(Vec::new());
        let mut progress = TargetProgress::default();
        for step in [0, 0, TargetProgress::fraction_step(1, 5), 9] {
            progress
                .control(
                    ProgressCommand::Step(step),
                    |key, pressed| {
                        events.borrow_mut().push(ProgressEvent::Key(key, pressed));
                        Ok(())
                    },
                    |duration| {
                        events.borrow_mut().push(ProgressEvent::Wait(duration));
                        Ok(())
                    },
                )
                .unwrap();
        }
        let expected: Vec<_> = [KeyCode::KEY_0, KeyCode::KEY_1, KeyCode::KEY_9]
            .into_iter()
            .flat_map(|key| {
                [
                    ProgressEvent::Key(key, true),
                    ProgressEvent::Wait(KEY_HOLD),
                    ProgressEvent::Key(key, false),
                    ProgressEvent::Wait(PROGRESS_SETTLE),
                ]
            })
            .collect();
        assert_eq!(*events.borrow(), expected);
        assert_eq!(progress.last, Some(ProgressCommand::Step(9)));
        assert!(
            progress
                .control(
                    ProgressCommand::Step(10),
                    |_, _| panic!("invalid step sent"),
                    |_| panic!("invalid step waited")
                )
                .is_err()
        );
        for total in [1, 5, 6, usize::MAX] {
            assert_eq!(TargetProgress::fraction_step(0, total), 0);
            assert!(TargetProgress::fraction_step(total - 1, total) < 9);
            assert_eq!(TargetProgress::fraction_step(total, total), 8);
        }
        assert_eq!(TargetProgress::fraction_step(1, 0), 0);
    }

    #[test]
    fn progress_always_attempts_release_after_press_or_hold_failures() {
        for fail_press in [false, true] {
            let mut progress = TargetProgress::default();
            let mut sent = Vec::new();
            let mut waits = 0;
            let result = progress.control(
                ProgressCommand::Step(3),
                |key, pressed| {
                    sent.push((key, pressed));
                    if fail_press && pressed {
                        Err(io::Error::other("press failed"))
                    } else {
                        Ok(())
                    }
                },
                |_| {
                    waits += 1;
                    Err(io::Error::other("observation failed"))
                },
            );
            assert!(result.is_err());
            assert_eq!(sent, [(KeyCode::KEY_3, true), (KeyCode::KEY_3, false)]);
            assert_eq!(waits, usize::from(!fail_press));
            assert_eq!(progress.last, None);
        }
        let mut progress = TargetProgress::default();
        assert!(
            progress
                .control(
                    ProgressCommand::Step(3),
                    |_, pressed| {
                        if pressed {
                            Ok(())
                        } else {
                            Err(io::Error::other("release failed"))
                        }
                    },
                    |_| Ok(())
                )
                .is_err()
        );
        assert_eq!(progress.last, None);
    }

    #[test]
    fn warning_and_failure_commands_send_y_and_r_with_releases() {
        let mut progress = TargetProgress::default();
        let mut sent = Vec::new();
        for command in [ProgressCommand::Warning, ProgressCommand::Failed] {
            progress
                .control(
                    command,
                    |key, pressed| {
                        sent.push((key, pressed));
                        Ok(())
                    },
                    |_| Ok(()),
                )
                .unwrap();
        }
        assert_eq!(
            sent,
            [
                (KeyCode::KEY_Y, true),
                (KeyCode::KEY_Y, false),
                (KeyCode::KEY_R, true),
                (KeyCode::KEY_R, false)
            ]
        );
        let result = finish_run(
            Err(io::Error::other("original capture failure")),
            &[],
            || Ok(()),
            |success| {
                assert!(!success);
                Err(io::Error::other("status channel lost"))
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "original capture failure");
    }

    #[test]
    fn done_requires_successful_scenarios_passive_capture_and_saving() {
        for fail_capture in [false, true] {
            for fail_save in [false, true] {
                for unstable in [false, true] {
                    let events = std::cell::RefCell::new(Vec::new());
                    let scenarios = [ScenarioReport {
                        name: "key",
                        duration_ms: None,
                        selected_attempt: (!unstable).then_some(1),
                        attempts: Vec::new(),
                    }];
                    let result = finish_run(
                        if fail_capture {
                            Err(io::Error::other("capture failed"))
                        } else {
                            Ok(())
                        },
                        &scenarios,
                        || {
                            events.borrow_mut().push("save");
                            if fail_save {
                                Err(io::Error::other("save failed"))
                            } else {
                                Ok(())
                            }
                        },
                        |succeeded| {
                            events
                                .borrow_mut()
                                .push(if succeeded { "done" } else { "failed" });
                            Ok(())
                        },
                    );
                    let success = !fail_capture && !fail_save && !unstable;
                    assert_eq!(result.is_ok(), success);
                    assert_eq!(
                        *events.borrow(),
                        if success {
                            vec!["save", "done"]
                        } else {
                            vec!["save", "failed"]
                        }
                    );
                }
            }
        }
    }
    use evdev::AttributeSet;

    fn endpoint(
        subsystem: Subsystem,
        devnode: &str,
        vendor_id: u16,
        product_id: u16,
        usb_syspath: &str,
    ) -> Device {
        Device {
            subsystem,
            devnode: devnode.into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id,
                    product_id,
                },
                syspath: usb_syspath.into(),
                link_speed_kbps: None,
            }),
            name: None,
        }
    }

    #[test]
    fn discovered_selection_validates_host_and_target_candidates() {
        assert_eq!(
            select_discovered_host(&[]).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let host0 = endpoint(Subsystem::Tty, "/dev/ttyACM0", 0x1a86, 0xfe0c, "/sys/1-1");
        let host1 = endpoint(Subsystem::Tty, "/dev/ttyACM1", 0x1a86, 0xfe0c, "/sys/1-2");
        assert_eq!(
            select_discovered_host(std::slice::from_ref(&host0)).unwrap(),
            host0
        );
        assert_eq!(
            select_discovered_host(&[host0, host1]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        assert_eq!(
            select_discovered_event_nodes(&[]).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let targets = [
            endpoint(
                Subsystem::Input,
                "/dev/input/mouse0",
                0x1a86,
                0xfe00,
                "/sys/2-1",
            ),
            endpoint(
                Subsystem::Input,
                "/dev/input/event12",
                0x1a86,
                0xfe00,
                "/sys/2-1",
            ),
            endpoint(
                Subsystem::Input,
                "/dev/input/event3",
                0x1a86,
                0xfe00,
                "/sys/2-1",
            ),
        ];
        assert_eq!(
            select_discovered_event_nodes(&targets).unwrap(),
            vec![
                PathBuf::from("/dev/input/event12"),
                PathBuf::from("/dev/input/event3"),
            ]
        );
        let ambiguous = [
            endpoint(
                Subsystem::Input,
                "/dev/input/event3",
                0x1a86,
                0xfe00,
                "/sys/2-1",
            ),
            endpoint(
                Subsystem::Input,
                "/dev/input/event4",
                0x1a86,
                0xfe00,
                "/sys/2-2",
            ),
        ];
        assert_eq!(
            select_discovered_event_nodes(&ambiguous)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn filters_key_transitions_abs_reports_and_batch_errors() {
        assert_eq!(
            key_transition(InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 1)),
            Some((KeyCode::KEY_A, 1))
        );
        assert_eq!(
            key_transition(InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 2)),
            None
        );

        let mut keys = AttributeSet::<KeyCode>::new();
        assert!(!is_keyboard_or_mouse(None));
        keys.insert(KeyCode::KEY_A);
        assert!(is_keyboard_or_mouse(Some(&keys)));

        let axes = [
            (
                AbsoluteAxisCode::ABS_X,
                AbsInfo::new(100, 0, 32767, 0, 0, 0),
            ),
            (
                AbsoluteAxisCode::ABS_Y,
                AbsInfo::new(200, 0, 32767, 0, 0, 0),
            ),
        ];
        let mut abs = AbsTracker::from_axes(&axes);
        let now = Instant::now();
        let path = Path::new("/dev/input/event0");
        let mut batch = Vec::new();
        // Single-axis update (kernel deduplicated Y) still emits complete 2D position on SYN_REPORT.
        append_events(
            &mut batch,
            now,
            path,
            &mut abs,
            [
                InputEvent::new(EventType::ABSOLUTE.0, AbsoluteAxisCode::ABS_X.0, 16384),
                InputEvent::new(
                    EventType::SYNCHRONIZATION.0,
                    SynchronizationCode::SYN_REPORT.0,
                    0,
                ),
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(batch.len(), 1);
        let TargetPayload::Abs(pos) = batch[0].payload else {
            panic!("Expected Abs payload");
        };
        assert!((pos[0] - 2047.56).abs() < 1.0);
        assert!((pos[1] - (200.0 / 32767.0 * 4095.0)).abs() < 0.1);

        assert_eq!(
            append_events(&mut batch, now, path, &mut abs, std::iter::empty())
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );

        let dropped = [InputEvent::new(
            EventType::SYNCHRONIZATION.0,
            SynchronizationCode::SYN_DROPPED.0,
            0,
        )];
        assert!(append_events(&mut batch, now, path, &mut abs, dropped.into_iter()).is_err());

        let normal =
            (0..=MAX_BATCH_EVENTS).map(|_| InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 1));
        let mut overflow_batch = Vec::new();
        assert!(append_events(&mut overflow_batch, now, path, &mut abs, normal).is_err());
    }

    #[test]
    fn analyzes_constant_speed_sweep_latency_skipped_points_and_distances() {
        let t0 = Instant::now();
        let duration = Duration::from_millis(100);
        let p0 = [1000.0, 1000.0];
        let p1 = [2000.0, 2000.0];
        let sent = [
            SentMove {
                u: 0.25,
                sent_at: t0 + Duration::from_millis(25),
            },
            SentMove {
                u: 0.50,
                sent_at: t0 + Duration::from_millis(50),
            },
            SentMove {
                u: 0.75,
                sent_at: t0 + Duration::from_millis(75),
            },
            SentMove {
                u: 1.00,
                sent_at: t0 + Duration::from_millis(100),
            },
        ];
        // Coalesced u=0.25 and u=0.75; delivered u=0.50 (+10ms) and u=1.00 (+5ms).
        let received = [
            AbsSample {
                arrived_at: t0 + Duration::from_millis(60),
                pos: [1500.0, 1500.0],
            },
            AbsSample {
                arrived_at: t0 + Duration::from_millis(105),
                pos: [2000.0, 2000.0],
            },
        ];
        let report = analyze_move(t0, duration, p0, p1, &sent, &received);
        assert_eq!(report.sent, 4);
        assert_eq!(report.received, 2);
        assert_eq!(report.matched, 2);
        assert_eq!(report.skipped, 2);
        assert_eq!(
            report.latencies,
            vec![Duration::from_millis(10), Duration::from_millis(5)]
        );
        // At t=60ms, desired is [1600, 1600], actual is [1500, 1500] -> hypot(100, 100).
        assert!((report.distances[0] - 100.0_f64.hypot(100.0)).abs() < 0.01);
        // At t=105ms, desired clamps to [2000, 2000], actual is [2000, 2000] -> 0.
        assert!(report.distances[1].abs() < 0.01);
        // Before t=60ms arrived, prev_pos was [1000, 1000] while desired was [1600, 1600] -> hypot(600, 600).
        assert!((report.peak_pre_update_distance - 600.0_f64.hypot(600.0)).abs() < 0.01);
    }

    #[test]
    fn waits_for_focus_key_tap_and_handles_portal_timeouts() {
        let (sender, events) = mpsc::sync_channel(16);
        let mut stream = TargetStream {
            events,
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            visual: None,
            timing: HidBackend::Portal.timing(),
        };
        let now = Instant::now();
        for (key, value) in [
            (KeyCode::KEY_SPACE, 0),
            (KeyCode::BTN_LEFT, 1),
            (KeyCode::BTN_LEFT, 0),
            (KeyCode::KEY_SPACE, 1),
            (KeyCode::KEY_SPACE, 0),
        ] {
            sender
                .send(TargetEvent {
                    arrived_at: now,
                    payload: TargetPayload::Key(key, value),
                })
                .unwrap();
        }
        stream
            .wait_key_tap(KeyCode::KEY_SPACE, Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            stream
                .wait_key_tap(KeyCode::KEY_SPACE, Duration::from_millis(5))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );

        let context = glib::MainContext::new();
        assert_eq!(
            block_with_timeout(&context, Duration::from_secs(1), "timeout", async {
                Ok(42)
            })
            .unwrap(),
            42
        );
        assert_eq!(
            block_with_timeout(
                &context,
                Duration::from_millis(5),
                "timed out",
                std::future::pending::<ashpd::Result<()>>(),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::TimedOut
        );
    }

    fn fake_chunk(value: u64, status: ChunkStatus) -> ChunkRecord {
        ChunkRecord {
            raw_window: None,
            error: None,
            data: Measurements {
                summaries: vec![SummarySeries {
                    label: "key_summary",
                    status: "complete",
                    planned: 1,
                    attempted: 1,
                    timeouts: 0,
                    samples: vec![Duration::from_millis(value)],
                }],
                moves: Vec::new(),
            },
            score: ChunkScore {
                latencies_ms: vec![value as f64],
                delivery_pct: None,
                status,
            },
            health_before: None,
            health_after: None,
            capture: None,
        }
    }

    fn precision_chunk(tail_ms: u64) -> ChunkRecord {
        let mut chunk = fake_chunk(100, ChunkStatus::Pending);
        let series = &mut chunk.data.summaries[0];
        series.planned = 3;
        series.attempted = 3;
        series.samples = vec![
            Duration::from_millis(100),
            Duration::from_millis(100),
            Duration::from_millis(tail_ms),
        ];
        chunk
    }

    #[test]
    fn precision_adds_chunks_without_discarding_consistent_slow_samples() {
        let options = QualityOptions {
            uncertainty: Duration::from_millis(2),
            ..QualityOptions::default()
        };
        let mut calls = 0;
        let outcome = measure_scenario("key", None, options, || {
            let tail = [100, 118, 100, 118, 100, 118, 109]
                .get(calls)
                .copied()
                .unwrap_or(109);
            calls += 1;
            (precision_chunk(tail), None)
        });
        assert_eq!(calls, 9);
        assert_eq!(outcome.report.selected_attempt, Some(1));
        let uncertainty = outcome.report.attempts[0].uncertainty[0];
        assert_eq!(uncertainty.chunks, 9);
        assert!(uncertainty.half_width_ms <= 2.0);
        assert_eq!(outcome.accepted.unwrap().summaries[0].samples.len(), 27);
    }

    #[test]
    fn early_latency_disagreement_collects_more_before_deciding_without_favoring_speed() {
        for (base, outliers) in [(100, [200, 300, 400]), (500, [100, 200, 300])] {
            let mut values = vec![base];
            values.extend(outliers);
            values.extend(base..base + 6);
            let mut values = values.into_iter();
            let mut calls = 0;
            let outcome = measure_scenario("key", None, QualityOptions::default(), || {
                calls += 1;
                (
                    fake_chunk(values.next().unwrap(), ChunkStatus::Pending),
                    None,
                )
            });
            assert_eq!(calls, 10);
            assert_eq!(outcome.report.selected_attempt, Some(1));
            assert_eq!(
                outcome.report.attempts[0]
                    .chunks
                    .iter()
                    .filter(|c| c.score.status == ChunkStatus::Different)
                    .count(),
                3
            );
            assert_eq!(outcome.accepted.unwrap().summaries[0].samples.len(), 7);
        }
    }

    #[test]
    fn precision_budget_counts_all_valid_chunks_including_disagreement() {
        let options = QualityOptions {
            extra_chunks: 2,
            scenario_retries: 0,
            uncertainty: Duration::from_millis(1),
            ..QualityOptions::default()
        };
        let mut calls = 0;
        let outcome = measure_scenario("key", None, options, || {
            calls += 1;
            let chunk = if calls == 1 {
                fake_chunk(200, ChunkStatus::Pending)
            } else {
                precision_chunk(if calls % 2 == 0 { 100 } else { 118 })
            };
            (chunk, None)
        });
        assert_eq!(calls, 9);
        assert!(outcome.accepted.is_none());
        assert_eq!(outcome.report.attempts[0].status, "uncertain");
    }

    #[test]
    fn insufficient_precision_has_bounded_extra_chunks_and_scenario_restarts() {
        let options = QualityOptions {
            extra_chunks: 2,
            scenario_retries: 1,
            uncertainty: Duration::from_millis(1),
            ..QualityOptions::default()
        };
        let mut calls = 0;
        let outcome = measure_scenario("key", None, options, || {
            calls += 1;
            (
                precision_chunk(if calls % 2 == 0 { 118 } else { 100 }),
                None,
            )
        });
        assert_eq!(calls, 18);
        assert!(outcome.accepted.is_none());
        assert!(outcome.report.selected_attempt.is_none());
        assert!(
            outcome
                .report
                .attempts
                .iter()
                .all(|a| a.status == "uncertain" && a.chunks.len() == 9)
        );
    }

    #[test]
    fn injection_failure_discards_all_previous_chunks_in_that_attempt() {
        let mut calls = 0;
        let outcome = measure_scenario("move", Some(500), QualityOptions::default(), || {
            calls += 1;
            (
                fake_chunk(
                    if calls <= 3 { 200 } else { 100 },
                    if calls == 3 {
                        ChunkStatus::InjectionTiming
                    } else {
                        ChunkStatus::Pending
                    },
                ),
                None,
            )
        });
        assert_eq!(calls, 10);
        assert_eq!(outcome.report.selected_attempt, Some(2));
        assert_eq!(outcome.report.attempts[0].chunks.len(), 3);
        assert_eq!(
            outcome.report.attempts[0].chunks[2].score.status,
            ChunkStatus::InjectionTiming
        );
        assert_eq!(
            outcome.accepted.unwrap().summaries[0].samples,
            vec![Duration::from_millis(100); 7]
        );
    }

    #[test]
    fn capture_timing_failures_retry_and_retain_the_rejection_reason() {
        let mut calls = 0;
        let outcome = measure_scenario("key", None, QualityOptions::default(), || {
            calls += 1;
            (
                fake_chunk(
                    100,
                    if calls == 1 {
                        ChunkStatus::CaptureTimingDrop
                    } else {
                        ChunkStatus::Pending
                    },
                ),
                None,
            )
        });
        assert_eq!(calls, 8);
        assert!(outcome.error.is_none());
        assert_eq!(
            outcome.report.attempts[0].chunks[0].score.status,
            ChunkStatus::CaptureTimingDrop
        );
        assert_eq!(outcome.accepted.unwrap().summaries[0].samples.len(), 7);
    }

    #[test]
    fn delivery_score_uses_target_counts_and_equal_weight_for_each_movement() {
        let report = |sent, matched, target_moves: Option<u64>| MoveReport {
            sent,
            matched,
            received: matched,
            skipped: sent - matched,
            latencies: vec![Duration::from_millis(100)],
            distances: Vec::new(),
            peak_pre_update_distance: 0.0,
            visual: target_moves.map(|target_moves| VisualStatsSnapshot {
                target_moves,
                target_frames: 1,
                captured_frames: 1,
                rejected_frames: 0,
            }),
            injection: None,
        };
        let mut data = Measurements {
            summaries: Vec::new(),
            moves: vec![
                (500, 500, report(100, 10, Some(20)), None),
                (500, 500, report(200, 20, Some(160)), None),
            ],
        };
        assert_eq!(data.delivery_pct(), Some(50.0));
        assert_eq!(data.medians(), vec![100.0]);
        data.moves[1].2 = report(100, 40, None);
        assert_eq!(data.delivery_pct(), Some(30.0));
        data.moves[1].2 = report(0, 0, Some(0));
        assert_eq!(data.delivery_pct(), None);
        assert_eq!(Measurements::default().delivery_pct(), None);
        data.moves = vec![
            (250, 500, report(100, 100, Some(100)), None),
            (250, 500, report(100, 100, Some(100)), None),
            (250, 500, report(100, 100, Some(100)), None),
        ];
        for (movement, (value, count)) in data.moves.iter_mut().zip([(45, 16), (58, 1), (45, 30)]) {
            movement.2.latencies = vec![Duration::from_millis(value); count];
        }
        assert_eq!(data.medians(), vec![45.0]);
        assert!((data.consistency()[0] - (45.0 + 58.0 + 45.0) / 3.0).abs() < 1e-9);
        data.moves[1].2.latencies.clear();
        assert!(data.consistency().is_empty());
    }

    #[test]
    fn delivery_disagreement_restarts_scenario_and_preserves_all_attempts() {
        let mut calls = 0;
        let outcome = measure_scenario("move", Some(500), QualityOptions::default(), || {
            let mut chunk = fake_chunk(100, ChunkStatus::Pending);
            chunk.score.delivery_pct = Some(match calls {
                0 | 1 => 50.0,
                2 | 3 => 35.0,
                _ => 40.0,
            });
            calls += 1;
            (chunk, None)
        });
        assert_eq!(calls, 28);
        assert_eq!(outcome.report.selected_attempt, Some(2));
        assert_eq!(outcome.report.attempts[0].status, "unstable");
        assert_eq!(outcome.report.attempts[0].chunks.len(), 21);
        assert_eq!(
            outcome.report.attempts[0].chunks[2].score.delivery_pct,
            Some(35.0)
        );
        assert_eq!(outcome.accepted.unwrap().summaries[0].samples.len(), 7);
    }

    #[test]
    fn rate_drop_retries_chunks_but_recovery_timeout_stops_the_run() {
        let mut calls = 0;
        let outcome = measure_scenario("key", None, QualityOptions::default(), || {
            calls += 1;
            let status = if calls == 1 {
                ChunkStatus::CaptureRateDrop
            } else {
                ChunkStatus::Pending
            };
            (fake_chunk(100, status), None)
        });
        assert_eq!(calls, 8);
        assert_eq!(
            outcome.report.attempts[0].chunks[0].score.status,
            ChunkStatus::CaptureRateDrop
        );
        assert_eq!(outcome.accepted.unwrap().summaries[0].samples.len(), 7);
        assert!(is_capture_rate_drop(&io::Error::other(CaptureRateDrop)));
        assert!(!is_capture_rate_drop(&io::Error::other("input failure")));
        let outcome = measure_scenario("key", None, QualityOptions::default(), || {
            (
                fake_chunk(100, ChunkStatus::Interrupted),
                Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "capture recovery timeout",
                )),
            )
        });
        assert_eq!(outcome.report.attempts.len(), 1);
        assert_eq!(outcome.error.unwrap().kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn timing_json_keeps_unknown_age_distinct_from_zero_and_includes_mapping_costs() {
        let mut report = CaptureReport {
            frames: 2,
            unique_frames: 1,
            duration_s: 1.0,
            unique_fps: 1.0,
            frame_age_unknown: 2,
            ..CaptureReport::default()
        };
        report.mapping_ms = TimingStats {
            count: 2,
            mean_ms: 5.0,
            max_ms: 8.0,
        };
        let mut out = String::new();
        write_capture_report(&mut out, Some(&report));
        assert!(out.contains("\"size\": null"));
        assert!(out.contains("\"pipeline_frame_age_ms\": null"));
        assert!(out.contains("\"mapping_ms\": {\"count\": 2, \"mean\": 5.000, \"max\": 8.000}"));
        report.frame_age_ms = TimingStats {
            count: 1,
            mean_ms: 0.0,
            max_ms: 0.0,
        };
        out.clear();
        report.size = Some((352, 192));
        write_capture_report(&mut out, Some(&report));
        assert!(out.contains("\"size\": {\"width\": 352, \"height\": 192}"));
        assert!(out.contains("\"pipeline_frame_age_ms\": {\"count\": 1, \"mean\": 0.000"));
    }

    #[test]
    fn retry_keeps_outliers_but_only_accepted_chunks_supply_the_summary() {
        let mut values = [100, 200, 101, 102, 103, 104, 105, 106].into_iter();
        let outcome = measure_scenario("key", None, QualityOptions::default(), || {
            (
                fake_chunk(values.next().unwrap(), ChunkStatus::Pending),
                None,
            )
        });
        assert!(outcome.error.is_none());
        assert_eq!(outcome.report.selected_attempt, Some(1));
        assert_eq!(outcome.report.attempts[0].chunks.len(), 8);
        assert_eq!(
            outcome.report.attempts[0].chunks[1].score.status,
            ChunkStatus::Different
        );
        let samples = &outcome.accepted.unwrap().summaries[0].samples;
        assert_eq!(samples.len(), 7);
        assert!(!samples.contains(&Duration::from_millis(200)));
    }

    #[test]
    fn scenario_restart_discards_the_entire_failed_attempt_from_the_summary() {
        let mut calls = 0;
        let outcome = measure_scenario("key", None, QualityOptions::default(), || {
            calls += 1;
            (
                fake_chunk(
                    if calls <= 2 { 200 } else { 100 },
                    if calls <= 2 {
                        ChunkStatus::TargetDisturbed
                    } else {
                        ChunkStatus::Pending
                    },
                ),
                None,
            )
        });
        assert_eq!(calls, 9);
        assert_eq!(outcome.report.selected_attempt, Some(2));
        assert_eq!(outcome.report.attempts[0].status, "unstable");
        assert_eq!(outcome.report.attempts[0].chunks.len(), 2);
        assert_eq!(
            outcome.accepted.unwrap().summaries[0].samples,
            vec![Duration::from_millis(100); 7]
        );
    }

    #[test]
    fn retry_limits_and_input_errors_stop_further_collection() {
        let mut calls = 0;
        let outcome = measure_scenario("key", None, QualityOptions::default(), || {
            calls += 1;
            (fake_chunk(100, ChunkStatus::StaleVideo), None)
        });
        assert_eq!(calls, 8);
        assert_eq!(outcome.report.attempts.len(), 4);
        assert!(outcome.accepted.is_none());
        assert!(outcome.error.is_none());

        let mut calls = 0;
        let outcome = measure_scenario("key", None, QualityOptions::default(), || {
            calls += 1;
            (
                fake_chunk(100, ChunkStatus::Interrupted),
                Some(io::Error::other("lost release")),
            )
        });
        assert_eq!(calls, 1);
        assert_eq!(outcome.report.attempts[0].status, "interrupted");
        assert!(outcome.error.is_some());
        assert_eq!(
            outcome.report.attempts[0].chunks[0].data.summaries[0]
                .samples
                .len(),
            1
        );
    }

    #[test]
    fn health_validation_handles_unavailable_wrap_and_changes_that_return_to_baseline() {
        use crate::visual::HealthSnapshot;
        let now = Instant::now();
        let before = HealthSnapshot {
            counter: None,
            changes: 0,
            arrived_at: Some(now),
        };
        assert_eq!(chunk_health_status(None, None, now), ChunkStatus::Pending);
        assert_eq!(
            chunk_health_status(Some(before), Some(before), now),
            ChunkStatus::Pending
        );
        assert_eq!(
            chunk_health_status(Some(before), Some(before), now + Duration::from_nanos(1)),
            ChunkStatus::StaleVideo
        );
        let before = HealthSnapshot {
            counter: Some(63),
            ..before
        };
        let after = HealthSnapshot {
            counter: Some(0),
            changes: 1,
            ..before
        };
        assert_eq!(
            chunk_health_status(Some(before), Some(after), now),
            ChunkStatus::TargetDisturbed
        );
        let after = HealthSnapshot {
            counter: Some(63),
            changes: 2,
            ..before
        };
        assert_eq!(
            chunk_health_status(Some(before), Some(after), now),
            ChunkStatus::TargetDisturbed
        );
    }

    #[test]
    fn writes_valid_json_report() {
        let temp_path = std::env::temp_dir().join(format!(
            "benchmark_test_{}.json",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let options = HidOptions {
            quality: QualityOptions::default(),
            diagnostic_only: false,
            diagnostic_s: 15,
            capture_drop_pct: 30,
            capture_wait_s: 60,
            backend: HidBackend::Visual,
            host: None,
            targets: Vec::new(),
            trials: 2,
            duration_ms: 1000,
            move_durations_ms: vec![250, 500],
            move_repeats: 1,
            hz: 500,
            passive_s: 15,
            json: Some(temp_path.clone()),
        };
        let summaries = vec![
            SummarySeries {
                label: "key_summary",
                status: "complete",
                planned: 2,
                attempted: 2,
                timeouts: 0,
                samples: vec![Duration::from_millis(50), Duration::from_millis(100)],
            },
            SummarySeries {
                label: "jump_summary",
                status: "complete",
                planned: 2,
                attempted: 2,
                timeouts: 0,
                samples: vec![Duration::from_millis(40), Duration::from_millis(60)],
            },
            SummarySeries {
                label: "click_summary",
                status: "complete",
                planned: 2,
                attempted: 2,
                timeouts: 0,
                samples: vec![Duration::from_millis(70), Duration::from_millis(80)],
            },
        ];
        let report = MoveReport {
            sent: 100,
            received: 95,
            matched: 95,
            skipped: 5,
            latencies: vec![Duration::from_millis(45), Duration::from_millis(55)],
            distances: vec![10.0, 20.0],
            peak_pre_update_distance: 15.0,
            visual: Some(VisualStatsSnapshot {
                target_moves: 95,
                target_frames: 30,
                captured_frames: 30,
                rejected_frames: 0,
            }),
            injection: Some(InjectionReport::default()),
        };
        let moves = vec![(250, 500, report, Some((1, 1)))];
        let passive = PassiveReport {
            duration_s: 15.0,
            target_frames: 900,
            captured_frames: 898,
            dropped_frames: 2,
            duplicate_frames: 0,
            rejected_frames: 0,
            min_interval_ms: 16.5,
            max_interval_ms: 17.2,
            mean_interval_ms: 16.67,
            median_interval_ms: 16.66,
            p95_interval_ms: 16.71,
            samples: vec![
                crate::visual::PassiveSample { t_ms: 0.0, seq: 0 },
                crate::visual::PassiveSample {
                    t_ms: 16.67,
                    seq: 1,
                },
            ],
        };

        let mut count = 0;
        let outcome = measure_scenario("key", None, QualityOptions::default(), || {
            count += 1;
            (
                {
                    let mut chunk = fake_chunk(
                        100,
                        if count <= 2 {
                            ChunkStatus::TargetDisturbed
                        } else {
                            ChunkStatus::Pending
                        },
                    );
                    chunk.score.delivery_pct = Some(50.0);
                    chunk
                },
                None,
            )
        });
        let capture = CaptureReport {
            start_ms: 1000.0,
            end_ms: 2000.0,
            size: Some((352, 192)),
            timeline: Some(crate::capture_timing::CaptureTimeline {
                duration_ms: 2000.0,
                samples: vec![crate::capture_timing::CaptureSample {
                    t_ms: 1200.0,
                    unique: true,
                    mapping_ms: 2.0,
                    processing_ms: 0.1,
                    skipped: false,
                }],
                phases: vec![crate::capture_timing::PhaseInterval {
                    phase: CapturePhase::Chunk,
                    start_ms: 1000.0,
                    end_ms: 2000.0,
                }],
            }),
            duration_s: 1.0,
            frames: 30,
            unique_frames: 25,
            unique_fps: 25.0,
            frame_age_unknown: 30,
            mapping_ms: TimingStats {
                count: 30,
                mean_ms: 2.0,
                max_ms: 3.0,
            },
            ..CaptureReport::default()
        };
        let mut scenario_report = outcome.report;
        let mut chunk_capture = capture.clone();
        chunk_capture.timeline = None;
        scenario_report.attempts[1].chunks[0].capture = Some(chunk_capture);
        let raw = RawLog::new(true);
        let at = Instant::now();
        raw.submit(
            Input::Move {
                u: 0.25,
                x: 100.0,
                y: 100.0,
            },
            || Ok(()),
        )
        .unwrap();
        let _ = raw.submit(Input::Key(30, true), || {
            Err(io::Error::other("uncertain \"delivery\"\n"))
        });
        raw.event(TargetEvent {
            arrived_at: at,
            payload: TargetPayload::Key(KeyCode::KEY_A, 1),
        })
        .unwrap();
        let packet = crate::visual::VisualPacket {
            has_pointer: true,
            health_counter: Some(2),
            frame_seq: 17,
            move_seq: 9,
            cursor_x: 123,
            cursor_y: 456,
            key_seq: 4,
            ring: [crate::visual::KeyTransition {
                code: 30,
                pressed: true,
            }; 3],
        };
        raw.frame(at, Some(packet)).unwrap();
        raw.frame(at + Duration::from_millis(16), Some(packet))
            .unwrap();
        raw.frame(at + Duration::from_millis(32), None).unwrap();
        let scope = raw.scope("chunk", at, None).unwrap();
        scenario_report.attempts[1].chunks[0].raw_window = scope.id;
        let trial = raw
            .scope(
                "movement",
                at,
                Some(([100.0, 100.0], [200.0, 200.0], 500000)),
            )
            .unwrap();
        drop(trial);
        drop(scope);
        write_json(
            &temp_path,
            &options,
            &summaries,
            Some(&moves),
            Some(&passive),
            &[scenario_report],
            SessionRecording {
                capture: Some(&capture),
                raw: &raw,
                error: None,
            },
        )
        .unwrap();
        let content = std::fs::read_to_string(&temp_path).unwrap();
        println!("{content}"); // Available with --nocapture for independent JSON validation.
        let _ = std::fs::remove_file(&temp_path);

        assert!(content.contains("\"version\": 3"));
        assert!(content.contains("\"backend\": \"visual\""));
        assert!(content.contains("\"trials\": 2"));
        assert!(content.contains("\"key\": {"));
        assert!(content.contains("\"jump\": {"));
        assert!(content.contains("\"click\": {"));
        assert!(content.contains("\"moves\": ["));
        assert!(content.contains("\"duration_ms\": 250"));
        assert!(content.contains("\"matched\": 95"));
        assert!(content.contains("\"skipped\": 5"));
        assert!(content.contains("\"target_moves\": 95"));
        assert!(content.contains("\"min\": 45.000"));
        assert!(content.contains("\"max\": 55.000"));
        assert!(content.contains("\"samples_ms\": [45.000, 55.000]"));
        assert!(content.contains("\"passive_video\": {"));
        assert!(content.contains("\"dropped_frames\": 2"));
        assert!(content.contains("\"duplicate_frames\": 0"));
        assert!(content.contains("\"selected_attempt\": 2"));
        assert!(content.contains("\"delivery_threshold_pct\": 10"));
        assert!(content.contains("\"delivery_pct\": 50.000"));
        assert!(content.contains("\"status\": \"target_disturbed\""));
    }
}
