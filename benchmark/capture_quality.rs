//! Bounded capture-work and arrival-pacing budgets, independent of target IDs.

use crate::timing::TimingStats;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureTimingOptions {
    pub mapping_ms: u64,
    pub gap_pct: u8,
}

impl Default for CaptureTimingOptions {
    fn default() -> Self {
        Self {
            mapping_ms: 4,
            gap_pct: 5,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct TimingState {
    pub mapping_mean_ms: Option<f64>,
    pub long_gap_pct: Option<f64>,
    pub bad_windows: u64,
    pub ready: bool,
}

pub struct TimingMonitor {
    started: Instant,
    previous: Option<Instant>,
    mapping: TimingStats,
    intervals: u64,
    long_gaps: u64,
    good_windows: u8,
    options: CaptureTimingOptions,
    state: TimingState,
}

impl TimingMonitor {
    pub fn new(now: Instant, options: CaptureTimingOptions) -> Self {
        Self {
            started: now,
            previous: None,
            mapping: TimingStats::default(),
            intervals: 0,
            long_gaps: 0,
            good_windows: 0,
            options,
            state: TimingState::default(),
        }
    }

    pub fn observe(&mut self, now: Instant, mapping: Option<Duration>, reference_fps: Option<f64>) {
        self.poll(now, reference_fps);
        if let Some(previous) = self.previous
            && let Some(fps) = reference_fps.filter(|fps| *fps > 0.0)
        {
            self.intervals += 1;
            // Allow one refresh plus scheduling jitter; count missing periods,
            // not duplicates or target frame-ID gaps. The budget is fractional.
            self.long_gaps +=
                u64::from(now.saturating_duration_since(previous).as_secs_f64() > 1.8 / fps);
        }
        self.previous = Some(now);
        if let Some(mapping) = mapping {
            self.mapping.observe(mapping);
        }
    }

    pub fn poll(&mut self, now: Instant, reference_fps: Option<f64>) -> TimingState {
        let windows = now.saturating_duration_since(self.started).as_secs() / WINDOW.as_secs();
        for _ in 0..windows.min(4) {
            self.finish_window(reference_fps);
            self.started += WINDOW;
        }
        if windows > 4 {
            self.started = now;
        }
        self.state
    }

    /// Inspect a useful partial tail without treating a lone late frame as a
    /// sustained failure. This monitor is then discarded with its chunk.
    pub fn finish_scope(&mut self, now: Instant, reference_fps: Option<f64>) -> TimingState {
        self.poll(now, reference_fps);
        if now.saturating_duration_since(self.started) >= Duration::from_millis(500) {
            self.finish_window(reference_fps);
            self.started = now;
        }
        self.state
    }

    fn finish_window(&mut self, reference_fps: Option<f64>) {
        self.state.mapping_mean_ms = (self.mapping.count > 0).then_some(self.mapping.mean_ms);
        self.state.long_gap_pct =
            (self.intervals > 0).then_some(100.0 * self.long_gaps as f64 / self.intervals as f64);
        let measured = reference_fps.is_some() && self.mapping.count > 0 && self.intervals > 0;
        let bad = self
            .state
            .mapping_mean_ms
            .is_some_and(|mean| mean > self.options.mapping_ms as f64)
            || self
                .state
                .long_gap_pct
                .is_some_and(|pct| pct > f64::from(self.options.gap_pct));
        if bad {
            self.state.bad_windows += 1;
        }
        self.good_windows = if measured && !bad {
            (self.good_windows + 1).min(2)
        } else {
            0
        };
        self.state.ready = self.good_windows >= 2;
        self.mapping = TimingStats::default();
        self.intervals = 0;
        self.long_gaps = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(
        monitor: &mut TimingMonitor,
        start: Instant,
        from: u64,
        to: u64,
        map_us: u64,
        step_ms: u64,
    ) {
        for millis in (from..to).step_by(step_ms as usize) {
            monitor.observe(
                start + Duration::from_millis(millis),
                Some(Duration::from_micros(map_us)),
                Some(60.0),
            );
        }
    }

    #[test]
    fn fast_capture_recovers_but_sustained_slow_mapping_is_never_accepted_as_normal() {
        let start = Instant::now();
        let mut monitor = TimingMonitor::new(start, CaptureTimingOptions::default());
        feed(&mut monitor, start, 0, 6000, 7800, 17);
        let bad = monitor.poll(start + Duration::from_secs(6), Some(60.0));
        assert!(!bad.ready);
        assert_eq!(bad.bad_windows, 3);
        feed(&mut monitor, start, 6000, 10000, 100, 17);
        let recovered = monitor.poll(start + Duration::from_secs(10), Some(60.0));
        assert!(recovered.ready);
        assert_eq!(recovered.bad_windows, 3);
    }

    #[test]
    fn average_fps_does_not_hide_long_gap_and_burst_pairs() {
        let start = Instant::now();
        let mut monitor = TimingMonitor::new(start, CaptureTimingOptions::default());
        for millis in (0..4000).step_by(34) {
            for offset in [0, 33] {
                if millis + offset >= 4000 {
                    continue;
                }
                monitor.observe(
                    start + Duration::from_millis(millis + offset),
                    Some(Duration::from_micros(100)),
                    Some(60.0),
                );
            }
        }
        let state = monitor.poll(start + Duration::from_secs(4), Some(60.0));
        assert!(!state.ready);
        assert!(state.long_gap_pct.unwrap() > 45.0);
        assert_eq!(state.bad_windows, 2);
    }

    #[test]
    fn a_single_mapping_spike_is_allowed_and_silence_is_not_ready() {
        let start = Instant::now();
        let mut monitor = TimingMonitor::new(start, CaptureTimingOptions::default());
        feed(&mut monitor, start, 0, 4000, 100, 17);
        monitor.observe(
            start + Duration::from_millis(3999),
            Some(Duration::from_millis(12)),
            Some(60.0),
        );
        assert!(
            monitor
                .poll(start + Duration::from_secs(4), Some(60.0))
                .ready
        );
        assert!(
            !monitor
                .poll(start + Duration::from_secs(100), Some(60.0))
                .ready
        );
    }
}
