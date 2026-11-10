//! Refresh and heartbeat deadlines independent of device I/O and clock reads.

use std::time::{Duration, Instant};

pub(super) const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
pub(super) const MIN_REFRESH_INTERVAL: Duration = Duration::from_millis(250);
pub(super) const IDLE_SLICE: Duration = Duration::from_millis(100);
const CHANGE_RETRY_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Refresh {
    Pending,
    Source,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Operation {
    Refresh(Refresh),
    CheckSignal,
}

#[derive(Debug, Default)]
pub(super) struct Schedule {
    heartbeat: Option<Instant>,
    refresh: Option<(Instant, Refresh)>,
    not_before: Option<Instant>,
}

impl Schedule {
    pub fn opened(&mut self, now: Instant) {
        *self = Self {
            heartbeat: Some(now + HEARTBEAT_INTERVAL),
            refresh: Some((now, Refresh::Source)),
            not_before: None,
        };
    }

    pub fn stop(&mut self) {
        *self = Self::default();
    }

    pub fn changed(&mut self, now: Instant) {
        self.request(now, Refresh::Pending);
    }

    pub fn request(&mut self, now: Instant, kind: Refresh) {
        if self.heartbeat.is_none() {
            return;
        }
        if let Some((_, pending)) = &mut self.refresh {
            *pending = (*pending).max(kind);
        } else {
            // Fixed coalescing window: more events never push this deadline back.
            let deadline = now + MIN_REFRESH_INTERVAL;
            self.refresh = Some((self.not_before.map_or(deadline, |t| t.max(deadline)), kind));
        }
    }

    pub fn deadline(&self) -> Option<Instant> {
        match (self.heartbeat, self.refresh) {
            (Some(heartbeat), Some((refresh, _))) => Some(heartbeat.min(refresh)),
            (heartbeat, _) => heartbeat,
        }
    }

    pub fn due(&self, now: Instant) -> Option<Operation> {
        if let Some((deadline, kind)) = self.refresh
            && now >= deadline
        {
            return Some(Operation::Refresh(kind));
        }
        self.heartbeat
            .filter(|deadline| now >= *deadline)
            .map(|_| Operation::CheckSignal)
    }

    pub fn responded(&mut self, now: Instant) {
        self.heartbeat = Some(now + HEARTBEAT_INTERVAL);
    }

    /// Interrupted refreshes retry after a settling interval. Valid rejections
    /// wait for another event or heartbeat; there is no periodic source poll.
    pub fn queried(&mut self, now: Instant, changed_during_query: bool, responded: bool) {
        if responded {
            self.responded(now);
        }
        self.not_before = Some(now + MIN_REFRESH_INTERVAL);
        self.refresh =
            changed_during_query.then_some((now + CHANGE_RETRY_INTERVAL, Refresh::Pending));
    }

    #[cfg(test)]
    pub fn refresh_pending(&self) -> bool {
        self.refresh.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_runs_only_one_signal_check_ten_seconds_after_a_response() {
        let now = Instant::now();
        let mut schedule = Schedule::default();
        assert_eq!(schedule.due(now), None);
        schedule.changed(now);
        assert_eq!(schedule.deadline(), None);
        schedule.opened(now);
        assert_eq!(schedule.due(now), Some(Operation::Refresh(Refresh::Source)));
        let completed = now + Duration::from_secs(2);
        schedule.queried(completed, false, true);
        assert!(!schedule.refresh_pending());
        assert_eq!(schedule.deadline(), Some(completed + HEARTBEAT_INTERVAL));
        assert_eq!(schedule.due(completed + Duration::from_secs(5)), None);
        let late = completed + Duration::from_secs(60);
        assert_eq!(schedule.due(late), Some(Operation::CheckSignal));
        schedule.responded(late);
        assert_eq!(schedule.due(late), None);
        assert_eq!(schedule.deadline(), Some(late + HEARTBEAT_INTERVAL));
    }

    #[test]
    fn event_bursts_coalesce_without_postponing_refresh_or_heartbeat() {
        let now = Instant::now();
        let mut schedule = Schedule::default();
        schedule.opened(now);
        schedule.queried(now, false, true);
        let event = now + Duration::from_secs(1);
        schedule.changed(event);
        let deadline = schedule.deadline();
        for millis in 1..250 {
            schedule.changed(event + Duration::from_millis(millis));
        }
        assert_eq!(schedule.deadline(), deadline);
        let refreshed = event + MIN_REFRESH_INTERVAL;
        assert_eq!(
            schedule.due(refreshed),
            Some(Operation::Refresh(Refresh::Pending))
        );
        // Inactive settings/output hotplug can produce a no-op refresh.
        schedule.queried(refreshed, false, false);
        assert_eq!(schedule.deadline(), Some(now + HEARTBEAT_INTERVAL));
        schedule.stop();
        assert_eq!(schedule.deadline(), None);
    }

    #[test]
    fn explicit_requests_upgrade_pending_work_and_interrupted_reads_retry_later() {
        let now = Instant::now();
        let mut schedule = Schedule::default();
        schedule.opened(now);
        schedule.queried(now, false, true);
        schedule.changed(now);
        schedule.request(now, Refresh::Source);
        assert_eq!(schedule.due(now), None);
        let next = now + MIN_REFRESH_INTERVAL;
        assert_eq!(
            schedule.due(next),
            Some(Operation::Refresh(Refresh::Source))
        );
        schedule.queried(next, true, true);
        assert_eq!(schedule.deadline(), Some(next + CHANGE_RETRY_INTERVAL));
        // More notifications cannot shorten the retry's settling interval.
        schedule.changed(next);
        assert_eq!(schedule.deadline(), Some(next + CHANGE_RETRY_INTERVAL));
    }
}
