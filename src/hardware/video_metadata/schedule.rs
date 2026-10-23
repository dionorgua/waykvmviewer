//! Polling deadlines, independent of hardware, threads, and the wall clock.

use std::time::{Duration, Instant};

pub(super) const SLOW_INTERVAL: Duration = Duration::from_secs(1);
pub(super) const BURST_INTERVAL: Duration = Duration::from_millis(150);
pub(super) const BURST_DURATION: Duration = Duration::from_secs(4);
pub(super) const BURST_COOLDOWN: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
pub(super) enum PollSchedule {
    #[default]
    Idle,
    Slow {
        next: Instant,
        burst_allowed: Instant,
    },
    Burst {
        next: Instant,
        until: Instant,
    },
}

impl PollSchedule {
    pub(super) fn opened(&mut self, now: Instant) {
        *self = Self::Slow {
            next: now,
            burst_allowed: now,
        };
    }

    pub(super) fn stop(&mut self) {
        *self = Self::Idle;
    }

    fn expire_burst(&mut self, now: Instant) {
        if let Self::Burst { until, .. } = *self
            && now >= until
        {
            *self = Self::Slow {
                next: until + SLOW_INTERVAL,
                burst_allowed: until + BURST_COOLDOWN,
            };
        }
    }

    pub(super) fn request_burst(&mut self, requested: Instant, now: Instant) {
        self.expire_burst(now);
        if let Self::Slow { burst_allowed, .. } = *self
            && requested >= burst_allowed
            && now < requested + BURST_DURATION
        {
            *self = Self::Burst {
                next: now,
                until: requested + BURST_DURATION,
            };
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        match *self {
            Self::Idle => None,
            Self::Slow { next, .. } => Some(next),
            Self::Burst { next, until } => Some(next.min(until)),
        }
    }

    pub(super) fn query_due(&mut self, now: Instant) -> bool {
        self.expire_burst(now);
        self.next_deadline().is_some_and(|deadline| now >= deadline)
    }

    pub(super) fn queried(&mut self, completed_at: Instant) {
        self.expire_burst(completed_at);
        match self {
            Self::Idle => {}
            Self::Slow { next, .. } => *next = completed_at + SLOW_INTERVAL,
            Self::Burst { next, .. } => *next = completed_at + BURST_INTERVAL,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BURST_COOLDOWN, BURST_DURATION, BURST_INTERVAL, PollSchedule, SLOW_INTERVAL};
    use std::time::{Duration, Instant};

    #[test]
    fn starts_idle_polls_immediately_after_open_and_waits_from_completion() {
        let now = Instant::now();
        let mut schedule = PollSchedule::default();
        assert_eq!(schedule.next_deadline(), None);
        assert!(!schedule.query_due(now));
        schedule.opened(now);
        assert!(schedule.query_due(now));
        let completed = now + Duration::from_millis(50);
        schedule.queried(completed);
        assert_eq!(schedule.next_deadline(), Some(completed + SLOW_INTERVAL));
        assert!(!schedule.query_due(completed));
        assert!(schedule.query_due(completed + SLOW_INTERVAL));
        schedule.stop();
        assert_eq!(schedule.next_deadline(), None);
    }

    #[test]
    fn repeated_hints_do_not_extend_burst_or_cooldown() {
        let start = Instant::now();
        let mut schedule = PollSchedule::default();
        schedule.opened(start);
        schedule.request_burst(start, start);
        schedule.queried(start);
        assert_eq!(schedule.next_deadline(), Some(start + BURST_INTERVAL));
        let until = start + BURST_DURATION;
        let near_end = until - Duration::from_millis(10);
        schedule.request_burst(near_end, near_end);
        schedule.queried(near_end);
        assert_eq!(schedule.next_deadline(), Some(until));
        assert!(!schedule.query_due(until));
        assert_eq!(schedule.next_deadline(), Some(until + SLOW_INTERVAL));
        schedule.request_burst(until, until);
        assert!(matches!(schedule, PollSchedule::Slow { .. }));
        let allowed = until + BURST_COOLDOWN;
        schedule.request_burst(allowed, allowed);
        assert!(
            matches!(schedule, PollSchedule::Burst { until, .. } if until == allowed + BURST_DURATION)
        );
    }

    #[test]
    fn slow_query_does_not_create_catchup_work_or_extend_burst() {
        let start = Instant::now();
        let mut schedule = PollSchedule::default();
        schedule.opened(start);
        schedule.request_burst(start, start);
        let completed = start + BURST_DURATION + Duration::from_secs(2);
        schedule.queried(completed);
        assert!(matches!(schedule, PollSchedule::Slow { .. }));
        assert_eq!(schedule.next_deadline(), Some(completed + SLOW_INTERVAL));
        assert!(!schedule.query_due(completed));
    }

    #[test]
    fn delayed_hints_expire_and_cooldown_uses_submission_time() {
        let start = Instant::now();
        let mut schedule = PollSchedule::default();
        schedule.opened(start);
        schedule.request_burst(start, start + BURST_DURATION);
        assert!(matches!(schedule, PollSchedule::Slow { .. }));
        schedule.request_burst(start, start);
        let allowed = start + BURST_DURATION + BURST_COOLDOWN;
        schedule.request_burst(allowed - Duration::from_millis(1), allowed);
        assert!(matches!(schedule, PollSchedule::Slow { .. }));
    }

    #[test]
    fn closed_hints_are_ignored_and_reopen_starts_fresh() {
        let now = Instant::now();
        let mut schedule = PollSchedule::default();
        schedule.request_burst(now, now);
        assert!(matches!(schedule, PollSchedule::Idle));
        schedule.opened(now);
        schedule.request_burst(now, now);
        schedule.stop();
        schedule.opened(now);
        assert!(matches!(schedule, PollSchedule::Slow { .. }));
        assert!(schedule.query_due(now));
    }
}
