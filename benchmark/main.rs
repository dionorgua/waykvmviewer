//! Prototype benchmark driver; owns command dispatch and capture trial execution.
#![forbid(unsafe_code)]

mod capture;
mod color_window;
mod detection;
mod measurement;
mod wayland;

use smithay_client_toolkit::reexports::{
    calloop::{EventLoop, ping::make_ping},
    calloop_wayland_source::WaylandSource,
};
use std::{io, process::ExitCode, time::Instant};
use wayland::WaylandState;
use wayland_client::{Connection, globals::registry_queue_init};

fn main() -> ExitCode {
    env_logger::init();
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

Use 'benchmark <command> --help' for command options.";

const CAPTURE_USAGE: &str = "\
Usage: benchmark capture [--fullscreen] [--trials N]

Opens a Wayland color-target window, captures a window selected through the
ScreenCast portal, measures sequential black-to-red latency trials, and exits.
--fullscreen  Request fullscreen on the compositor-selected output.
--trials N    Number of measurement trials (default 30, maximum 10000).

Close through the window manager or Ctrl+C in the terminal.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CaptureOptions {
    fullscreen: bool,
    trials: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Command {
    Help,
    CaptureHelp,
    Capture(CaptureOptions),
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
        Command::Capture(options) => run_capture(options),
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
        Some(command) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Unknown command {command:?}; use --help"),
        )),
        None => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Missing command; use 'benchmark capture' or --help",
        )),
    }
}

fn parse_capture<I, S>(arguments: I) -> io::Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut fullscreen = false;
    let mut trials = 30;
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        let argument = argument.as_ref();
        match argument {
            "--fullscreen" => fullscreen = true,
            "--trials" => {
                trials = arguments
                    .next()
                    .and_then(|value| value.as_ref().parse::<usize>().ok())
                    .filter(|count| (1..=10_000).contains(count))
                    .ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "--trials requires a count from 1 to 10000",
                        )
                    })?;
            }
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
    fn parses_top_level_and_capture_commands() {
        assert_eq!(parse_command(["--help"]).unwrap(), Command::Help);
        assert_eq!(
            parse_command(["capture", "--help"]).unwrap(),
            Command::CaptureHelp
        );
        assert_eq!(
            parse_command(["capture"]).unwrap(),
            Command::Capture(CaptureOptions {
                fullscreen: false,
                trials: 30,
            })
        );
        assert_eq!(
            parse_command(["capture", "--fullscreen", "--trials", "60"]).unwrap(),
            Command::Capture(CaptureOptions {
                fullscreen: true,
                trials: 60,
            })
        );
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
        ] {
            assert_eq!(
                parse_command(invalid).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "arguments={invalid:?}"
            );
        }
    }
}
