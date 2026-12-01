//! Polling deadlines, independent of hardware, threads, and the wall clock.

use std::time::{Duration, Instant};

pub(super) const SLOW_INTERVAL: Duration = Duration::from_secs(1);
pub(super) const BURST_INTERVAL: Duration = Duration::from_millis(150);
/// Maximum continuous fast-polling window from the start of a burst.
pub(super) const MAX_BURST_DURATION: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
pub(super) enum PollSchedule {
    #[default]
    Idle,
    Slow {
        next: Instant,
    },
    Burst {
        next: Instant,
        started: Instant,
        until: Instant,
    },
}

impl PollSchedule {
    pub(super) fn opened(&mut self, now: Instant) {
        *self = Self::Slow { next: now };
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
            };
        }
    }

    /// Keep the longest requested deadline. Extending an active burst does not
    /// accumulate durations, and a later shorter request cannot shorten it.
    /// There is intentionally no cooldown: callers supply bounded deadlines and
    /// a continuous burst is capped, so a new target-down edge may start at once.
    pub(super) fn request_burst_until(&mut self, deadline: Instant, now: Instant) {
        debug_assert!(
            deadline <= now + MAX_BURST_DURATION,
            "Metadata burst request exceeds the maximum continuous duration"
        );
        self.expire_burst(now);
        match *self {
            Self::Idle => {}
            Self::Slow { .. } if deadline > now => {
                *self = Self::Burst {
                    next: now,
                    started: now,
                    until: deadline.min(now + MAX_BURST_DURATION),
                };
            }
            Self::Slow { .. } => {}
            Self::Burst {
                next,
                started,
                until,
            } => {
                let extended = deadline.min(started + MAX_BURST_DURATION);
                if extended > until {
                    *self = Self::Burst {
                        next,
                        started,
                        until: extended,
                    };
                }
            }
        }
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        match *self {
            Self::Idle => None,
            Self::Slow { next } => Some(next),
            Self::Burst { next, until, .. } => Some(next.min(until)),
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
            Self::Slow { next } => *next = completed_at + SLOW_INTERVAL,
            Self::Burst { next, .. } => *next = completed_at + BURST_INTERVAL,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BURST_INTERVAL, MAX_BURST_DURATION, PollSchedule, SLOW_INTERVAL};
    use std::time::{Duration, Instant};

    fn burst_until(schedule: &PollSchedule) -> Instant {
        match *schedule {
            PollSchedule::Burst { until, .. } => until,
            _ => panic!("Expected an active burst"),
        }
    }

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
    fn requests_keep_the_longest_deadline_without_accumulating() {
        let start = Instant::now();
        let mut schedule = PollSchedule::default();
        schedule.opened(start);

        schedule.request_burst_until(start + Duration::from_secs(5), start);
        assert_eq!(burst_until(&schedule), start + Duration::from_secs(5));
        assert_eq!(schedule.next_deadline(), Some(start));

        schedule.request_burst_until(start + Duration::from_secs(2), start + SLOW_INTERVAL);
        assert_eq!(burst_until(&schedule), start + Duration::from_secs(5));

        schedule.request_burst_until(start + Duration::from_secs(6), start + SLOW_INTERVAL);
        assert_eq!(burst_until(&schedule), start + Duration::from_secs(6));
    }

    #[test]
    fn repeated_extensions_are_capped_from_the_burst_start() {
        let start = Instant::now();
        let mut schedule = PollSchedule::default();
        schedule.opened(start);
        schedule.request_burst_until(start + Duration::from_secs(25), start);
        let late = start + Duration::from_secs(20);
        schedule.request_burst_until(late + MAX_BURST_DURATION, late);
        assert_eq!(burst_until(&schedule), start + MAX_BURST_DURATION);
    }

    #[test]
    fn a_new_burst_starts_immediately_after_the_previous_one_ends() {
        let start = Instant::now();
        let mut schedule = PollSchedule::default();
        schedule.opened(start);
        schedule.request_burst_until(start + Duration::from_secs(5), start);
        let ended = start + Duration::from_secs(5);
        assert!(!schedule.query_due(ended));
        assert_eq!(schedule.next_deadline(), Some(ended + SLOW_INTERVAL));

        let requested = ended + Duration::from_millis(1);
        schedule.request_burst_until(requested + Duration::from_secs(3), requested);
        assert_eq!(burst_until(&schedule), requested + Duration::from_secs(3));
        assert_eq!(schedule.next_deadline(), Some(requested));
    }

    #[test]
    fn burst_returns_to_slow_polling_after_its_deadline() {
        let start = Instant::now();
        let mut schedule = PollSchedule::default();
        schedule.opened(start);
        schedule.request_burst_until(start + Duration::from_secs(5), start);
        schedule.queried(start);
        assert_eq!(schedule.next_deadline(), Some(start + BURST_INTERVAL));

        let until = start + Duration::from_secs(5);
        assert!(!schedule.query_due(until));
        assert_eq!(schedule.next_deadline(), Some(until + SLOW_INTERVAL));
    }

    #[test]
    fn slow_query_does_not_create_catchup_work_or_extend_burst() {
        let start = Instant::now();
        let mut schedule = PollSchedule::default();
        schedule.opened(start);
        schedule.request_burst_until(start + Duration::from_secs(5), start);
        let completed = start + Duration::from_secs(7);
        schedule.queried(completed);
        assert!(matches!(schedule, PollSchedule::Slow { .. }));
        assert_eq!(schedule.next_deadline(), Some(completed + SLOW_INTERVAL));
        assert!(!schedule.query_due(completed));
    }

    #[test]
    fn past_hints_are_ignored() {
        let start = Instant::now();
        let mut schedule = PollSchedule::default();
        schedule.opened(start);
        schedule.request_burst_until(
            start + Duration::from_secs(1),
            start + Duration::from_secs(2),
        );
        assert!(matches!(schedule, PollSchedule::Slow { .. }));
    }

    #[test]
    fn closed_hints_are_ignored_and_reopen_starts_fresh() {
        let now = Instant::now();
        let mut schedule = PollSchedule::default();
        schedule.request_burst_until(now + Duration::from_secs(5), now);
        assert!(matches!(schedule, PollSchedule::Idle));
        schedule.opened(now);
        schedule.request_burst_until(now + Duration::from_secs(5), now);
        assert!(matches!(schedule, PollSchedule::Burst { .. }));
        schedule.stop();
        schedule.opened(now);
        assert!(matches!(schedule, PollSchedule::Slow { .. }));
        assert!(schedule.query_due(now));
    }
}
