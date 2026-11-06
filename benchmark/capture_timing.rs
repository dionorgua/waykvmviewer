//! Bounded capture timing summaries and a clock-controlled unique-frame rate guard.

use crate::capture_quality::{CaptureTimingOptions, TimingMonitor, TimingState};
pub use crate::timing::TimingStats;

use std::{
    collections::VecDeque,
    io,
    time::{Duration, Instant},
};

const WINDOW: Duration = Duration::from_secs(2);
pub const FPS_LOG_INTERVAL: Duration = Duration::from_secs(5);
const MAX_TIMELINE_SAMPLES: usize = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturePhase {
    Setup,
    Idle,
    RateWait,
    Calibration,
    Chunk,
    Passive,
}

impl CapturePhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Setup => "setup",
            Self::Idle => "idle",
            Self::RateWait => "rate_wait",
            Self::Calibration => "calibration",
            Self::Chunk => "chunk",
            Self::Passive => "passive",
        }
    }
}

#[derive(Clone, Debug)]
pub struct CaptureSample {
    pub t_ms: f64,
    pub unique: bool,
    pub mapping_ms: f64,
    pub processing_ms: f64,
    pub skipped: bool,
}

#[derive(Clone, Debug)]
pub struct PhaseInterval {
    pub phase: CapturePhase,
    pub start_ms: f64,
    pub end_ms: f64,
}

#[derive(Clone, Debug)]
pub struct CaptureTimeline {
    pub duration_ms: f64,
    pub samples: Vec<CaptureSample>,
    pub phases: Vec<PhaseInterval>,
}

pub struct FpsReport {
    pub duration_s: f64,
    pub received_fps: f64,
    pub unique_fps: f64,
    pub skipped_buffers: u64,
    pub timing: TimingState,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RateState {
    pub reference_fps: Option<f64>,
    pub window_fps: Option<f64>,
    pub low_windows: u64,
    pub ready: bool,
    pub timing: TimingState,
}

pub struct RateMonitor {
    started: Instant,
    frames: u64,
    recent: VecDeque<f64>,
    drop_pct: u8,
    good_windows: usize,
    pub state: RateState,
}

impl RateMonitor {
    pub fn new(now: Instant, drop_pct: u8) -> Self {
        Self {
            started: now,
            frames: 0,
            recent: VecDeque::with_capacity(3),
            drop_pct,
            good_windows: 0,
            state: RateState::default(),
        }
    }

    pub fn frame(&mut self, now: Instant) {
        self.poll(now);
        self.frames += 1;
    }

    pub fn poll(&mut self, now: Instant) -> RateState {
        let elapsed = now.saturating_duration_since(self.started);
        let windows = elapsed.as_secs() / WINDOW.as_secs();
        // Four windows suffice to forget old history and detect silence. Never
        // loop without a bound after suspension or a large clock advance.
        for index in 0..windows.min(4) {
            let fps = if index == 0 {
                self.frames as f64 / WINDOW.as_secs_f64()
            } else {
                0.0
            };
            self.finish_window(fps);
            self.frames = 0;
            self.started += WINDOW;
        }
        if windows > 4 {
            self.started = now;
        }
        self.state
    }

    fn finish_window(&mut self, fps: f64) {
        self.state.window_fps = Some(fps);
        if self.recent.len() == 3 {
            self.recent.pop_front();
        }
        self.recent.push_back(fps);
        let ratio = 1.0 - f64::from(self.drop_pct) / 100.0;
        if let Some(reference) = self.state.reference_fps {
            if fps < reference * ratio {
                self.state.low_windows += 1;
                self.good_windows = 0;
            } else {
                self.good_windows = (self.good_windows + 1).min(2);
            }
        }
        if self.recent.len() == 3 {
            let mut rates: Vec<_> = self.recent.iter().copied().collect();
            rates.sort_by(f64::total_cmp);
            if rates[0] > 0.0 && rates[0] >= rates[2] * ratio {
                match self.state.reference_fps {
                    None => {
                        self.state.reference_fps = Some(rates[1]);
                        self.good_windows = 2;
                    }
                    Some(reference) if rates[0] > reference => {
                        self.state.reference_fps = Some(rates[1])
                    }
                    _ => {}
                }
            }
        }
        self.state.ready = self.state.reference_fps.is_some() && self.good_windows >= 2;
    }
}

#[derive(Clone, Debug, Default)]
pub struct CaptureReport {
    pub size: Option<(u32, u32)>,
    pub start_ms: f64,
    pub end_ms: f64,
    pub timeline: Option<CaptureTimeline>,
    pub duration_s: f64,
    pub frames: u64,
    pub skipped_buffers: u64,
    pub unique_frames: u64,
    pub unique_fps: f64,
    pub frame_age_unknown: u64,
    pub interval_ms: TimingStats,
    pub mapping_ms: TimingStats,
    pub processing_ms: TimingStats,
    pub frame_age_ms: TimingStats,
    pub rate: RateState,
    pub low_windows: u64,
    pub bad_timing_windows: u64,
}

struct Accumulator {
    started: Instant,
    previous: Option<Instant>,
    report: CaptureReport,
    initial_low_windows: u64,
    initial_bad_timing_windows: u64,
}

impl Accumulator {
    fn new(now: Instant, initial_low_windows: u64, initial_bad_timing_windows: u64) -> Self {
        Self {
            started: now,
            previous: None,
            report: CaptureReport::default(),
            initial_low_windows,
            initial_bad_timing_windows,
        }
    }

    fn observe(
        &mut self,
        arrived_at: Instant,
        mapping: Duration,
        processing: Duration,
        age: Option<Duration>,
        skipped: bool,
    ) {
        self.report.frames += 1;
        if let Some(previous) = self.previous {
            self.report
                .interval_ms
                .observe(arrived_at.saturating_duration_since(previous));
        }
        self.previous = Some(arrived_at);
        if skipped {
            self.report.skipped_buffers += 1;
            return;
        }
        self.report.mapping_ms.observe(mapping);
        self.report.processing_ms.observe(processing);
        match age {
            Some(age) => self.report.frame_age_ms.observe(age),
            None => self.report.frame_age_unknown += 1,
        }
    }

    fn report(&self, now: Instant, rate: RateState, origin: Instant) -> CaptureReport {
        let duration_s = now.saturating_duration_since(self.started).as_secs_f64();
        CaptureReport {
            start_ms: self.started.saturating_duration_since(origin).as_secs_f64() * 1000.0,
            end_ms: now.saturating_duration_since(origin).as_secs_f64() * 1000.0,
            duration_s,
            unique_fps: if duration_s > 0.0 {
                self.report.unique_frames as f64 / duration_s
            } else {
                0.0
            },
            rate,
            low_windows: rate.low_windows.saturating_sub(self.initial_low_windows),
            bad_timing_windows: rate
                .timing
                .bad_windows
                .saturating_sub(self.initial_bad_timing_windows),
            ..self.report.clone()
        }
    }
}

pub struct CaptureMetrics {
    origin: Instant,
    size: Option<(u32, u32)>,
    samples: Vec<CaptureSample>,
    phases: Vec<PhaseInterval>,
    phase: CapturePhase,
    phase_started: Instant,
    total: Accumulator,
    scope: Option<Accumulator>,
    rate: RateMonitor,
    timing: TimingMonitor,
    timing_options: CaptureTimingOptions,
    scope_timing: Option<TimingMonitor>,
    log_started: Instant,
    logged_frames: u64,
    logged_unique_frames: u64,
    logged_skipped_buffers: u64,
}

impl CaptureMetrics {
    pub fn new(now: Instant, drop_pct: u8) -> Self {
        Self {
            origin: now,
            size: None,
            // Reserve once, before capture, to avoid relocating the trace in a
            // measured callback. Unused capacity does not contain frame data.
            samples: Vec::with_capacity(MAX_TIMELINE_SAMPLES),
            phases: Vec::new(),
            phase: CapturePhase::Setup,
            phase_started: now,
            total: Accumulator::new(now, 0, 0),
            scope: None,
            rate: RateMonitor::new(now, drop_pct),
            timing: TimingMonitor::new(now, CaptureTimingOptions::default()),
            timing_options: CaptureTimingOptions::default(),
            scope_timing: None,
            log_started: now,
            logged_frames: 0,
            logged_unique_frames: 0,
            logged_skipped_buffers: 0,
        }
    }

    pub fn reset_reference(&mut self, now: Instant, drop_pct: u8) {
        // Preserve the session clock and trace across startup/reference resets.
        self.total = Accumulator::new(now, 0, 0);
        self.scope = None;
        self.scope_timing = None;
        self.rate = RateMonitor::new(now, drop_pct);
        self.configure_timing(now, CaptureTimingOptions::default());
        self.log_started = now;
        self.logged_frames = 0;
        self.logged_unique_frames = 0;
        self.logged_skipped_buffers = 0;
    }

    pub fn configure_timing(&mut self, now: Instant, options: CaptureTimingOptions) {
        self.timing_options = options;
        self.timing = TimingMonitor::new(now, options);
    }

    /// Actual mapped frame dimensions; diagnostic metadata only.
    pub fn set_size(&mut self, width: u32, height: u32) {
        self.size = Some((width, height));
    }

    pub fn set_phase(&mut self, phase: CapturePhase, now: Instant) {
        if phase != self.phase {
            self.phases.push(PhaseInterval {
                phase: self.phase,
                start_ms: self
                    .phase_started
                    .saturating_duration_since(self.origin)
                    .as_secs_f64()
                    * 1000.0,
                end_ms: now.saturating_duration_since(self.origin).as_secs_f64() * 1000.0,
            });
            self.phase = phase;
            self.phase_started = now;
        }
    }

    /// Snapshot existing counters on the worker thread, including silent intervals.
    pub fn take_fps_log(&mut self, now: Instant) -> Option<FpsReport> {
        let elapsed = now.saturating_duration_since(self.log_started);
        if elapsed < FPS_LOG_INTERVAL {
            return None;
        }
        let duration_s = elapsed.as_secs_f64();
        let timing = self.poll(now).timing;
        let report = FpsReport {
            duration_s,
            received_fps: (self.total.report.frames - self.logged_frames) as f64 / duration_s,
            unique_fps: (self.total.report.unique_frames - self.logged_unique_frames) as f64
                / duration_s,
            skipped_buffers: self.total.report.skipped_buffers - self.logged_skipped_buffers,
            timing,
        };
        self.log_started = now;
        self.logged_frames = self.total.report.frames;
        self.logged_unique_frames = self.total.report.unique_frames;
        self.logged_skipped_buffers = self.total.report.skipped_buffers;
        Some(report)
    }

    pub fn observe(
        &mut self,
        arrived_at: Instant,
        unique: bool,
        mapping: Duration,
        processing: Duration,
        age: Option<Duration>,
    ) -> io::Result<()> {
        self.record(arrived_at, unique, mapping, processing, age, false)
    }

    pub fn skip_buffer(&mut self, arrived_at: Instant) -> io::Result<()> {
        self.record(
            arrived_at,
            false,
            Duration::ZERO,
            Duration::ZERO,
            None,
            true,
        )
    }

    fn record(
        &mut self,
        arrived_at: Instant,
        unique: bool,
        mapping: Duration,
        processing: Duration,
        age: Option<Duration>,
        skipped: bool,
    ) -> io::Result<()> {
        if arrived_at >= self.origin {
            if self.samples.len() >= MAX_TIMELINE_SAMPLES {
                return Err(io::Error::other(
                    "Capture timeline reached its 1,000,000-buffer limit; stopping with available data",
                ));
            }
            self.samples.push(CaptureSample {
                t_ms: arrived_at.duration_since(self.origin).as_secs_f64() * 1000.0,
                unique,
                mapping_ms: mapping.as_secs_f64() * 1000.0,
                processing_ms: processing.as_secs_f64() * 1000.0,
                skipped,
            });
        }
        // Discard in-flight callbacks that started before measurement reset.
        if arrived_at < self.total.started {
            return Ok(());
        }
        if unique {
            self.rate.frame(arrived_at);
        } else {
            self.rate.poll(arrived_at);
        }
        self.timing.observe(
            arrived_at,
            (!skipped).then_some(mapping),
            self.rate.state.reference_fps,
        );
        self.total
            .observe(arrived_at, mapping, processing, age, skipped);
        self.total.report.unique_frames += u64::from(unique);
        if let Some(scope) = &mut self.scope
            && arrived_at >= scope.started
        {
            if let Some(timing) = &mut self.scope_timing {
                timing.observe(
                    arrived_at,
                    (!skipped).then_some(mapping),
                    self.rate.state.reference_fps,
                );
            }
            scope.observe(arrived_at, mapping, processing, age, skipped);
            scope.report.unique_frames += u64::from(unique);
        }
        Ok(())
    }

    fn session_rate(&mut self, now: Instant) -> RateState {
        let mut state = self.rate.poll(now);
        state.timing = self.timing.poll(now, state.reference_fps);
        state.ready &= state.timing.ready;
        state
    }

    pub fn poll(&mut self, now: Instant) -> RateState {
        let mut state = self.session_rate(now);
        if let Some(timing) = &mut self.scope_timing {
            state.timing = timing.poll(now, state.reference_fps);
            // Local windows start empty. They must not fail warmup, inherit a
            // session window, or rehabilitate a chunk after a local violation.
            state.timing.ready = state.timing.bad_windows == 0;
            state.ready = self.rate.state.ready && state.timing.ready;
        }
        state
    }

    pub fn begin_scope(&mut self, now: Instant) {
        let state = self.session_rate(now);
        self.scope_timing = Some(TimingMonitor::new(now, self.timing_options));
        self.scope = Some(Accumulator::new(now, state.low_windows, 0));
        self.set_phase(CapturePhase::Chunk, now);
    }

    pub fn end_scope(&mut self, now: Instant) -> Option<CaptureReport> {
        let mut state = self.session_rate(now);
        if let Some(mut timing) = self.scope_timing.take() {
            state.timing = timing.finish_scope(now, state.reference_fps);
            state.ready = self.rate.state.ready && state.timing.ready;
        }
        self.scope.take().map(|scope| {
            self.set_phase(CapturePhase::Idle, now);
            let mut report = scope.report(now, state, self.origin);
            report.size = self.size;
            report
        })
    }

    pub fn report(&mut self, now: Instant) -> CaptureReport {
        let state = self.session_rate(now);
        let mut report = self.total.report(now, state, self.origin);
        report.size = self.size;
        let mut phases = self.phases.clone();
        phases.push(PhaseInterval {
            phase: self.phase,
            start_ms: self
                .phase_started
                .saturating_duration_since(self.origin)
                .as_secs_f64()
                * 1000.0,
            end_ms: report.end_ms,
        });
        report.timeline = Some(CaptureTimeline {
            duration_ms: report.end_ms,
            samples: self.samples.clone(),
            phases,
        });
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timing_windows_are_local_and_a_partial_tail_belongs_to_its_own_chunk() {
        let start = Instant::now();
        let mut metrics = CaptureMetrics::new(start, 30);
        let observe = |metrics: &mut CaptureMetrics, from, to, map_us| {
            for millis in (from..to).step_by(17) {
                metrics
                    .observe(
                        start + Duration::from_millis(millis),
                        true,
                        Duration::from_micros(map_us),
                        Duration::ZERO,
                        None,
                    )
                    .unwrap();
            }
        };
        observe(&mut metrics, 0, 10300, 100);
        metrics.begin_scope(start + Duration::from_millis(10300));
        observe(&mut metrics, 10300, 11800, 7800);
        let bad = metrics
            .end_scope(start + Duration::from_millis(11800))
            .unwrap();
        assert_eq!(bad.bad_timing_windows, 1); // Partial 1.5s window, before session closure.
        assert_eq!(bad.rate.timing.mapping_mean_ms, Some(7.8));
        metrics.begin_scope(start + Duration::from_millis(11800));
        observe(&mut metrics, 11800, 13800, 100);
        let next = metrics
            .end_scope(start + Duration::from_millis(13800))
            .unwrap();
        assert_eq!(next.bad_timing_windows, 0);
        assert_eq!(next.rate.timing.mapping_mean_ms, Some(0.1));
        assert!(
            metrics
                .report(start + Duration::from_millis(13800))
                .bad_timing_windows
                > 0
        );
    }

    #[test]
    fn timing_failure_remains_recorded_in_a_chunk_even_after_recovery() {
        let start = Instant::now();
        let mut metrics = CaptureMetrics::new(start, 30);
        let observe = |metrics: &mut CaptureMetrics, millis, map_us| {
            metrics
                .observe(
                    start + Duration::from_millis(millis),
                    true,
                    Duration::from_micros(map_us),
                    Duration::ZERO,
                    None,
                )
                .unwrap();
        };
        for millis in (0..10000).step_by(17) {
            observe(&mut metrics, millis, 100);
        }
        assert!(metrics.poll(start + Duration::from_secs(10)).ready);
        metrics.begin_scope(start + Duration::from_secs(10));
        for millis in (10000..12000).step_by(17) {
            observe(&mut metrics, millis, 7800);
        }
        assert!(!metrics.poll(start + Duration::from_secs(12)).ready);
        for millis in (12000..16000).step_by(17) {
            observe(&mut metrics, millis, 100);
        }
        let report = metrics.end_scope(start + Duration::from_secs(16)).unwrap();
        assert!(report.rate.ready);
        assert_eq!(report.low_windows, 0);
        assert_eq!(report.bad_timing_windows, 1);
    }

    #[test]
    fn skipped_buffers_are_logged_without_pixel_timings_or_rate_readiness() {
        let start = Instant::now();
        let mut metrics = CaptureMetrics::new(start, 30);
        metrics.begin_scope(start);
        for second in 1..=6 {
            metrics
                .skip_buffer(start + Duration::from_secs(second))
                .unwrap();
        }
        assert!(!metrics.poll(start + Duration::from_secs(6)).ready);
        assert!(metrics.rate.state.reference_fps.is_none());
        metrics
            .observe(
                start + Duration::from_millis(6500),
                true,
                Duration::from_millis(2),
                Duration::from_millis(1),
                None,
            )
            .unwrap();
        let now = start + Duration::from_secs(7);
        let scope = metrics.end_scope(now).unwrap();
        assert_eq!(
            (scope.frames, scope.skipped_buffers, scope.unique_frames),
            (7, 6, 1)
        );
        assert_eq!(scope.mapping_ms.count, 1);
        assert_eq!(scope.mapping_ms.mean_ms, 2.0);
        assert_eq!(scope.processing_ms.count, 1);
        assert_eq!(scope.frame_age_unknown, 1);
        let fps = metrics.take_fps_log(now).unwrap();
        assert_eq!(fps.skipped_buffers, 6);
        assert_eq!(fps.received_fps, 1.0);
        let samples = metrics.report(now).timeline.unwrap().samples;
        assert_eq!(samples.iter().filter(|sample| sample.skipped).count(), 6);
        assert!(!samples[6].skipped);
        // Logging deltas and measurement resets must not replay skipped counts.
        assert_eq!(
            metrics
                .take_fps_log(now + FPS_LOG_INTERVAL)
                .unwrap()
                .skipped_buffers,
            0
        );
        metrics.reset_reference(now, 30);
        assert_eq!(
            metrics
                .take_fps_log(now + FPS_LOG_INTERVAL)
                .unwrap()
                .skipped_buffers,
            0
        );
    }

    #[test]
    fn timeline_preserves_setup_across_resets_and_aligns_scopes_and_phases() {
        let start = Instant::now();
        let mut metrics = CaptureMetrics::new(start, 30);
        assert_eq!(metrics.report(start).size, None);
        metrics.set_size(3840, 2160);
        metrics
            .observe(
                start + Duration::from_millis(500),
                false,
                Duration::ZERO,
                Duration::ZERO,
                None,
            )
            .unwrap();
        let reset = start + Duration::from_secs(2);
        metrics.reset_reference(reset, 30);
        metrics.set_phase(CapturePhase::RateWait, reset);
        metrics.begin_scope(start + Duration::from_secs(3));
        metrics
            .observe(
                start + Duration::from_millis(3200),
                true,
                Duration::from_millis(1),
                Duration::from_millis(2),
                None,
            )
            .unwrap();
        let scope = metrics.end_scope(start + Duration::from_secs(4)).unwrap();
        assert_eq!((scope.start_ms, scope.end_ms), (3000.0, 4000.0));
        assert!(scope.timeline.is_none());
        assert_eq!(scope.size, Some((3840, 2160)));
        metrics.set_size(352, 192);
        metrics
            .observe(
                start + Duration::from_millis(4500),
                false,
                Duration::ZERO,
                Duration::ZERO,
                None,
            )
            .unwrap();
        let report = metrics.report(start + Duration::from_secs(5));
        assert_eq!(report.frames, 2);
        assert_eq!(report.start_ms, 2000.0);
        assert_eq!(report.size, Some((352, 192)));
        assert_eq!(scope.size, Some((3840, 2160)));
        let timeline = report.timeline.unwrap();
        assert_eq!(timeline.duration_ms, 5000.0);
        assert_eq!(
            timeline.samples.iter().map(|s| s.t_ms).collect::<Vec<_>>(),
            vec![500.0, 3200.0, 4500.0]
        );
        assert_eq!(timeline.samples[1].mapping_ms, 1.0);
        assert_eq!(timeline.samples[1].processing_ms, 2.0);
        assert_eq!(
            timeline
                .phases
                .iter()
                .map(|p| (p.phase, p.start_ms, p.end_ms))
                .collect::<Vec<_>>(),
            vec![
                (CapturePhase::Setup, 0.0, 2000.0),
                (CapturePhase::RateWait, 2000.0, 3000.0),
                (CapturePhase::Chunk, 3000.0, 4000.0),
                (CapturePhase::Idle, 4000.0, 5000.0),
            ]
        );
    }

    #[test]
    fn timeline_limit_fails_collection_without_discarding_saved_history() {
        let start = Instant::now();
        let mut metrics = CaptureMetrics::new(start, 30);
        metrics.samples = vec![
            CaptureSample {
                t_ms: 0.0,
                unique: false,
                mapping_ms: 0.0,
                processing_ms: 0.0,
                skipped: false,
            };
            MAX_TIMELINE_SAMPLES
        ];
        assert!(
            metrics
                .observe(start, true, Duration::ZERO, Duration::ZERO, None)
                .is_err()
        );
        assert_eq!(metrics.samples.len(), MAX_TIMELINE_SAMPLES);
        assert_eq!(metrics.total.report.frames, 0);
    }

    fn window(monitor: &mut RateMonitor, start: Instant, index: u64, fps: u64) -> RateState {
        for frame in 0..fps * 2 {
            monitor.frame(
                start
                    + Duration::from_secs(index * 2)
                    + Duration::from_secs_f64((frame as f64 + 0.5) / fps as f64),
            );
        }
        monitor.poll(start + Duration::from_secs((index + 1) * 2))
    }

    #[test]
    fn fps_logs_use_interval_counts_and_report_silence_without_changing_totals() {
        let start = Instant::now();
        let mut metrics = CaptureMetrics::new(start, 30);
        for index in 0..10 {
            metrics
                .observe(
                    start + Duration::from_millis(index * 100),
                    index < 4,
                    Duration::ZERO,
                    Duration::ZERO,
                    None,
                )
                .unwrap();
        }
        assert!(
            metrics
                .take_fps_log(start + Duration::from_secs(4))
                .is_none()
        );
        let first = metrics
            .take_fps_log(start + Duration::from_secs(5))
            .unwrap();
        assert_eq!(first.received_fps, 2.0);
        assert_eq!(first.unique_fps, 0.8);
        assert!(
            metrics
                .take_fps_log(start + Duration::from_secs(5))
                .is_none()
        );
        let silent = metrics
            .take_fps_log(start + Duration::from_secs(11))
            .unwrap();
        assert_eq!(silent.duration_s, 6.0);
        assert_eq!(silent.received_fps, 0.0);
        assert_eq!(silent.unique_fps, 0.0);
        let total = metrics.report(start + Duration::from_secs(11));
        assert_eq!(total.frames, 10);
        assert_eq!(total.unique_frames, 4);
    }

    #[test]
    fn resetting_measurement_starts_a_fresh_fps_logging_interval() {
        let start = Instant::now();
        let mut metrics = CaptureMetrics::new(start, 30);
        metrics
            .observe(start, true, Duration::ZERO, Duration::ZERO, None)
            .unwrap();
        metrics.take_fps_log(start + Duration::from_secs(5));
        let reset = start + Duration::from_secs(6);
        metrics.reset_reference(reset, 30);
        metrics
            .observe(reset, true, Duration::ZERO, Duration::ZERO, None)
            .unwrap();
        assert!(
            metrics
                .take_fps_log(reset + Duration::from_secs(4))
                .is_none()
        );
        let report = metrics
            .take_fps_log(reset + Duration::from_secs(5))
            .unwrap();
        assert_eq!(report.duration_s, 5.0);
        assert_eq!(report.received_fps, 0.2);
        assert_eq!(report.unique_fps, 0.2);
    }

    #[test]
    fn duplicate_frames_do_not_establish_a_healthy_rate_and_scopes_ignore_inflight_frames() {
        let start = Instant::now();
        let mut metrics = CaptureMetrics::new(start, 30);
        for index in 0..70 {
            metrics
                .observe(
                    start + Duration::from_millis(index * 100),
                    false,
                    Duration::ZERO,
                    Duration::ZERO,
                    Some(Duration::from_millis(5)),
                )
                .unwrap();
        }
        assert!(!metrics.poll(start + Duration::from_secs(7)).ready);
        assert_eq!(
            metrics.report(start + Duration::from_secs(7)).unique_frames,
            0
        );
        metrics.begin_scope(start + Duration::from_secs(7));
        metrics
            .observe(
                start + Duration::from_millis(6999),
                true,
                Duration::ZERO,
                Duration::ZERO,
                None,
            )
            .unwrap();
        let report = metrics.end_scope(start + Duration::from_secs(8)).unwrap();
        assert_eq!(report.frames, 0);
        assert_eq!(report.unique_frames, 0);
    }

    #[test]
    fn a_drop_remains_recorded_after_recovery_and_reference_never_rebases_downward() {
        let start = Instant::now();
        let mut monitor = RateMonitor::new(start, 30);
        for index in 0..3 {
            window(&mut monitor, start, index, 30);
        }
        for index in 3..8 {
            window(&mut monitor, start, index, 10);
        }
        assert_eq!(monitor.state.reference_fps, Some(30.0));
        assert!(!monitor.state.ready);
        assert!(!window(&mut monitor, start, 8, 30).ready);
        let state = window(&mut monitor, start, 9, 30);
        assert!(state.ready);
        assert_eq!(state.low_windows, 5);
    }

    #[test]
    fn exact_drop_threshold_is_allowed_and_sustained_faster_capture_raises_reference() {
        let start = Instant::now();
        let mut monitor = RateMonitor::new(start, 30);
        for index in 0..3 {
            window(&mut monitor, start, index, 30);
        }
        assert!(window(&mut monitor, start, 3, 21).ready);
        assert_eq!(monitor.state.low_windows, 0);
        for index in 4..7 {
            window(&mut monitor, start, index, 40);
        }
        assert_eq!(monitor.state.reference_fps, Some(40.0));
        assert!(!window(&mut monitor, start, 7, 20).ready);
    }

    #[test]
    fn drop_requires_recovery_and_does_not_lower_reference() {
        let start = Instant::now();
        let mut monitor = RateMonitor::new(start, 30);
        for index in 0..3 {
            window(&mut monitor, start, index, 30);
        }
        assert!(monitor.state.ready);
        assert_eq!(monitor.state.reference_fps, Some(30.0));
        let state = window(&mut monitor, start, 3, 15);
        assert!(!state.ready);
        assert_eq!(state.low_windows, 1);
        assert!(!window(&mut monitor, start, 4, 30).ready);
        assert!(window(&mut monitor, start, 5, 30).ready);
        assert_eq!(monitor.state.reference_fps, Some(30.0));
    }

    #[test]
    fn silent_or_variable_startup_is_not_a_reference_and_large_gaps_are_bounded() {
        let start = Instant::now();
        let mut monitor = RateMonitor::new(start, 30);
        for (index, fps) in [30, 10, 30].into_iter().enumerate() {
            window(&mut monitor, start, index as u64, fps);
        }
        assert!(!monitor.state.ready);
        assert!(!monitor.poll(start + Duration::from_secs(86_400)).ready);
        assert!(monitor.recent.len() <= 3);
    }

    #[test]
    fn scopes_preserve_unknown_age_and_full_run_statistics() {
        let start = Instant::now();
        let mut metrics = CaptureMetrics::new(start, 30);
        metrics.begin_scope(start);
        metrics
            .observe(
                start,
                true,
                Duration::from_millis(2),
                Duration::from_millis(3),
                None,
            )
            .unwrap();
        let end = start + Duration::from_secs(1);
        let scope = metrics.end_scope(end).unwrap();
        assert_eq!(scope.frames, 1);
        assert_eq!(scope.unique_fps, 1.0);
        assert_eq!(scope.mapping_ms.mean_ms, 2.0);
        assert_eq!(scope.processing_ms.max_ms, 3.0);
        assert_eq!(scope.frame_age_unknown, 1);
        assert_eq!(scope.frame_age_ms.count, 0);
        assert_eq!(metrics.report(end).frames, 1);
    }
}
