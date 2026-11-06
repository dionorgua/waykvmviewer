//! Periodic submission diagnostics; no image data or per-frame output.

use crate::timing::TimingStats;
use std::time::{Duration, Instant};

const REPORT_INTERVAL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub(crate) enum DrawKind {
    Animation,
    Input,
}

#[derive(Default)]
pub(crate) struct TargetReport {
    pub duration_s: f64,
    pub animation_frames: u64,
    pub input_frames: u64,
    pub failures: u64,
    pub animation_gap: TimingStats,
    pub acquire: TimingStats,
    pub draw: TimingStats,
    pub submit: TimingStats,
}

pub(crate) struct TargetStats {
    started: Instant,
    last_animation: Option<Instant>,
    report: TargetReport,
}

impl TargetStats {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            started: now,
            last_animation: None,
            report: TargetReport::default(),
        }
    }

    pub(crate) fn animation_started(&mut self, now: Instant) {
        if let Some(previous) = self.last_animation {
            self.report
                .animation_gap
                .observe(now.duration_since(previous));
        }
        self.last_animation = Some(now);
    }

    pub(crate) fn acquired(&mut self, duration: Duration, succeeded: bool) {
        self.report.acquire.observe(duration);
        self.report.failures += u64::from(!succeeded);
    }

    pub(crate) fn submitted(
        &mut self,
        kind: DrawKind,
        drawing: Duration,
        submission: Duration,
        succeeded: bool,
    ) {
        self.report.draw.observe(drawing);
        self.report.submit.observe(submission);
        if succeeded {
            match kind {
                DrawKind::Animation => self.report.animation_frames += 1,
                DrawKind::Input => self.report.input_frames += 1,
            }
        } else {
            self.report.failures += 1;
        }
    }

    pub(crate) fn take_report(&mut self, now: Instant) -> Option<TargetReport> {
        let elapsed = now.duration_since(self.started);
        if elapsed < REPORT_INTERVAL {
            return None;
        }
        let mut report = std::mem::take(&mut self.report);
        report.duration_s = elapsed.as_secs_f64();
        self.started = now;
        Some(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_actual_submissions_failures_and_gaps_without_replaying_old_counts() {
        let start = Instant::now();
        let mut stats = TargetStats::new(start);
        let ms = Duration::from_millis;
        stats.animation_started(start);
        stats.acquired(ms(1), true);
        stats.submitted(DrawKind::Animation, ms(2), ms(3), true);
        stats.animation_started(start + ms(20));
        stats.acquired(ms(3), true);
        stats.submitted(DrawKind::Animation, ms(4), ms(5), false);
        stats.acquired(ms(5), true);
        stats.submitted(DrawKind::Input, ms(6), ms(7), true);
        stats.acquired(ms(7), false);
        assert!(stats.take_report(start + ms(4999)).is_none());
        let report = stats.take_report(start + ms(5000)).unwrap();
        assert_eq!(report.duration_s, 5.0);
        assert_eq!(
            (
                report.animation_frames,
                report.input_frames,
                report.failures
            ),
            (1, 1, 2)
        );
        assert_eq!(
            (
                report.acquire.count,
                report.acquire.mean_ms,
                report.acquire.max_ms
            ),
            (4, 4.0, 7.0)
        );
        assert_eq!((report.draw.count, report.draw.mean_ms), (3, 4.0));
        assert_eq!((report.submit.count, report.submit.mean_ms), (3, 5.0));
        assert_eq!(
            (report.animation_gap.count, report.animation_gap.mean_ms),
            (1, 20.0)
        );

        // Reporting preserves the prior animation timestamp, including a stall
        // across interval boundaries, but resets interval timings and counters.
        stats.animation_started(start + ms(5020));
        let report = stats.take_report(start + ms(12000)).unwrap();
        assert_eq!(report.duration_s, 7.0);
        assert_eq!(
            (
                report.animation_frames,
                report.input_frames,
                report.failures
            ),
            (0, 0, 0)
        );
        assert_eq!(report.acquire.count, 0);
        assert_eq!(report.animation_gap.mean_ms, 5000.0);
    }
}
