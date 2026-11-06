//! Ultra-low-latency native KVM benchmark target application.
//! Replaces benchmark/target.html without GPU runtime overhead.
//!
//! Uses winit + softbuffer for direct CPU pixel buffer presentation.
//! Renders the 20x10 binary packet grid decoded by benchmark visual mode.
#![forbid(unsafe_code)]

mod health;
mod pacing;
mod painting;
mod panel;
mod progress;
#[path = "../../progress_control.rs"]
mod progress_control;
mod stats;
#[path = "../../timing.rs"]
mod timing;
#[path = "../../visual_wire.rs"]
mod visual_wire;

use health::{DEFAULT_STALL_THRESHOLD, HealthMonitor};
use pacing::FramePacing;
use painting::{Damage, Painting};
use stats::{DrawKind, TargetStats};
use visual_wire::{BODY_BITS, crc16_ccitt, rotate_body};

use std::{
    io,
    num::NonZeroU32,
    process::ExitCode,
    sync::Arc,
    time::{Duration, Instant},
};
use winit::{
    application::ApplicationHandler,
    dpi::PhysicalSize,
    event::{ElementState, MouseButton, WindowEvent},
    event_loop::{ActiveEventLoop, ControlFlow, EventLoop},
    keyboard::{KeyCode, PhysicalKey},
    raw_window_handle::{HasDisplayHandle, RawDisplayHandle},
    window::{Fullscreen, Window, WindowId},
};

const FLAG_HAS_POINTER: u8 = 0x01;
const FLAG_HEALTH_SUPPORTED: u8 = 0x02;
const RING_CAPACITY: usize = 3;
const HEALTH_CHECK_INTERVAL: Duration = Duration::from_millis(20);
const SHIFT_INTERVAL: Duration = Duration::from_millis(500);

fn panel_shift(elapsed: Duration) -> u8 {
    ((elapsed.as_nanos() / SHIFT_INTERVAL.as_nanos()) % BODY_BITS as u128) as u8
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct KeyTransition {
    code: u16,
    pressed: bool,
}

#[derive(Debug)]
struct BenchmarkState {
    has_pointer: bool,
    // Supported from startup; wire values wrap modulo 64.
    health_counter: Option<u8>,
    frame_seq: u16,
    move_seq: u16,
    cursor_x: u16,
    cursor_y: u16,
    key_seq: u16,
    ring: [KeyTransition; RING_CAPACITY],
    held_codes: [bool; 512],
}

impl Default for BenchmarkState {
    fn default() -> Self {
        Self {
            has_pointer: false,
            health_counter: Some(0),
            frame_seq: 0,
            move_seq: 0,
            cursor_x: 2048,
            cursor_y: 2048,
            key_seq: 0,
            ring: [KeyTransition::default(); RING_CAPACITY],
            held_codes: [false; 512],
        }
    }
}

impl BenchmarkState {
    #[inline(always)]
    fn is_held(&self, code: u16) -> bool {
        (code as usize) < self.held_codes.len() && self.held_codes[code as usize]
    }

    #[inline(always)]
    fn set_held(&mut self, code: u16, held: bool) {
        if (code as usize) < self.held_codes.len() {
            self.held_codes[code as usize] = held;
        }
    }

    fn push_transition(&mut self, code: u16, pressed: bool) {
        for i in (1..RING_CAPACITY).rev() {
            self.ring[i] = self.ring[i - 1];
        }
        self.ring[0] = KeyTransition {
            code: code & 0x7FFF,
            pressed,
        };
        self.key_seq = self.key_seq.wrapping_add(1);
    }

    fn encode_packet(&self, shift: u8) -> [u8; 20] {
        let mut bytes = [0_u8; 20];
        bytes[0] = shift % BODY_BITS as u8;
        bytes[1] = if self.has_pointer {
            FLAG_HAS_POINTER
        } else {
            0
        };
        if let Some(counter) = self.health_counter {
            bytes[1] |= FLAG_HEALTH_SUPPORTED | ((counter & 0x3f) << 2);
        }
        bytes[2..4].copy_from_slice(&self.frame_seq.to_be_bytes());
        bytes[4..6].copy_from_slice(&self.move_seq.to_be_bytes());
        bytes[6..8].copy_from_slice(&self.cursor_x.to_be_bytes());
        bytes[8..10].copy_from_slice(&self.cursor_y.to_be_bytes());
        bytes[10..12].copy_from_slice(&self.key_seq.to_be_bytes());
        for (index, item) in self.ring.iter().enumerate() {
            let word = (u16::from(item.pressed) << 15) | (item.code & 0x7FFF);
            let offset = 12 + index * 2;
            bytes[offset..offset + 2].copy_from_slice(&word.to_be_bytes());
        }
        let crc = crc16_ccitt(&bytes[1..18]);
        bytes[18..20].copy_from_slice(&crc.to_be_bytes());
        rotate_body(&bytes, usize::from(bytes[0]))
    }
}

fn evdev_code_from_key(key: KeyCode) -> Option<u16> {
    use KeyCode::*;
    Some(match key {
        Escape => 1,
        Digit1 => 2,
        Digit2 => 3,
        Digit3 => 4,
        Digit4 => 5,
        Digit5 => 6,
        Digit6 => 7,
        Digit7 => 8,
        Digit8 => 9,
        Digit9 => 10,
        Digit0 => 11,
        Minus => 12,
        Equal => 13,
        Backspace => 14,
        Tab => 15,
        KeyQ => 16,
        KeyW => 17,
        KeyE => 18,
        KeyR => 19,
        KeyT => 20,
        KeyY => 21,
        KeyU => 22,
        KeyI => 23,
        KeyO => 24,
        KeyP => 25,
        BracketLeft => 26,
        BracketRight => 27,
        Enter => 28,
        ControlLeft => 29,
        KeyA => 30,
        KeyS => 31,
        KeyD => 32,
        KeyF => 33,
        KeyG => 34,
        KeyH => 35,
        KeyJ => 36,
        KeyK => 37,
        KeyL => 38,
        Semicolon => 39,
        Quote => 40,
        Backquote => 41,
        ShiftLeft => 42,
        Backslash => 43,
        KeyZ => 44,
        KeyX => 45,
        KeyC => 46,
        KeyV => 47,
        KeyB => 48,
        KeyN => 49,
        KeyM => 50,
        Comma => 51,
        Period => 52,
        Slash => 53,
        ShiftRight => 54,
        AltLeft => 56,
        Space => 57,
        CapsLock => 58,
        ControlRight => 97,
        AltRight => 100,
        ArrowUp => 103,
        ArrowLeft => 105,
        ArrowRight => 106,
        ArrowDown => 108,
        _ => return None,
    })
}

struct App {
    window: Option<Arc<Window>>,
    surface: Option<softbuffer::Surface<Arc<Window>, Arc<Window>>>,
    painting: Painting,
    state: BenchmarkState,
    health: HealthMonitor,
    stats: TargetStats,
    started_at: Instant,
    pacing: FramePacing,
    next_health_check: Instant,
    animation_retry_at: Instant,
    pointer_dirty: bool,
    size: (u32, u32),
    start_fullscreen: bool,
    cell_size: u32,
}

impl App {
    fn new(options: TargetOptions) -> Self {
        let now = Instant::now();
        Self {
            window: None,
            surface: None,
            painting: Painting::default(),
            state: BenchmarkState::default(),
            health: HealthMonitor::new(options.stall_threshold),
            stats: TargetStats::new(now),
            started_at: now,
            pacing: FramePacing::timer(now),
            next_health_check: now,
            animation_retry_at: now,
            pointer_dirty: false,
            size: (1280, 720),
            start_fullscreen: options.fullscreen,
            cell_size: options.cell_size,
        }
    }
}

impl App {
    fn handle_progress_key(&mut self, key: KeyCode, state: ElementState, repeat: bool) -> bool {
        let Some(progress) = progress::command_from_key(key) else {
            return false;
        };
        if state == ElementState::Pressed && !repeat && self.painting.set_progress(progress) {
            self.render_and_present(DrawKind::Input);
        }
        // Reserve both edges, including repeats, without touching the packet.
        true
    }

    fn render_and_present(&mut self, kind: DrawKind) {
        // A scheduled or direct input submission includes all moves received
        // so far. Coalesce pointer events within one event-loop batch only.
        self.pointer_dirty = false;
        let (w, h) = self.size;
        if w < 100 || h < 100 {
            self.animation_retry_at = Instant::now() + HEALTH_CHECK_INTERVAL;
            return;
        }

        let Some(surface) = self.surface.as_mut() else {
            return;
        };

        let started = Instant::now();
        if matches!(kind, DrawKind::Animation) {
            self.stats.animation_started(started);
        }
        let mut buffer = match surface.buffer_mut() {
            Ok(buf) => buf,
            Err(error) => {
                let finished = Instant::now();
                self.stats.acquired(finished.duration_since(started), false);
                let submission_gap = self.health.submission_gap(finished);
                let reported = self.health.submission(started, finished, false);
                self.state.health_counter = Some(self.health.counter());
                self.animation_retry_at = finished + HEALTH_CHECK_INTERVAL;
                if reported {
                    eprintln!(
                        "Target health: counter={} source=acquire acquire_ms={:.1} submission_gap_ms={} error={error}",
                        self.health.counter(),
                        finished.duration_since(started).as_secs_f64() * 1000.0,
                        format_millis(submission_gap)
                    );
                }
                return;
            }
        };
        let acquired = Instant::now();
        self.stats.acquired(acquired.duration_since(started), true);

        let packet = self
            .state
            .encode_packet(panel_shift(acquired.duration_since(self.started_at)));

        let age = buffer.age();
        let painted = self
            .painting
            .paint(&mut buffer, (w, h), &packet, self.cell_size, age);

        // Submission completion does not establish physical presentation time.
        // Input never waits for or rearms the animation callback.
        if painted.is_ok()
            && matches!(kind, DrawKind::Animation)
            && let Some(window) = &self.window
        {
            window.pre_present_notify();
        }
        let submitting = Instant::now();
        let result = painted.and_then(|damage| {
            match damage {
                Damage::Full => buffer.present(),
                Damage::Regions { panel, progress } => {
                    // Panel bounds fit the u32-sized surface, and its grid has
                    // nonzero dimensions. Fall back to full damage otherwise.
                    match (
                        NonZeroU32::new(panel.width as u32),
                        NonZeroU32::new(panel.height as u32),
                    ) {
                        (Some(width), Some(height)) => {
                            let panel_rect = softbuffer::Rect {
                                x: panel.x as u32,
                                y: panel.y as u32,
                                width,
                                height,
                            };
                            let regions = [panel_rect, progress.unwrap_or(panel_rect)];
                            buffer.present_with_damage(
                                &regions[..if progress.is_some() { 2 } else { 1 }],
                            )
                        }
                        _ => buffer.present(),
                    }
                }
            }
            .map_err(|error| io::Error::other(error.to_string()))
        });
        let finished = Instant::now();
        self.painting.submitted(result.is_ok());
        self.stats.submitted(
            kind,
            submitting.duration_since(acquired),
            finished.duration_since(submitting),
            result.is_ok(),
        );
        let submission_gap = self.health.submission_gap(finished);
        let reported = self.health.submission(started, finished, result.is_ok());
        self.state.health_counter = Some(self.health.counter());
        if result.is_err() {
            self.animation_retry_at = finished + HEALTH_CHECK_INTERVAL;
        }
        if reported {
            eprintln!(
                "Target health: counter={} source=submission acquire_ms={:.1} draw_ms={:.1} submit_ms={:.1} total_ms={:.1} submission_gap_ms={} result={result:?}",
                self.health.counter(),
                acquired.duration_since(started).as_secs_f64() * 1000.0,
                submitting.duration_since(acquired).as_secs_f64() * 1000.0,
                finished.duration_since(submitting).as_secs_f64() * 1000.0,
                finished.duration_since(started).as_secs_f64() * 1000.0,
                format_millis(submission_gap)
            );
        }
    }

    fn toggle_fullscreen(&self) {
        if let Some(window) = &self.window {
            if window.fullscreen().is_some() {
                window.set_fullscreen(None);
            } else {
                window.set_fullscreen(Some(Fullscreen::Borderless(None)));
            }
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let mut attributes = Window::default_attributes()
            .with_title("KVM Benchmark Target")
            .with_inner_size(PhysicalSize::new(1280, 720));

        if self.start_fullscreen {
            attributes = attributes.with_fullscreen(Some(Fullscreen::Borderless(None)));
        }

        let window = match event_loop.create_window(attributes) {
            Ok(w) => Arc::new(w),
            Err(err) => {
                eprintln!("Failed to create window: {err}");
                event_loop.exit();
                return;
            }
        };

        window.set_cursor_visible(false);

        let context = match softbuffer::Context::new(window.clone()) {
            Ok(ctx) => ctx,
            Err(err) => {
                eprintln!("Failed to create softbuffer context: {err}");
                event_loop.exit();
                return;
            }
        };

        let mut surface = match softbuffer::Surface::new(&context, window.clone()) {
            Ok(surf) => surf,
            Err(err) => {
                eprintln!("Failed to create softbuffer surface: {err}");
                event_loop.exit();
                return;
            }
        };

        let size = window.inner_size();
        let (w, h) = (size.width.max(1), size.height.max(1));
        let _ = surface.resize(NonZeroU32::new(w).unwrap(), NonZeroU32::new(h).unwrap());

        self.size = (w, h);
        self.surface = Some(surface);
        self.pacing = match window.display_handle().map(|handle| handle.as_raw()) {
            Ok(RawDisplayHandle::Wayland(_)) => {
                println!("Target animation pacing: Wayland frame callbacks");
                FramePacing::Compositor
            }
            _ => {
                println!("Target animation pacing: 60 Hz timer");
                FramePacing::timer(Instant::now())
            }
        };
        self.window = Some(window);

        self.stats = TargetStats::new(Instant::now());
        self.render_and_present(DrawKind::Animation);
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
            }
            WindowEvent::Resized(new_size) => {
                let w = new_size.width.max(1);
                let h = new_size.height.max(1);
                if self.size != (w, h) {
                    self.painting.invalidate();
                }
                self.size = (w, h);
                if let Some(surface) = self.surface.as_mut() {
                    let _ =
                        surface.resize(NonZeroU32::new(w).unwrap(), NonZeroU32::new(h).unwrap());
                }
                if let Some(window) = &self.window {
                    window.request_redraw();
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                let (w, h) = self.size;
                if w > 0 && h > 0 {
                    let cx = ((position.x / w as f64) * 4095.0)
                        .round()
                        .clamp(0.0, 4095.0) as u16;
                    let cy = ((position.y / h as f64) * 4095.0)
                        .round()
                        .clamp(0.0, 4095.0) as u16;
                    self.state.cursor_x = cx;
                    self.state.cursor_y = cy;
                    self.state.has_pointer = true;
                    self.state.move_seq = self.state.move_seq.wrapping_add(1);
                    // Do not route input through the callback-throttled
                    // animation path. Submit after this batch of input events.
                    self.pointer_dirty = true;
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let code = match button {
                    MouseButton::Left => 272,   // BTN_LEFT
                    MouseButton::Right => 273,  // BTN_RIGHT
                    MouseButton::Middle => 274, // BTN_MIDDLE
                    _ => 0,
                };
                if code > 0 {
                    let pressed = state == ElementState::Pressed;
                    let changed = if pressed {
                        !self.state.is_held(code) && {
                            self.state.set_held(code, true);
                            true
                        }
                    } else {
                        self.state.is_held(code) && {
                            self.state.set_held(code, false);
                            true
                        }
                    };
                    if changed {
                        self.state.push_transition(code, pressed);
                        self.render_and_present(DrawKind::Input);
                    }
                }
            }
            WindowEvent::KeyboardInput { event, .. } => {
                if let PhysicalKey::Code(key_code) = event.physical_key {
                    if key_code == KeyCode::F11 && event.state == ElementState::Pressed {
                        self.toggle_fullscreen();
                        return;
                    }
                    if key_code == KeyCode::Escape && event.state == ElementState::Pressed {
                        event_loop.exit();
                        return;
                    }
                    if self.handle_progress_key(key_code, event.state, event.repeat) {
                        // Progress presses/releases never enter the measured
                        // transition ring. Send these controls between tests.
                        return;
                    }
                    if !event.repeat
                        && let Some(code) = evdev_code_from_key(key_code)
                    {
                        let pressed = event.state == ElementState::Pressed;
                        let changed = if pressed {
                            !self.state.is_held(code) && {
                                self.state.set_held(code, true);
                                true
                            }
                        } else {
                            self.state.is_held(code) && {
                                self.state.set_held(code, false);
                                true
                            }
                        };
                        if changed {
                            self.state.push_transition(code, pressed);
                            self.render_and_present(DrawKind::Input);
                        }
                    }
                }
            }
            WindowEvent::RedrawRequested => {
                self.state.frame_seq = self.state.frame_seq.wrapping_add(1);
                self.render_and_present(DrawKind::Animation);
            }
            _ => {}
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if self.pointer_dirty {
            self.render_and_present(DrawKind::Input);
        }

        // Keep checking submission health even if frame callbacks stop.
        let now = Instant::now();
        if let Some(report) = self.stats.take_report(now) {
            let pacing = match self.pacing {
                FramePacing::Compositor => "compositor",
                FramePacing::Timer { .. } => "timer",
            };
            eprintln!(
                "Target FPS: pacing={} submitted={:.1} animation={:.1} input={:.1} failed={} animation_gap_mean_ms={:.3} animation_gap_max_ms={:.3} acquire_mean_ms={:.3} acquire_max_ms={:.3} draw_mean_ms={:.3} draw_max_ms={:.3} submit_mean_ms={:.3} submit_max_ms={:.3} interval_s={:.1}",
                pacing,
                (report.animation_frames + report.input_frames) as f64 / report.duration_s,
                report.animation_frames as f64 / report.duration_s,
                report.input_frames as f64 / report.duration_s,
                report.failures,
                report.animation_gap.mean_ms,
                report.animation_gap.max_ms,
                report.acquire.mean_ms,
                report.acquire.max_ms,
                report.draw.mean_ms,
                report.draw.max_ms,
                report.submit.mean_ms,
                report.submit.max_ms,
                report.duration_s,
            );
        }
        if now >= self.next_health_check {
            self.next_health_check = now + HEALTH_CHECK_INTERVAL;
            let update_gap = self.health.update_gap(now);
            let submission_gap = self.health.submission_gap(now);
            if self.health.tick(now) {
                eprintln!(
                    "Target health: counter={} source=update update_gap_ms={} submission_gap_ms={}",
                    self.health.counter(),
                    format_millis(update_gap),
                    format_millis(submission_gap)
                );
            }
            self.state.health_counter = Some(self.health.counter());
        }

        if now >= self.animation_retry_at
            && self.pacing.request_due(now)
            && let Some(window) = &self.window
        {
            window.request_redraw();
        }
        let animation_deadline = if self.animation_retry_at > now {
            Some(self.animation_retry_at)
        } else {
            self.pacing.next_deadline()
        };
        let deadline =
            animation_deadline.map_or(self.next_health_check, |at| at.min(self.next_health_check));
        // Input and compositor events interrupt this wait immediately.
        event_loop.set_control_flow(ControlFlow::WaitUntil(deadline));
    }
}

const USAGE: &str =
    "Usage: benchmark-target [--fullscreen|-f] [--health-stall-ms MS] [--cell-size PX]
--health-stall-ms MS  Report application update/submission stalls longer than MS
                      (default 60, range 20..=10000).
--cell-size PX        Panel cell size in target pixels (default 16, range 8..=64).
                      Clamped to fit above the movement guide. Input uses the full window.
Progress controls: 0 = reset, 1..8 = partial, 9 = done (full green bar).
Y = yellow warning while continuing, R = stopped/failed (full red bar).
Yellow/red persist across digit updates until 0 resets progress and color.
Send progress controls only between measurements; both key edges are reserved.";

fn format_millis(duration: Option<Duration>) -> String {
    duration.map_or_else(
        || "n/a".into(),
        |duration| format!("{:.1}", duration.as_secs_f64() * 1000.0),
    )
}

#[derive(Debug, PartialEq, Eq)]
struct TargetOptions {
    fullscreen: bool,
    stall_threshold: Duration,
    cell_size: u32,
}

fn parse_options<I, S>(arguments: I) -> Result<TargetOptions, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut options = TargetOptions {
        fullscreen: false,
        stall_threshold: DEFAULT_STALL_THRESHOLD,
        cell_size: panel::DEFAULT_CELL_SIZE,
    };
    let mut arguments = arguments.into_iter();
    while let Some(argument) = arguments.next() {
        match argument.as_ref() {
            "--fullscreen" | "-f" => options.fullscreen = true,
            "--cell-size" => {
                options.cell_size = arguments
                    .next()
                    .and_then(|v| v.as_ref().parse::<u32>().ok())
                    .filter(|value| (panel::MIN_CELL_SIZE..=panel::MAX_CELL_SIZE).contains(value))
                    .ok_or_else(|| "--cell-size requires target pixels in 8..=64".to_owned())?;
            }
            "--health-stall-ms" => {
                let value = arguments
                    .next()
                    .and_then(|v| v.as_ref().parse::<u64>().ok())
                    .filter(|value| (20..=10_000).contains(value))
                    .ok_or_else(|| {
                        "--health-stall-ms requires milliseconds in 20..=10000".to_owned()
                    })?;
                options.stall_threshold = Duration::from_millis(value);
            }
            other => return Err(format!("Unknown option {other:?}")),
        }
    }
    Ok(options)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let options = match parse_options(args) {
        Ok(options) => options,
        Err(error) => {
            eprintln!("{error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };

    println!("Starting KVM Benchmark Native Target");
    println!("Controls: F11 = Toggle Fullscreen, Escape = Exit");
    println!("Target panel rotation: one bit every 500 ms (152 positions)");
    println!(
        "Progress: 0 = reset, 1..8 = partial, 9 = done, Y = warning, R = failed; use between tests"
    );
    println!(
        "Target panel cell size: {} target pixels (clamped to fit window)",
        options.cell_size
    );
    if options.fullscreen {
        println!("Mode: Fullscreen borderless");
    }

    println!(
        "Target health stall threshold: {} ms",
        options.stall_threshold.as_millis()
    );
    let event_loop = match EventLoop::new() {
        Ok(el) => el,
        Err(err) => {
            eprintln!("Failed to initialize event loop: {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut app = App::new(options);
    if let Err(err) = event_loop.run_app(&mut app) {
        eprintln!("Event loop error: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_uses_elapsed_time_and_wraps_without_counting_submissions() {
        for (millis, expected) in [
            (0, 0),
            (499, 0),
            (500, 1),
            (999, 1),
            (1000, 2),
            (75500, 151),
            (76000, 0),
            (77500, 3),
        ] {
            assert_eq!(panel_shift(Duration::from_millis(millis)), expected);
        }
        assert!(usize::from(panel_shift(Duration::MAX)) < BODY_BITS);
    }

    #[test]
    fn rotating_packets_preserve_measurements_and_crc_at_every_shift() {
        let mut state = BenchmarkState::default();
        state.push_transition(30, true);
        state.frame_seq = 0x1234;
        state.move_seq = 0x5678;
        let unshifted = state.encode_packet(0);
        for shift in 0..BODY_BITS as u8 {
            let packet = state.encode_packet(shift);
            assert_eq!(packet[0], shift);
            let restored = rotate_body(&packet, BODY_BITS - usize::from(shift));
            assert_eq!(restored[1..], unshifted[1..]);
            assert_eq!(
                crc16_ccitt(&restored[1..18]),
                u16::from_be_bytes([restored[18], restored[19]])
            );
        }
    }

    #[test]
    fn progress_keys_are_reserved_without_recording_measurement_transitions() {
        let options = parse_options(std::iter::empty::<&str>()).unwrap();
        let mut app = App::new(options);
        let before = app.state.encode_packet(0);
        for key in [
            KeyCode::Digit0,
            KeyCode::Digit4,
            KeyCode::KeyY,
            KeyCode::Digit9,
            KeyCode::KeyR,
            KeyCode::Numpad0,
        ] {
            assert!(app.handle_progress_key(key, ElementState::Pressed, false));
            assert!(app.handle_progress_key(key, ElementState::Pressed, true));
            assert!(app.handle_progress_key(key, ElementState::Released, false));
            assert_eq!(app.state.encode_packet(0), before);
            assert_eq!(app.state.key_seq, 0);
            assert!(app.state.held_codes.iter().all(|held| !held));
        }
        assert!(!app.handle_progress_key(KeyCode::KeyA, ElementState::Pressed, false));
        assert!(!app.handle_progress_key(KeyCode::Space, ElementState::Released, false));
    }

    #[test]
    fn parses_health_threshold_without_unbounded_or_invalid_settings() {
        assert_eq!(
            parse_options(std::iter::empty::<&str>()).unwrap(),
            TargetOptions {
                fullscreen: false,
                stall_threshold: DEFAULT_STALL_THRESHOLD,
                cell_size: panel::DEFAULT_CELL_SIZE,
            }
        );
        assert_eq!(
            parse_options(["-f", "--health-stall-ms", "80"]).unwrap(),
            TargetOptions {
                fullscreen: true,
                stall_threshold: Duration::from_millis(80),
                cell_size: panel::DEFAULT_CELL_SIZE,
            }
        );
        for value in ["0", "19", "10001", "abc"] {
            assert!(parse_options(["--health-stall-ms", value]).is_err());
        }
        assert!(parse_options(["--health-stall-ms"]).is_err());
        assert!(parse_options(["--unknown"]).is_err());
    }

    #[test]
    fn panel_size_option_is_bounded_and_independent_of_fullscreen() {
        for size in [8, 16, 24, 64] {
            let options =
                parse_options(["--fullscreen", "--cell-size", &size.to_string()]).unwrap();
            assert!(options.fullscreen);
            assert_eq!(options.cell_size, size);
        }
        for size in ["0", "7", "65", "4294967296", "abc"] {
            assert!(parse_options(["--cell-size", size]).is_err());
        }
        assert!(parse_options(["--cell-size"]).is_err());
    }

    #[test]
    fn health_incident_is_retained_in_subsequent_crc_protected_packets() {
        let mut health = HealthMonitor::new(DEFAULT_STALL_THRESHOLD);
        let now = Instant::now();
        let mut state = BenchmarkState::default();
        let initial = state.encode_packet(0);
        assert_eq!(initial[1] & FLAG_HEALTH_SUPPORTED, FLAG_HEALTH_SUPPORTED);
        assert!(health.submission(now, now, false));
        state.health_counter = Some(health.counter());
        for _ in 0..3 {
            let packet = state.encode_packet(0);
            assert_eq!(packet[1] >> 2, 1);
            assert_eq!(
                u16::from_be_bytes([packet[18], packet[19]]),
                crc16_ccitt(&packet[1..18])
            );
            assert_ne!(packet[18..20], initial[18..20]);
        }
    }

    #[test]
    fn health_flags_match_wire_vectors_and_wrap_without_changing_packet_size() {
        for (counter, flags, crc) in [
            (None, 0x01, [0xd7, 0x0e]),
            (Some(0), 0x03, [0xf6, 0xca]),
            (Some(63), 0xff, [0x98, 0x5d]),
            (Some(64), 0x03, [0xf6, 0xca]),
        ] {
            let state = BenchmarkState {
                has_pointer: true,
                health_counter: counter,
                cursor_x: 0,
                cursor_y: 0,
                ..BenchmarkState::default()
            };
            let mut expected = [0; 20];
            expected[1] = flags;
            expected[18..].copy_from_slice(&crc);
            assert_eq!(state.encode_packet(0), expected);
        }
        assert_eq!(BenchmarkState::default().health_counter, Some(0));
    }
}
