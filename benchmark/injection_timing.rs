//! Clock-controlled checks of the input stimulus, independent of target delivery.

use crate::timing::TimingStats;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default)]
pub struct InjectionReport {
    pub deadline_lateness_ms: TimingStats,
    pub interval_ms: TimingStats,
    pub send_ms: TimingStats,
    pub missed_deadlines: u64,
    pub short_intervals: u64,
    pub slow_sends: u64,
}

impl InjectionReport {
    pub fn failed(self) -> bool {
        self.missed_deadlines + self.short_intervals + self.slow_sends > 0
    }
}

pub struct InjectionTiming {
    period: Duration,
    previous: Option<Instant>,
    pub report: InjectionReport,
}

impl InjectionTiming {
    pub fn new(period: Duration) -> Self {
        Self {
            period,
            previous: None,
            report: InjectionReport::default(),
        }
    }

    /// Abort before sending if a tick was missed or this would be a catch-up
    /// burst. Never replay a missed tick. Ordinary sub-period wake jitter passes.
    pub fn before_send(&mut self, deadline: Instant, now: Instant) -> bool {
        let lateness = now.saturating_duration_since(deadline);
        self.report.deadline_lateness_ms.observe(lateness);
        self.report.missed_deadlines += u64::from(lateness >= self.period);
        if let Some(previous) = self.previous {
            let interval = now.saturating_duration_since(previous);
            self.report.short_intervals += u64::from(interval < self.period / 2);
        }
        if self.report.failed() {
            return false;
        }
        if let Some(previous) = self.previous {
            self.report
                .interval_ms
                .observe(now.saturating_duration_since(previous));
        }
        self.previous = Some(now);
        true
    }

    pub fn after_send(&mut self, started: Instant, finished: Instant) {
        let duration = finished.saturating_duration_since(started);
        self.report.send_ms.observe(duration);
        self.report.slow_sends += u64::from(duration >= self.period);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn on_time_and_small_wake_jitter_pass_without_ignoring_send_cost() {
        let start = Instant::now();
        let mut timing = InjectionTiming::new(Duration::from_millis(2));
        for tick in 1..=10 {
            let deadline = start + Duration::from_millis(tick * 2);
            let now = deadline + Duration::from_micros(100);
            assert!(timing.before_send(deadline, now));
            timing.after_send(now, now + Duration::from_micros(200));
        }
        assert!(!timing.report.failed());
        assert_eq!(timing.report.interval_ms.count, 9);
        assert!((timing.report.send_ms.mean_ms - 0.2).abs() < 1e-9);
    }

    #[test]
    fn missed_tick_burst_and_slow_send_are_separate_failures() {
        let start = Instant::now();
        let period = Duration::from_millis(2);
        let mut late = InjectionTiming::new(period);
        assert!(!late.before_send(start, start + period));
        assert_eq!(late.report.missed_deadlines, 1);
        let mut burst = InjectionTiming::new(period);
        assert!(burst.before_send(start, start + Duration::from_micros(1500)));
        assert!(!burst.before_send(start + period, start + period));
        assert_eq!(burst.report.short_intervals, 1);
        let mut slow = InjectionTiming::new(period);
        assert!(slow.before_send(start, start));
        slow.after_send(start, start + period);
        assert_eq!(slow.report.slow_sends, 1);
        assert!(slow.report.failed());
    }
}
