//! HID loopback and visual end-to-end latency/tracking benchmark (`benchmark hid`).

use crate::{
    capture::WindowScreencast,
    measurement::{Stats, jitter_delay, print_summary_labeled},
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
    device::{Device, Subsystem, UsbId},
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
    let timing = options.backend.timing();
    // Locals drop in reverse declaration order: `target` first (stopping any
    // PipeWire GStreamer pipeline), then `sender` (RemoteDesktop session), then
    // the standalone capture ScreenCast session.
    let _screencast: Option<WindowScreencast>;
    let mut sender: Sender;
    let mut target: TargetStream;
    match options.backend {
        HidBackend::Direct => {
            _screencast = None;
            let evdev = TargetStream::start_evdev(&options.targets, timing)?;
            sender = Sender::Direct(DirectSender::open(options.host.as_deref())?);
            target = evdev;
            sender.reset()?;
            target.drain_until_quiet()?;
        }
        HidBackend::Portal => {
            _screencast = None;
            let evdev = TargetStream::start_evdev(&options.targets, timing)?;
            sender = Sender::Portal(PortalSender::open()?);
            target = evdev;
            eprintln!(
                "Portal ready. Focus the KVM client window (ensure it is unoccluded) and press Space to start (60-second timeout)..."
            );
            target.wait_key_tap(KeyCode::KEY_SPACE, FOCUS_TIMEOUT)?;
            target.drain_until_quiet()?;
        }
        HidBackend::Visual => {
            sender = Sender::Portal(PortalSender::open()?);
            eprintln!(
                "Select the window showing benchmark/target.html (browser or KVM client) in the ScreenCast dialog (120-second timeout)..."
            );
            let mut screencast = WindowScreencast::open(&AtomicBool::new(false))?;
            let (fd, node) = screencast.take_pipewire()?;
            match screencast.size() {
                Some((width, height)) => {
                    eprintln!("Capture window stream {node} size: {width}x{height}")
                }
                None => eprintln!("Capture window stream {node} size: unknown"),
            }
            _screencast = Some(screencast);
            target = TargetStream::start_visual(fd, node, timing)?;
            eprintln!(
                "Portal ready. Open benchmark/target.html on target, focus the window (ensure it is unoccluded), and press Space to start (60-second timeout)..."
            );
            target.wait_key_tap(KeyCode::KEY_SPACE, FOCUS_TIMEOUT)?;
            target.lock_visual_grid()?;
            target.drain_until_quiet()?;
        }
    }

    let mut summaries = Vec::with_capacity(3);
    let moves = run_sequence(&options, &mut sender, &mut target, &mut summaries);
    let passive_report = if options.passive_s > 0 && options.backend == HidBackend::Visual {
        target.drain_until_quiet()?;
        target.collect_passive_video(Duration::from_secs(options.passive_s))?
    } else {
        None
    };

    for summary in &summaries {
        summary.print();
    }
    let reports = moves?;
    if let Some(ref reports) = reports {
        for (duration_ms, hz, report, tag) in reports {
            print_move(*duration_ms, *hz, report, *tag);
        }
    }
    if let Some(ref passive) = passive_report {
        print_passive(passive);
    }
    if let Some(ref path) = options.json {
        write_json(
            path,
            &options,
            &summaries,
            reports.as_deref(),
            passive_report.as_ref(),
        )?;
    }
    Ok(())
}

type MoveResult = (u64, u32, MoveReport, Option<(usize, usize)>);
type MoveResults = Vec<MoveResult>;

fn run_sequence(
    options: &HidOptions,
    sender: &mut Sender,
    target: &mut TargetStream,
    summaries: &mut Vec<SummarySeries>,
) -> io::Result<Option<MoveResults>> {
    if !run_key(options, sender, target, summaries)? {
        return Ok(None);
    }
    target.drain_until_quiet()?;
    let (p0, p1) = calibrate_abs(sender, target)?;
    let Some(current_u) = run_click(options, sender, target, p0, p1, summaries)? else {
        return Ok(None);
    };
    if current_u > 0.5 {
        let start = move_and_settle(sender, target, 0.0, "move reset 1/3")?;
        if distance(start, p0) > ABS_ARRIVAL_TOLERANCE {
            return Err(io::Error::other(format!(
                "Target move reset ({:.1}, {:.1}) did not return to calibrated p0 ({:.1}, {:.1})",
                start[0], start[1], p0[0], p0[1]
            )));
        }
    } else {
        target.drain_until_quiet()?;
    }
    let ladder = if !options.move_durations_ms.is_empty() {
        options.move_durations_ms.clone()
    } else {
        vec![options.duration_ms]
    };
    let repeats = options.move_repeats.max(1);
    let total_moves = ladder.len() * repeats;
    let mut move_results = Vec::with_capacity(total_moves);
    let mut move_index = 0;

    for &duration_ms in &ladder {
        for repeat in 1..=repeats {
            move_index += 1;
            if move_index > 1 {
                // Return to start p0 after previous move.
                let start = move_and_settle(sender, target, 0.0, "move reset 1/3")?;
                if distance(start, p0) > ABS_ARRIVAL_TOLERANCE {
                    return Err(io::Error::other(format!(
                        "Target move reset ({:.1}, {:.1}) did not return to calibrated p0 ({:.1}, {:.1})",
                        start[0], start[1], p0[0], p0[1]
                    )));
                }
                target.drain_until_quiet()?;
            }

            let report = run_move(
                duration_ms,
                options.hz,
                sender,
                target,
                (p0, p1),
                (move_index, total_moves),
            )?;
            let tag = if total_moves > 1 {
                Some((repeat, repeats))
            } else {
                None
            };
            move_results.push((duration_ms, options.hz, report, tag));
        }
    }

    Ok(Some(move_results))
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

            let next_u = if current_u < 0.5 { 1.0 } else { 0.0 };
            let expected_pos = if next_u > 0.5 { p1 } else { p0 };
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

            target.wait_quiet(KEY_HOLD)?;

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
) -> io::Result<MoveReport> {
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

    let visual_before = target.visual_stats();
    let t0 = Instant::now();
    let mut step: u32 = 1;
    loop {
        target.drain_abs_nonblocking(t0, &mut received)?;
        let next_tick = t0 + interval.saturating_mul(step);
        let now = Instant::now();
        if now < next_tick {
            thread::sleep(next_tick - now);
        }
        let sent_at = Instant::now();
        let u = (sent_at.duration_since(t0).as_secs_f64() / duration.as_secs_f64()).min(1.0);
        sender.move_abs(u)?;
        sent.push(SentMove { u, sent_at });
        if u >= 1.0 {
            break;
        }
        step = step.saturating_add(1);
    }

    target.collect_abs_until_quiet(t0, &mut received)?;
    let visual = visual_before
        .zip(target.visual_stats())
        .map(|(before, after)| after.delta_since(before));
    let mut report = analyze_move(t0, duration, p0, p1, &sent, &received);
    report.visual = visual;
    Ok(report)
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
        "passive_video duration_s={:.1} target_frames={} captured_frames={} dropped={} ({:.2}%) min_ms={:.3} mean_ms={:.3} median_ms={:.3} p95_ms={:.3} max_ms={:.3}",
        report.duration_s,
        report.target_frames,
        report.captured_frames,
        report.dropped_frames,
        dropped_pct,
        report.min_interval_ms,
        report.mean_interval_ms,
        report.median_interval_ms,
        report.p95_interval_ms,
        report.max_interval_ms,
    );
}

fn write_json(
    path: &Path,
    options: &HidOptions,
    summaries: &[SummarySeries],
    moves: Option<&[MoveResult]>,
    passive: Option<&PassiveReport>,
) -> io::Result<()> {
    let mut out = String::new();
    let backend_str = match options.backend {
        HidBackend::Direct => "direct",
        HidBackend::Portal => "portal",
        HidBackend::Visual => "visual",
    };
    out.push_str("{\n");
    let _ = writeln!(out, "  \"version\": 1,");
    let _ = writeln!(out, "  \"backend\": \"{backend_str}\",");
    let _ = writeln!(out, "  \"trials\": {},", options.trials);
    let _ = writeln!(out, "  \"hz\": {},", options.hz);
    let _ = writeln!(out, "  \"passive_s\": {},", options.passive_s);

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
    out.push_str("}\n");

    std::fs::write(path, out)?;
    eprintln!("Wrote benchmark results to {}", path.display());
    Ok(())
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

struct MoveReport {
    sent: usize,
    received: usize,
    matched: usize,
    skipped: usize,
    latencies: Vec<Duration>,
    distances: Vec<f64>,
    peak_pre_update_distance: f64,
    visual: Option<VisualStatsSnapshot>,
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
    }
}

fn distance(a: [f64; 2], b: [f64; 2]) -> f64 {
    (a[0] - b[0]).hypot(a[1] - b[1])
}

/// Maps `u in [0.0, 1.0]` onto `[1/3, 2/3]` of the full coordinate range.
fn move_fraction(u: f64) -> f64 {
    (1.0 + u.clamp(0.0, 1.0)) / 3.0
}

enum Sender {
    Direct(DirectSender),
    Portal(PortalSender),
}

impl Sender {
    fn set_key_a(&mut self, pressed: bool) -> io::Result<()> {
        match self {
            Self::Direct(sender) => sender.set_key_a(pressed),
            Self::Portal(sender) => sender.set_key_a(pressed),
        }
    }

    fn move_abs(&mut self, u: f64) -> io::Result<()> {
        match self {
            Self::Direct(sender) => sender.move_abs(u),
            Self::Portal(sender) => sender.move_abs(u),
        }
    }

    fn set_left_button(&mut self, pressed: bool) -> io::Result<()> {
        match self {
            Self::Direct(sender) => sender.set_left_button(pressed),
            Self::Portal(sender) => sender.set_left_button(pressed),
        }
    }

    fn reset(&mut self) -> io::Result<()> {
        match self {
            Self::Direct(sender) => sender.reset(),
            Self::Portal(sender) => sender.reset(),
        }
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
                usb_id: UsbId {
                    vendor_id: 0,
                    product_id: 0,
                },
                usb_syspath: PathBuf::new(),
                usb_link_speed_kbps: None,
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
    key_down: bool,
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
            key_down: false,
            left_down: false,
        })
    }

    fn set_key_a(&mut self, pressed: bool) -> io::Result<()> {
        if pressed {
            self.key_down = true;
        }
        let state = key_state(pressed);
        block_with_timeout(
            &self.context,
            EVDEV_TRANSITION_TIMEOUT,
            "Timed out sending key event through RemoteDesktop portal",
            self.proxy.notify_keyboard_keycode(
                &self.session,
                i32::from(KeyCode::KEY_A.0),
                state,
                Default::default(),
            ),
        )?;
        if !pressed {
            self.key_down = false;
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
        if self.key_down {
            self.set_key_a(false)?;
        }
        if self.left_down {
            self.set_left_button(false)?;
        }
        Ok(())
    }
}

impl Drop for PortalSender {
    fn drop(&mut self) {
        if self.key_down {
            let _ = self.set_key_a(false);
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
    fn start_evdev(explicit_targets: &[PathBuf], timing: ObserverTiming) -> io::Result<Self> {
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

    fn start_visual(fd: OwnedFd, node: u32, timing: ObserverTiming) -> io::Result<Self> {
        let (sender, events) = mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        let stop = Arc::new(AtomicBool::new(false));
        let (worker, visual) = spawn_visual_worker(fd, node, stop.clone(), sender)?;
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

    fn visual_stats(&self) -> Option<VisualStatsSnapshot> {
        self.visual.as_ref().map(VisualHandle::stats)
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
        visual.start_passive(duration)?;
        let start = Instant::now();
        let target_end = start + duration;
        while Instant::now() < target_end {
            let sleep_dur = target_end
                .saturating_duration_since(Instant::now())
                .min(Duration::from_millis(100));
            thread::sleep(sleep_dur);
        }
        thread::sleep(Duration::from_millis(50));
        visual.finish_passive(start_rejected)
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
        syspaths.insert(endpoint.usb_syspath.as_path());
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
            usb_id: UsbId {
                vendor_id,
                product_id,
            },
            usb_syspath: usb_syspath.into(),
            usb_link_speed_kbps: None,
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
        };
        let moves = vec![(250, 500, report, Some((1, 1)))];
        let passive = PassiveReport {
            duration_s: 15.0,
            target_frames: 900,
            captured_frames: 898,
            dropped_frames: 2,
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

        write_json(
            &temp_path,
            &options,
            &summaries,
            Some(&moves),
            Some(&passive),
        )
        .unwrap();
        let content = std::fs::read_to_string(&temp_path).unwrap();
        let _ = std::fs::remove_file(&temp_path);

        assert!(content.contains("\"version\": 1"));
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
    }
}
