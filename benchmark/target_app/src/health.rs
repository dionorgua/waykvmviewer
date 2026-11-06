//! Application scheduling/submission health, independent of windowing and wall clocks.

use std::time::{Duration, Instant};

pub(crate) const DEFAULT_STALL_THRESHOLD: Duration = Duration::from_millis(60);

pub(crate) struct HealthMonitor {
    threshold: Duration,
    counter: u8,
    last_tick: Option<Instant>,
    last_submission: Option<Instant>,
    submission_overdue: bool,
    submission_unhealthy: bool,
    incident_active: bool,
}

impl HealthMonitor {
    pub(crate) fn new(threshold: Duration) -> Self {
        Self {
            threshold,
            counter: 0,
            last_tick: None,
            last_submission: None,
            submission_overdue: false,
            submission_unhealthy: false,
            incident_active: false,
        }
    }

    pub(crate) fn counter(&self) -> u8 {
        self.counter
    }

    pub(crate) fn update_gap(&self, now: Instant) -> Option<Duration> {
        self.last_tick.map(|last| now.duration_since(last))
    }

    pub(crate) fn submission_gap(&self, now: Instant) -> Option<Duration> {
        self.last_submission.map(|last| now.duration_since(last))
    }

    /// Called on scheduled updates, even when redraws aren't being dispatched.
    pub(crate) fn tick(&mut self, now: Instant) -> bool {
        // Input-triggered submissions can continue while scheduled updates are
        // delayed. Judge paint availability by successful submissions; retain
        // scheduled-update timing only as diagnostic context.
        self.submission_overdue = self
            .submission_gap(now)
            .is_some_and(|gap| gap > self.threshold);
        self.last_tick = Some(now);
        self.update_incident()
    }

    /// Includes buffer acquisition, drawing and submission, not physical presentation.
    pub(crate) fn submission(
        &mut self,
        started: Instant,
        finished: Instant,
        succeeded: bool,
    ) -> bool {
        self.submission_unhealthy = !succeeded
            || finished.duration_since(started) > self.threshold
            || self
                .submission_gap(finished)
                .is_some_and(|gap| gap > self.threshold);
        if succeeded {
            self.last_submission = Some(finished);
        }
        self.update_incident()
    }

    fn update_incident(&mut self) -> bool {
        let unhealthy = self.submission_overdue || self.submission_unhealthy;
        let report = unhealthy && !self.incident_active;
        if report {
            self.counter = self.counter.wrapping_add(1) & 0x3f;
        }
        self.incident_active = unhealthy;
        report
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diagnostic_gaps_distinguish_scheduler_delay_from_missing_submissions() {
        let start = Instant::now();
        let mut health = HealthMonitor::new(DEFAULT_STALL_THRESHOLD);
        assert_eq!(health.update_gap(start), None);
        assert_eq!(health.submission_gap(start), None);
        health.tick(start);
        health.submission(start, start, true);
        let now = start + Duration::from_millis(80);
        assert_eq!(health.update_gap(now), Some(Duration::from_millis(80)));
        assert_eq!(health.submission_gap(now), Some(Duration::from_millis(80)));
        health.tick(now);
        assert_eq!(health.update_gap(now), Some(Duration::ZERO));
        // A failed submission cannot reset the successful-submission timestamp.
        health.submission(now, now, false);
        assert_eq!(health.submission_gap(now), Some(Duration::from_millis(80)));
        health.submission(now, now, true);
        assert_eq!(health.submission_gap(now), Some(Duration::ZERO));
    }

    #[test]
    fn ordinary_refresh_waits_and_threshold_boundary_do_not_report() {
        for interval in [16, 20, 34, 60] {
            let mut health = HealthMonitor::new(DEFAULT_STALL_THRESHOLD);
            let start = Instant::now();
            assert!(!health.tick(start));
            assert!(!health.submission(start, start, true));
            for step in 1..5 {
                let now = start + Duration::from_millis(step * interval);
                assert!(!health.tick(now));
                assert!(!health.submission(now, now, true));
            }
            assert_eq!(health.counter(), 0);
        }
    }

    #[test]
    fn late_scheduled_updates_do_not_reject_continuing_input_triggered_submissions() {
        let start = Instant::now();
        let mut health = HealthMonitor::new(DEFAULT_STALL_THRESHOLD);
        health.tick(start);
        health.submission(start, start, true);
        // Reproduce the supplied log: update_gap_ms=61.6, submission_gap_ms=0.0.
        // Several successful draws occur before the next scheduled update.
        for micros in [20_000, 40_000, 61_600] {
            let finished = start + Duration::from_micros(micros);
            assert!(!health.submission(finished - Duration::from_millis(3), finished, true));
        }
        let now = start + Duration::from_micros(61_600);
        assert_eq!(health.update_gap(now), Some(Duration::from_micros(61_600)));
        assert_eq!(health.submission_gap(now), Some(Duration::ZERO));
        assert!(!health.tick(now));
        assert_eq!(health.counter(), 0);
    }

    #[test]
    fn resumed_fast_submission_still_reports_a_preceding_gap() {
        let start = Instant::now();
        let mut health = HealthMonitor::new(DEFAULT_STALL_THRESHOLD);
        health.tick(start);
        health.submission(start, start, true);
        let finished = start + Duration::from_millis(100);
        // The render call is fast, but there were no successful submissions for 100 ms.
        assert!(health.submission(finished - Duration::from_millis(3), finished, true));
        assert_eq!(health.counter(), 1);
        assert!(!health.tick(finished));
        assert_eq!(health.counter(), 1);
    }

    #[test]
    fn event_loop_and_submission_reports_of_one_stall_are_deduplicated() {
        let mut health = HealthMonitor::new(DEFAULT_STALL_THRESHOLD);
        let start = Instant::now();
        health.tick(start);
        health.submission(start, start, true);
        let stalled = start + Duration::from_millis(100);
        assert!(health.submission(start, stalled, true));
        assert!(!health.tick(stalled));
        assert_eq!(health.counter(), 1);
        let recovered = stalled + Duration::from_millis(20);
        assert!(!health.tick(recovered));
        assert!(!health.submission(recovered, recovered, true));
        assert!(health.tick(recovered + Duration::from_millis(100)));
        assert_eq!(health.counter(), 2);
    }

    #[test]
    fn missing_redraws_are_detected_even_when_scheduled_ticks_continue() {
        let mut health = HealthMonitor::new(DEFAULT_STALL_THRESHOLD);
        let start = Instant::now();
        health.submission(start, start, true);
        for step in 0..4 {
            assert!(!health.tick(start + Duration::from_millis(step * 20)));
        }
        assert!(health.tick(start + Duration::from_millis(80)));
        assert!(!health.tick(start + Duration::from_millis(100)));
        assert_eq!(health.counter(), 1);
    }

    #[test]
    fn failures_count_once_until_recovery_and_counter_wraps() {
        let mut health = HealthMonitor::new(DEFAULT_STALL_THRESHOLD);
        let start = Instant::now();
        for incident in 1..=65 {
            let now = start + Duration::from_millis(incident);
            assert!(health.submission(now, now, false));
            assert!(!health.submission(now, now, false));
            assert_eq!(health.counter(), (incident & 0x3f) as u8);
            assert!(!health.submission(now, now, true));
        }
    }
}
