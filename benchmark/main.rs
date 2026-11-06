//! Prototype benchmark driver; owns command dispatch and capture trial execution.
#![forbid(unsafe_code)]

mod capture;
mod capture_quality;
mod capture_timing;
mod color_window;
mod detection;
mod hid;
mod injection_timing;
mod measurement;
#[cfg(test)]
#[path = "target_app/src/panel.rs"]
mod native_panel;
mod progress_control;
mod quality;
mod raw;
mod timing;
mod visual;
mod visual_wire;
mod wayland;

use smithay_client_toolkit::reexports::{
    calloop::{EventLoop, ping::make_ping},
    calloop_wayland_source::WaylandSource,
};
use std::{io, path::PathBuf, process::ExitCode, time::Instant};
use wayland::WaylandState;
use wayland_client::{Connection, globals::registry_queue_init};

fn main() -> ExitCode {
    env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,benchmark=info"),
    )
    .init();
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("benchmark: {error}");
            ExitCode::FAILURE
        }
    }
}

const USAGE: &str = "\
Usage: benchmark <command> [options]

Commands:
  capture  Measure Wayland-to-ScreenCast video latency across black-to-red trials.
  fps      Count DMA-BUF buffers; --decode also reads a fixed visual panel.
  hid      Measure HID loopback or visual end-to-end latency and mouse tracking.

Use 'benchmark <command> --help' for command options.";

const CAPTURE_USAGE: &str = "\
Usage: benchmark capture [--fullscreen] [--trials N]

Opens a Wayland color-target window, captures a window selected through the
ScreenCast portal, measures sequential black-to-red latency trials, and exits.
--fullscreen  Request fullscreen on the compositor-selected output.
--trials N    Number of measurement trials (default 100, maximum 10000).

Close through the window manager or Ctrl+C in the terminal.";

const HID_USAGE: &str = "\
Usage: benchmark hid [--backend direct|portal|visual] [options]

Runs keyboard, jump+click, and continuous move benchmarks against local target event nodes
(direct/portal) or against benchmark/target.html over PipeWire capture (visual).
--backend NAME            Backend: direct (default), portal, or visual.
--diagnostic-only         Capture visual target without input access or injected input.
--diagnostic-s N          Diagnostic-only capture duration (default 15, range 1..=120).
--capture-drop-pct N      Significant unique-frame rate drop (default 30%, range 1..=90).
--capture-wait-s N        Startup/recovery wait limit (default 60, range 6..=120).
--capture-map-ms MS       Maximum two-second mean mapping time (default 4, range 1..=100).
--capture-gap-pct N       Maximum long arrival gaps per window (default 5%, range 1..=100).
--host PATH               Explicit CH9329 serial tty path for --backend direct.
--target PATH             Explicit /dev/input/event* path for direct/portal, repeatable.
--trials N                Number of trials for key and jump+click (default 350, range 1..=10000).
--chunks N                Minimum accepted identical chunks per scenario (default 7, range 3..=20).
--bad-chunks N            Target/capture failure threshold for scenario restart (default 2).
--scenario-retries N      Maximum whole-scenario restarts (default 3, range 0..=3).
--chunk-threshold-ms MS   Maximum difference between chunk latency scores (default 8).
--extra-chunks N          Extra valid chunks for consistency/precision (default 14, range 0..=20).
--uncertainty-ms MS       Target nominal chunk-mean t95 half-width (default 3, range 1..=1000).
--delivery-threshold-pct N Maximum movement delivery difference in percentage points (default 10, range 1..=100).
--duration-ms MS          Move duration in milliseconds (shorthand for single duration).
--move-durations-ms LIST  Comma-separated move durations in ms (default 250,500,1000).
--move-repeats N          Repetitions per move speed (default 49, range 1..=100).
--hz HZ                   Move send rate in Hz (default 500, range 10..=2000).
--passive-s N             Duration in seconds to observe passive frame pacing without movements (default 15 for visual, range 0..=3600).
--json PATH               Write benchmark results and statistics to a JSON file.

Aliases: --sweep-durations-ms, --sweep-repeats, --idle-s, --video-drift-s.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaptureOptions {
    fullscreen: bool,
    trials: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    Help,
    CaptureHelp,
    Fps(capture::FpsMode),
    HidHelp,
    Capture(CaptureOptions),
    Hid(Box<hid::HidOptions>),
}

fn run() -> io::Result<()> {
    match parse_command(std::env::args().skip(1))? {
        Command::Help => {
            println!("{USAGE}");
            Ok(())
        }
        Command::CaptureHelp => {
            println!("{CAPTURE_USAGE}");
            Ok(())
        }
        Command::HidHelp => {
            println!("{HID_USAGE}");
            Ok(())
        }
        Command::Capture(options) => run_capture(options),
        Command::Fps(mode) => capture::run_fps(mode),
        Command::Hid(options) => hid::run(*options),
    }
}

fn parse_command<I, S>(arguments: I) -> io::Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut arguments = arguments.into_iter();
    match arguments.next().as_ref().map(AsRef::as_ref) {
        Some("--help" | "-h") => Ok(Command::Help),
        Some("capture") => parse_capture(arguments),
        Some("fps") => {
            let mode = match arguments.next().as_ref().map(AsRef::as_ref) {
                None => capture::FpsMode::Unmapped,
                Some("--decode") => capture::FpsMode::DecodePanel,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Usage: benchmark fps [--decode] (stop with Ctrl+C)",
                    ));
                }
            };
            if arguments.next().is_some() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Usage: benchmark fps [--decode] (stop with Ctrl+C)",
                ));
            }
            Ok(Command::Fps(mode))
        }
        Some("hid") => parse_hid(arguments),
        Some(command) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Unknown command {command:?}; use --help"),
        )),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Missing command; use 'benchmark --help'",
        )),
    }
}

fn parse_capture<I, S>(arguments: I) -> io::Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut fullscreen = false;
    let mut trials = 100;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let argument = argument.as_ref();
        match argument {
            "--fullscreen" => fullscreen = true,
            "--trials" => trials = parse_bounded(&mut arguments, "--trials", 1, 10_000)?,
            "--help" | "-h" => return Ok(Command::CaptureHelp),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Unknown option {argument:?}; use 'benchmark capture --help'"),
                ));
            }
        }
    }
    Ok(Command::Capture(CaptureOptions { fullscreen, trials }))
}

fn parse_hid<I, S>(arguments: I) -> io::Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut diagnostic_only = false;
    let mut diagnostic_s = 15;
    let mut capture_drop_pct = 30;
    let mut capture_wait_s = 60;
    let mut quality = quality::QualityOptions::default();
    let mut backend = hid::HidBackend::Direct;
    let mut host = None;
    let mut targets = Vec::new();
    let mut trials = 350;
    let mut duration_ms = 1_000;
    let mut custom_duration = false;
    let mut move_durations_ms = Vec::new();
    let mut move_repeats = 49;
    let mut hz = 500;
    let mut passive_s = 15;
    let mut json = None;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let argument = argument.as_ref();
        match argument {
            "--diagnostic-only" => diagnostic_only = true,
            "--diagnostic-s" => {
                diagnostic_s = parse_bounded(&mut arguments, argument, 1, 120)? as u64
            }
            "--capture-drop-pct" => {
                capture_drop_pct = parse_bounded(&mut arguments, argument, 1, 90)? as u8
            }
            "--capture-wait-s" => {
                capture_wait_s = parse_bounded(&mut arguments, argument, 6, 120)? as u64
            }
            "--capture-map-ms" => {
                quality.capture_timing.mapping_ms =
                    parse_bounded(&mut arguments, argument, 1, 100)? as u64;
            }
            "--capture-gap-pct" => {
                quality.capture_timing.gap_pct =
                    parse_bounded(&mut arguments, argument, 1, 100)? as u8;
            }
            "--extra-chunks" => {
                quality.extra_chunks = parse_bounded(&mut arguments, argument, 0, 20)?
            }
            "--uncertainty-ms" => {
                quality.uncertainty = std::time::Duration::from_millis(parse_bounded(
                    &mut arguments,
                    argument,
                    1,
                    1000,
                )? as u64);
            }
            "--chunks" => quality.chunks = parse_bounded(&mut arguments, argument, 3, 20)?,
            "--bad-chunks" => quality.bad_chunks = parse_bounded(&mut arguments, argument, 1, 20)?,
            "--scenario-retries" => {
                quality.scenario_retries = parse_bounded(&mut arguments, argument, 0, 3)?
            }
            "--delivery-threshold-pct" => {
                quality.delivery_threshold_pct =
                    parse_bounded(&mut arguments, argument, 1, 100)? as u8
            }
            "--chunk-threshold-ms" => {
                quality.threshold = std::time::Duration::from_millis(parse_bounded(
                    &mut arguments,
                    argument,
                    1,
                    1000,
                )? as u64)
            }
            "--backend" => {
                backend = match arguments.next().as_ref().map(AsRef::as_ref) {
                    Some("direct") => hid::HidBackend::Direct,
                    Some("portal") => hid::HidBackend::Portal,
                    Some("visual") => hid::HidBackend::Visual,
                    Some(other) => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "Unknown --backend {other:?}; expected 'direct', 'portal', or 'visual'"
                            ),
                        ));
                    }
                    None => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "--backend requires a backend name",
                        ));
                    }
                };
            }
            "--host" => {
                if host.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--host may only be specified once",
                    ));
                }
                host = Some(parse_path(&mut arguments, "--host")?);
            }
            "--target" => targets.push(parse_path(&mut arguments, "--target")?),
            "--trials" => trials = parse_bounded(&mut arguments, "--trials", 1, 10_000)?,
            "--duration-ms" => {
                duration_ms = parse_bounded(&mut arguments, "--duration-ms", 100, 60_000)? as u64;
                custom_duration = true;
            }
            "--move-durations-ms" | "--sweep-durations-ms" => {
                let flag = argument;
                let list = arguments.next().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{flag} requires a comma-separated list of durations"),
                    )
                })?;
                move_durations_ms.clear();
                for item in list.as_ref().split(',') {
                    let item = item.trim();
                    if item.is_empty() {
                        continue;
                    }
                    let parsed: u64 = item.parse().map_err(|_| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("Invalid duration in {flag}: {item:?}"),
                        )
                    })?;
                    if !(100..=60_000).contains(&parsed) {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!("{flag} item {parsed} outside range 100..=60000"),
                        ));
                    }
                    move_durations_ms.push(parsed);
                }
                if move_durations_ms.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{flag} list cannot be empty"),
                    ));
                }
            }
            "--move-repeats" | "--sweep-repeats" => {
                move_repeats = parse_bounded(&mut arguments, argument, 1, 100)?;
            }
            "--hz" => hz = parse_bounded(&mut arguments, "--hz", 10, 2_000)? as u32,
            "--passive-s" | "--idle-s" | "--video-drift-s" => {
                passive_s = parse_bounded(&mut arguments, argument, 0, 3_600)? as u64;
            }
            "--json" => {
                if json.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "--json may only be specified once",
                    ));
                }
                json = Some(parse_path(&mut arguments, "--json")?);
            }
            "--help" | "-h" => return Ok(Command::HidHelp),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Unknown option {argument:?}; use 'benchmark hid --help'"),
                ));
            }
        }
    }
    if diagnostic_only && backend != hid::HidBackend::Visual {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--diagnostic-only requires --backend visual",
        ));
    }
    if backend != hid::HidBackend::Direct && host.is_some() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--host can only be used with --backend direct",
        ));
    }
    if backend == hid::HidBackend::Visual && !targets.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "--target cannot be used with --backend visual",
        ));
    }
    if move_durations_ms.is_empty() {
        if custom_duration {
            move_durations_ms.push(duration_ms);
        } else {
            // Default 3-speed ladder: 250ms (fast), 500ms (medium), 1000ms (normal)
            move_durations_ms = vec![250, 500, 1000];
        }
    }
    Ok(Command::Hid(Box::new(hid::HidOptions {
        quality,
        diagnostic_only,
        diagnostic_s,
        capture_drop_pct,
        capture_wait_s,
        backend,
        host,
        targets,
        trials,
        duration_ms,
        move_durations_ms,
        move_repeats,
        hz,
        passive_s,
        json,
    })))
}

fn parse_bounded<I, S>(arguments: &mut I, flag: &str, min: usize, max: usize) -> io::Result<usize>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    arguments
        .next()
        .and_then(|value| value.as_ref().parse::<usize>().ok())
        .filter(|count| (min..=max).contains(count))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{flag} requires an integer from {min} to {max}"),
            )
        })
}

fn parse_path<I, S>(arguments: &mut I, flag: &str) -> io::Result<PathBuf>
where
    I: Iterator<Item = S>,
    S: AsRef<str>,
{
    arguments
        .next()
        .map(|value| value.as_ref().to_owned())
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{flag} requires a non-empty device path"),
            )
        })
}

fn run_capture(options: CaptureOptions) -> io::Result<()> {
    let connection = Connection::connect_to_env().map_err(|error| {
        io::Error::new(
            io::ErrorKind::NotConnected,
            format!("Cannot connect to Wayland: {error}"),
        )
    })?;
    let (globals, queue) =
        registry_queue_init::<WaylandState>(&connection).map_err(io::Error::other)?;
    let qh = queue.handle();
    let mut event_loop = EventLoop::<WaylandState>::try_new()?;
    WaylandSource::new(connection.clone(), queue)
        .insert(event_loop.handle())
        .map_err(io::Error::other)?;
    let mut state = WaylandState::new(&globals, &qh, options.fullscreen)?;
    let (ping, source) = make_ping()?;
    event_loop
        .handle()
        .insert_source(source, |_, _, _| {})
        .map_err(|error| io::Error::other(error.to_string()))?;
    let mut capture: Option<capture::Capture> = None;
    let mut measurement = measurement::Measurement::new(options.trials);
    loop {
        let timeout = measurement
            .deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        event_loop.dispatch(timeout, &mut state)?;
        let window = &mut state.color_window;
        if window.is_closed() {
            measurement.print_summary();
            return Ok(());
        }
        if let Some(capture) = capture.as_mut() {
            for observation in capture.observations.try_iter().take(128) {
                if let Err(error) = measurement.observe(&observation) {
                    measurement.print_summary();
                    return Err(error);
                }
            }
            if let Err(error) = capture.check() {
                measurement.print_summary();
                return Err(error);
            }
        }
        measurement.advance(Instant::now());
        if measurement.is_finished() {
            measurement.print_summary();
            return Ok(());
        }
        if let Some(color) = measurement.desired_color() {
            window.set_color(color);
        }
        // Includes helper submission work, compositor scheduling, and capture.
        // Both this timestamp and the appsink timestamp use Instant.
        let submitted_at = Instant::now();
        if window.submit_pending()? {
            match connection.flush() {
                Ok(()) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(io::Error::other(error)),
            }
            measurement.submitted(window.color(), submitted_at);
            if capture.is_none() {
                eprintln!(
                    "Select ‘KVM benchmark — color target’ (or a viewer window) in the sharing dialog (120-second timeout)."
                );
                capture = Some(capture::Capture::start(ping.clone())?);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_top_level_capture_and_hid_commands() {
        assert_eq!(parse_command(["--help"]).unwrap(), Command::Help);
        assert_eq!(
            parse_command(["fps"]).unwrap(),
            Command::Fps(capture::FpsMode::Unmapped)
        );
        assert_eq!(
            parse_command(["fps", "--decode"]).unwrap(),
            Command::Fps(capture::FpsMode::DecodePanel)
        );
        assert!(parse_command(["fps", "--trials", "1"]).is_err());
        assert_eq!(
            parse_command(["capture", "--help"]).unwrap(),
            Command::CaptureHelp
        );
        assert_eq!(parse_command(["hid", "--help"]).unwrap(), Command::HidHelp);
        assert_eq!(
            parse_command(["capture"]).unwrap(),
            Command::Capture(CaptureOptions {
                fullscreen: false,
                trials: 100,
            })
        );
        assert_eq!(
            parse_command(["capture", "--fullscreen", "--trials", "60"]).unwrap(),
            Command::Capture(CaptureOptions {
                fullscreen: true,
                trials: 60,
            })
        );
        assert_eq!(
            parse_command(["hid"]).unwrap(),
            Command::Hid(Box::new(hid::HidOptions {
                quality: quality::QualityOptions::default(),
                diagnostic_only: false,
                diagnostic_s: 15,
                capture_drop_pct: 30,
                capture_wait_s: 60,
                backend: hid::HidBackend::Direct,
                host: None,
                targets: Vec::new(),
                trials: 350,
                duration_ms: 1_000,
                move_durations_ms: vec![250, 500, 1000],
                move_repeats: 49,
                hz: 500,
                passive_s: 15,
                json: None,
            }))
        );
        assert_eq!(
            parse_command([
                "hid",
                "--backend",
                "direct",
                "--host",
                "/dev/ttyACM0",
                "--target",
                "/dev/input/event10",
                "--target",
                "/dev/input/event11",
                "--trials",
                "50",
            ])
            .unwrap(),
            Command::Hid(Box::new(hid::HidOptions {
                quality: quality::QualityOptions::default(),
                diagnostic_only: false,
                diagnostic_s: 15,
                capture_drop_pct: 30,
                capture_wait_s: 60,
                backend: hid::HidBackend::Direct,
                host: Some(PathBuf::from("/dev/ttyACM0")),
                targets: vec![
                    PathBuf::from("/dev/input/event10"),
                    PathBuf::from("/dev/input/event11"),
                ],
                trials: 50,
                duration_ms: 1_000,
                move_durations_ms: vec![250, 500, 1000],
                move_repeats: 49,
                hz: 500,
                passive_s: 15,
                json: None,
            }))
        );
        assert_eq!(
            parse_command([
                "hid",
                "--backend",
                "portal",
                "--trials",
                "15",
                "--duration-ms",
                "800",
                "--hz",
                "250",
            ])
            .unwrap(),
            Command::Hid(Box::new(hid::HidOptions {
                quality: quality::QualityOptions::default(),
                diagnostic_only: false,
                diagnostic_s: 15,
                capture_drop_pct: 30,
                capture_wait_s: 60,
                backend: hid::HidBackend::Portal,
                host: None,
                targets: Vec::new(),
                trials: 15,
                duration_ms: 800,
                move_durations_ms: vec![800],
                move_repeats: 49,
                hz: 250,
                passive_s: 15,
                json: None,
            }))
        );
        assert_eq!(
            parse_command(["hid", "--backend", "visual"]).unwrap(),
            Command::Hid(Box::new(hid::HidOptions {
                quality: quality::QualityOptions::default(),
                diagnostic_only: false,
                diagnostic_s: 15,
                capture_drop_pct: 30,
                capture_wait_s: 60,
                backend: hid::HidBackend::Visual,
                host: None,
                targets: Vec::new(),
                trials: 350,
                duration_ms: 1_000,
                move_durations_ms: vec![250, 500, 1000],
                move_repeats: 49,
                hz: 500,
                passive_s: 15,
                json: None,
            }))
        );
        assert_eq!(
            parse_command([
                "hid",
                "--move-durations-ms",
                "150,300,600",
                "--move-repeats",
                "5",
                "--passive-s",
                "30",
            ])
            .unwrap(),
            Command::Hid(Box::new(hid::HidOptions {
                quality: quality::QualityOptions::default(),
                diagnostic_only: false,
                diagnostic_s: 15,
                capture_drop_pct: 30,
                capture_wait_s: 60,
                backend: hid::HidBackend::Direct,
                host: None,
                targets: Vec::new(),
                trials: 350,
                duration_ms: 1_000,
                move_durations_ms: vec![150, 300, 600],
                move_repeats: 5,
                hz: 500,
                passive_s: 30,
                json: None,
            }))
        );
        assert_eq!(
            parse_command([
                "hid",
                "--sweep-durations-ms",
                "150,300,600",
                "--sweep-repeats",
                "5",
                "--idle-s",
                "0",
            ])
            .unwrap(),
            Command::Hid(Box::new(hid::HidOptions {
                quality: quality::QualityOptions::default(),
                diagnostic_only: false,
                diagnostic_s: 15,
                capture_drop_pct: 30,
                capture_wait_s: 60,
                backend: hid::HidBackend::Direct,
                host: None,
                targets: Vec::new(),
                trials: 350,
                duration_ms: 1_000,
                move_durations_ms: vec![150, 300, 600],
                move_repeats: 5,
                hz: 500,
                passive_s: 0,
                json: None,
            }))
        );
        assert_eq!(
            parse_command(["hid", "--json", "report.json"]).unwrap(),
            Command::Hid(Box::new(hid::HidOptions {
                quality: quality::QualityOptions::default(),
                diagnostic_only: false,
                diagnostic_s: 15,
                capture_drop_pct: 30,
                capture_wait_s: 60,
                backend: hid::HidBackend::Direct,
                host: None,
                targets: Vec::new(),
                trials: 350,
                duration_ms: 1_000,
                move_durations_ms: vec![250, 500, 1000],
                move_repeats: 49,
                hz: 500,
                passive_s: 15,
                json: Some(PathBuf::from("report.json")),
            }))
        );
    }

    #[test]
    fn parses_quality_options_and_rejects_unbounded_retry_settings() {
        let Command::Hid(options) = parse_command([
            "hid",
            "--chunks",
            "7",
            "--bad-chunks",
            "3",
            "--scenario-retries",
            "2",
            "--chunk-threshold-ms",
            "40",
            "--delivery-threshold-pct",
            "8",
            "--extra-chunks",
            "4",
            "--uncertainty-ms",
            "2",
            "--capture-map-ms",
            "5",
            "--capture-gap-pct",
            "7",
        ])
        .unwrap() else {
            panic!("expected HID command")
        };
        assert_eq!(options.quality.chunks, 7);
        assert_eq!(options.quality.bad_chunks, 3);
        assert_eq!(options.quality.delivery_threshold_pct, 8);
        assert_eq!(options.quality.scenario_retries, 2);
        assert_eq!(options.quality.extra_chunks, 4);
        assert_eq!(
            options.quality.uncertainty,
            std::time::Duration::from_millis(2)
        );
        assert_eq!(options.quality.capture_timing.mapping_ms, 5);
        assert_eq!(options.quality.capture_timing.gap_pct, 7);
        assert!(parse_command(["hid", "--extra-chunks", "0"]).is_ok());
        assert_eq!(
            options.quality.threshold,
            std::time::Duration::from_millis(40)
        );
        for (flag, value) in [
            ("--chunks", "2"),
            ("--chunks", "21"),
            ("--bad-chunks", "0"),
            ("--scenario-retries", "4"),
            ("--chunk-threshold-ms", "0"),
            ("--delivery-threshold-pct", "0"),
            ("--delivery-threshold-pct", "101"),
            ("--extra-chunks", "21"),
            ("--extra-chunks", "-1"),
            ("--uncertainty-ms", "0"),
            ("--uncertainty-ms", "1001"),
            ("--capture-map-ms", "0"),
            ("--capture-map-ms", "101"),
            ("--capture-gap-pct", "0"),
            ("--capture-gap-pct", "101"),
        ] {
            assert!(parse_command(["hid", flag, value]).is_err());
            assert!(parse_command(["hid", flag]).is_err());
        }
    }

    #[test]
    fn diagnostic_mode_requires_visual_backend_and_bounds_capture_guard_options() {
        assert!(parse_command(["hid", "--diagnostic-only"]).is_err());
        let Command::Hid(options) = parse_command([
            "hid",
            "--backend",
            "visual",
            "--diagnostic-only",
            "--diagnostic-s",
            "20",
            "--capture-drop-pct",
            "25",
            "--capture-wait-s",
            "30",
        ])
        .unwrap() else {
            panic!("expected diagnostic HID command")
        };
        assert!(options.diagnostic_only);
        assert_eq!(options.diagnostic_s, 20);
        assert_eq!(options.capture_drop_pct, 25);
        assert_eq!(options.capture_wait_s, 30);
        for (flag, value) in [
            ("--diagnostic-s", "0"),
            ("--diagnostic-s", "121"),
            ("--capture-drop-pct", "0"),
            ("--capture-drop-pct", "91"),
            ("--capture-wait-s", "5"),
            ("--capture-wait-s", "121"),
        ] {
            assert!(parse_command(["hid", "--backend", "visual", flag, value]).is_err());
        }
    }

    #[test]
    fn rejects_missing_and_invalid_arguments() {
        for invalid in [
            &[][..],
            &["--fullscreen"][..],
            &["unknown"][..],
            &["capture", "--unknown"][..],
            &["capture", "--blink"][..],
            &["capture", "--capture"][..],
            &["capture", "--measure"][..],
            &["capture", "--trials"][..],
            &["capture", "--trials", "0"][..],
            &["capture", "--trials", "10001"][..],
            &["hid", "--unknown"][..],
            &["hid", "--test", "mouse"][..],
            &["hid", "--duration-ms", "50"][..],
            &["hid", "--move-durations-ms"][..],
            &["hid", "--move-durations-ms", ""][..],
            &["hid", "--move-durations-ms", "abc"][..],
            &["hid", "--move-durations-ms", "50"][..],
            &["hid", "--move-durations-ms", "70000"][..],
            &["hid", "--sweep-durations-ms"][..],
            &["hid", "--sweep-durations-ms", ""][..],
            &["hid", "--sweep-durations-ms", "abc"][..],
            &["hid", "--sweep-durations-ms", "50"][..],
            &["hid", "--sweep-durations-ms", "70000"][..],
            &["hid", "--move-repeats"][..],
            &["hid", "--move-repeats", "0"][..],
            &["hid", "--move-repeats", "101"][..],
            &["hid", "--sweep-repeats"][..],
            &["hid", "--sweep-repeats", "0"][..],
            &["hid", "--sweep-repeats", "101"][..],
            &["hid", "--passive-s"][..],
            &["hid", "--passive-s", ""][..],
            &["hid", "--passive-s", "abc"][..],
            &["hid", "--passive-s", "4000"][..],
            &["hid", "--hz", "5"][..],
            &["hid", "--json"][..],
            &["hid", "--json", ""][..],
            &["hid", "--json", "a.json", "--json", "b.json"][..],
            &["hid", "--backend"][..],
            &["hid", "--backend", "other"][..],
            &["hid", "--backend", "portal", "--host", "/dev/ttyACM0"][..],
            &["hid", "--backend", "visual", "--host", "/dev/ttyACM0"][..],
            &[
                "hid",
                "--backend",
                "visual",
                "--target",
                "/dev/input/event0",
            ][..],
            &["hid", "--host"][..],
            &["hid", "--host", ""][..],
            &["hid", "--host", "/dev/ttyACM0", "--host", "/dev/ttyACM1"][..],
            &["hid", "--target"][..],
            &["hid", "--target", ""][..],
            &["hid", "--trials", "0"][..],
        ] {
            assert_eq!(
                parse_command(invalid).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "arguments={invalid:?}"
            );
        }
    }
}
