//! Arrival bookkeeping and deadlines; no GStreamer, device, or UI operations.

use std::time::{Duration, Instant};

/// Fast gap threshold, in expected capture-frame intervals.
pub(crate) const FRAME_GAP_INTERVALS: u32 = 5;
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum consecutive corrupted frames, expressed in expected capture time.
const CORRUPTED_FRAME_WINDOW: Duration = Duration::from_secs(3);

/// Capture availability and integrity, independent of HDMI signal or presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameState {
    /// No frame yet; allow three seconds after requesting playback.
    Awaiting,
    /// Buffers are arriving within the capture-rate gap threshold.
    Recent,
    /// No first frame within the grace period, or a detected frame gap.
    Stalled,
    /// Consecutive corrupted buffers exceeded the FPS-based allowance. Playback
    /// continues; application control decides whether recovery is appropriate.
    Corrupted,
}

pub(crate) struct Arrivals {
    pub(crate) last: Option<Instant>,
    pub(crate) count: u64,
    pub(crate) consecutive_corrupted: u64,
    wake_on_next: bool,
    wake_on_corruption: bool,
}

impl Default for Arrivals {
    fn default() -> Self {
        Self {
            last: None,
            count: 0,
            consecutive_corrupted: 0,
            wake_on_next: true,
            wake_on_corruption: true,
        }
    }
}

impl Arrivals {
    /// Wake when corruption monitoring is idle, so the worker can arm a check.
    /// Subsequent corrupted frames only increment the counter.
    pub(crate) fn record_corruption(&mut self, corrupted: bool) -> bool {
        if corrupted {
            self.consecutive_corrupted = self.consecutive_corrupted.saturating_add(1);
            std::mem::take(&mut self.wake_on_corruption)
        } else {
            self.consecutive_corrupted = 0;
            self.wake_on_corruption = true;
            false
        }
    }

    /// Called under the arrival lock. Only first/resumed frames wake the worker.
    pub(crate) fn record(&mut self, now: Instant, count: u64) -> bool {
        if count == 0 {
            return false;
        }
        self.last = Some(now);
        self.count = self.count.wrapping_add(count);
        std::mem::take(&mut self.wake_on_next)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FrameEvent {
    Started,
    Gap,
    Stalled,
    Resumed,
}

pub(crate) struct FrameCheck {
    pub(crate) state: FrameState,
    pub(crate) events: Vec<FrameEvent>,
    pub(crate) deadline: Option<Instant>,
    /// Consecutive corrupted count and its allowed maximum.
    pub(crate) corruption: Option<(u64, u64)>,
    pub(crate) corrupted_increase: Option<(u64, u64)>,
}

pub(crate) struct FrameMonitor {
    started: Instant,
    gap_timeout: Duration,
    max_corrupted: u64,
    seen_corrupted: u64,
    seen: u64,
    gap: bool,
    state: FrameState,
}

impl FrameMonitor {
    pub(crate) fn new(started: Instant, frame_interval: Duration) -> Self {
        Self {
            started,
            gap_timeout: frame_interval * FRAME_GAP_INTERVALS,
            max_corrupted: CORRUPTED_FRAME_WINDOW
                .as_nanos()
                .div_ceil(frame_interval.as_nanos()) as u64,
            seen_corrupted: 0,
            seen: 0,
            gap: false,
            state: FrameState::Awaiting,
        }
    }

    /// Check and arm the next-arrival wakeup under the same lock as record(),
    /// so a frame cannot slip between detecting a gap and going to sleep.
    pub(crate) fn check(&mut self, arrivals: &mut Arrivals, now: Instant) -> FrameCheck {
        let mut events = Vec::new();
        if arrivals.count != self.seen {
            if self.seen == 0 {
                events.push(FrameEvent::Started);
            } else if self.gap {
                events.push(FrameEvent::Resumed);
            }
            self.seen = arrivals.count;
            self.gap = false;
        }
        let anchor = arrivals.last.unwrap_or(self.started);
        let age = now.saturating_duration_since(anchor);
        if age >= self.gap_timeout && !self.gap {
            self.gap = true;
            events.push(FrameEvent::Gap);
        }
        let corruption = (arrivals.consecutive_corrupted > self.max_corrupted)
            .then_some((arrivals.consecutive_corrupted, self.max_corrupted));
        let state = if corruption.is_some() {
            FrameState::Corrupted
        } else if arrivals.last.is_some() && self.gap
            || arrivals.last.is_none() && age >= FIRST_FRAME_TIMEOUT
        {
            FrameState::Stalled
        } else if arrivals.last.is_some() {
            FrameState::Recent
        } else {
            FrameState::Awaiting
        };
        if state == FrameState::Stalled && state != self.state {
            events.push(FrameEvent::Stalled);
        }
        self.state = state;
        arrivals.wake_on_next = arrivals.last.is_none()
            || self.gap
            || matches!(state, FrameState::Stalled | FrameState::Corrupted);
        let fast = (!self.gap).then(|| anchor + self.gap_timeout);
        let startup = (arrivals.last.is_none() && age < FIRST_FRAME_TIMEOUT)
            .then(|| self.started + FIRST_FRAME_TIMEOUT);
        // Continue checks while the counter advances. If bad buffers also stop,
        // wait indefinitely and let the next corrupted arrival wake the worker.
        let advancing = arrivals.consecutive_corrupted != 0
            && arrivals.consecutive_corrupted != self.seen_corrupted;
        let corrupted_increase = (arrivals.consecutive_corrupted > self.seen_corrupted)
            .then_some((self.seen_corrupted, arrivals.consecutive_corrupted));
        self.seen_corrupted = arrivals.consecutive_corrupted;
        arrivals.wake_on_corruption = !advancing;
        let corruption_deadline = advancing.then(|| now + self.gap_timeout);
        FrameCheck {
            state,
            events,
            deadline: fast
                .into_iter()
                .chain(startup)
                .chain(corruption_deadline)
                .min(),
            corruption,
            corrupted_increase,
        }
    }
}

/// Round upward to nanoseconds so fractional capture rates never shorten a period.
pub(crate) fn frame_interval(numerator: i32, denominator: i32) -> Option<Duration> {
    if numerator <= 0 || denominator <= 0 {
        return None;
    }
    Some(Duration::from_nanos(
        (1_000_000_000 * denominator as u64).div_ceil(numerator as u64),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupted_runs_count_consecutively_reset_on_good_frames_and_saturate() {
        let mut arrivals = Arrivals::default();
        assert!(arrivals.record_corruption(true));
        assert!(!arrivals.record_corruption(true));
        assert_eq!(arrivals.consecutive_corrupted, 2);
        assert_eq!(arrivals.count, 0);
        assert_eq!(arrivals.last, None);
        assert!(!arrivals.record_corruption(false));
        assert_eq!(arrivals.consecutive_corrupted, 0);
        assert!(arrivals.record_corruption(true));
        arrivals.consecutive_corrupted = u64::MAX;
        assert!(!arrivals.record_corruption(true));
        assert_eq!(arrivals.consecutive_corrupted, u64::MAX);
    }

    #[test]
    fn corrupted_frame_limit_scales_with_fps_and_requires_exceeding_the_maximum() {
        let start = Instant::now();
        for (numerator, denominator, maximum) in
            [(30, 1, 90), (60, 1, 180), (60000, 1001, 180), (120, 1, 360)]
        {
            let mut monitor =
                FrameMonitor::new(start, frame_interval(numerator, denominator).unwrap());
            let mut arrivals = Arrivals::default();
            for _ in 0..maximum {
                arrivals.record_corruption(true);
            }
            assert_eq!(monitor.check(&mut arrivals, start).corruption, None);
            arrivals.record_corruption(true);
            assert_eq!(
                monitor.check(&mut arrivals, start).corruption,
                Some((maximum + 1, maximum))
            );
            arrivals.record_corruption(false);
            assert_eq!(monitor.check(&mut arrivals, start).corruption, None);
        }
    }

    #[test]
    fn corruption_wakes_an_idle_monitor_and_keeps_checks_armed_without_good_frames() {
        let start = Instant::now();
        let interval = frame_interval(60, 1).unwrap();
        let mut monitor = FrameMonitor::new(start, interval);
        let mut arrivals = Arrivals::default();
        let idle_at = start + Duration::from_secs(20);
        assert_eq!(monitor.check(&mut arrivals, idle_at).deadline, None);
        assert!(arrivals.record_corruption(true));
        let check = monitor.check(&mut arrivals, idle_at);
        assert_eq!(check.state, FrameState::Stalled);
        assert_eq!(check.corruption, None);
        assert_eq!(
            check.deadline,
            Some(idle_at + interval * FRAME_GAP_INTERVALS)
        );
        assert!(!arrivals.record_corruption(true));
        let next = check.deadline.unwrap();
        assert_eq!(
            monitor.check(&mut arrivals, next).deadline,
            Some(next + interval * FRAME_GAP_INTERVALS)
        );
        let quiet = next + interval * FRAME_GAP_INTERVALS;
        assert_eq!(monitor.check(&mut arrivals, quiet).deadline, None);
        assert!(arrivals.record_corruption(true));
        assert!(monitor.check(&mut arrivals, quiet).deadline.is_some());
        arrivals.record_corruption(false);
        arrivals.record(quiet, 1);
        let resumed = monitor.check(&mut arrivals, quiet);
        assert_eq!(resumed.state, FrameState::Recent);
        assert_eq!(resumed.corruption, None);
    }

    #[test]
    fn excessive_corruption_remains_reported_without_an_expired_startup_deadline() {
        let start = Instant::now();
        let interval = frame_interval(60, 1).unwrap();
        let mut monitor = FrameMonitor::new(start, interval);
        let mut arrivals = Arrivals::default();
        for _ in 0..181 {
            arrivals.record_corruption(true);
        }
        assert_eq!(
            monitor.check(&mut arrivals, start).state,
            FrameState::Corrupted
        );
        let idle = monitor.check(&mut arrivals, start + Duration::from_secs(30));
        assert_eq!(idle.state, FrameState::Corrupted);
        assert_eq!(idle.deadline, None);
        assert_eq!(idle.corruption, Some((181, 180)));
        arrivals.record_corruption(false);
        assert!(arrivals.record(start + Duration::from_secs(31), 1));
        let restored = monitor.check(&mut arrivals, start + Duration::from_secs(31));
        assert_eq!(restored.state, FrameState::Recent);
        assert_eq!(restored.corruption, None);
    }

    #[test]
    fn periods_use_capture_rate_and_round_fractional_rates_up() {
        assert_eq!(
            frame_interval(60, 1),
            Some(Duration::from_nanos(16_666_667))
        );
        assert_eq!(
            frame_interval(30, 1),
            Some(Duration::from_nanos(33_333_334))
        );
        assert_eq!(
            frame_interval(60000, 1001),
            Some(Duration::from_nanos(16_683_334))
        );
        assert_eq!(frame_interval(i32::MAX, 1), Some(Duration::from_nanos(1)));
        for rate in [(0, 1), (-1, 1), (1, 0), (1, -1)] {
            assert_eq!(frame_interval(rate.0, rate.1), None);
        }
    }

    #[test]
    fn detected_gap_stalls_immediately_emits_once_and_waits_for_resume() {
        let start = Instant::now();
        let period = frame_interval(60, 1).unwrap();
        let fast = start + period * FRAME_GAP_INTERVALS;
        let mut arrivals = Arrivals::default();
        let mut monitor = FrameMonitor::new(start, period);
        assert!(arrivals.record(start, 1));
        let first = monitor.check(&mut arrivals, start);
        assert_eq!(first.events, [FrameEvent::Started]);
        assert_eq!(first.state, FrameState::Recent);
        assert_eq!(first.deadline, Some(fast));
        assert!(
            monitor
                .check(&mut arrivals, fast - Duration::from_nanos(1))
                .events
                .is_empty()
        );
        let gap = monitor.check(&mut arrivals, fast);
        assert_eq!(gap.events, [FrameEvent::Gap, FrameEvent::Stalled]);
        assert_eq!(gap.state, FrameState::Stalled);
        assert_eq!(gap.deadline, None);
        assert!(monitor.check(&mut arrivals, fast).events.is_empty());
        let idle = monitor.check(&mut arrivals, start + Duration::from_secs(20));
        assert!(idle.events.is_empty());
        assert_eq!(idle.deadline, None);
        let resumed = start + Duration::from_secs(21);
        assert!(arrivals.record(resumed, 1));
        assert!(!arrivals.record(resumed, 1));
        let restored = monitor.check(&mut arrivals, resumed);
        assert_eq!(restored.events, [FrameEvent::Resumed]);
        assert_eq!(restored.state, FrameState::Recent);
        assert_eq!(
            restored.deadline,
            Some(resumed + period * FRAME_GAP_INTERVALS)
        );
    }

    #[test]
    fn normal_frames_extend_the_deadline_without_waking_the_worker() {
        let start = Instant::now();
        let period = frame_interval(60, 1).unwrap();
        let mut arrivals = Arrivals::default();
        let mut monitor = FrameMonitor::new(start, period);
        arrivals.record(start, 1);
        let initial = monitor.check(&mut arrivals, start).deadline.unwrap();
        for n in 1..FRAME_GAP_INTERVALS {
            assert!(!arrivals.record(start + period * n, 1));
        }
        let fresh = monitor.check(&mut arrivals, initial);
        assert!(fresh.events.is_empty());
        assert_eq!(fresh.state, FrameState::Recent);
        assert_eq!(
            fresh.deadline,
            Some(start + period * (2 * FRAME_GAP_INTERVALS - 1))
        );
        assert_eq!(arrivals.count, u64::from(FRAME_GAP_INTERVALS));
    }

    #[test]
    fn startup_gap_and_first_frame_grace_have_separate_deadlines() {
        let start = Instant::now();
        let period = frame_interval(60, 1).unwrap();
        let mut arrivals = Arrivals::default();
        let mut monitor = FrameMonitor::new(start, period);
        assert!(monitor.check(&mut arrivals, start).events.is_empty());
        let gap = monitor.check(&mut arrivals, start + period * FRAME_GAP_INTERVALS);
        assert_eq!(gap.events, [FrameEvent::Gap]);
        assert_eq!(gap.state, FrameState::Awaiting);
        assert_eq!(gap.deadline, Some(start + FIRST_FRAME_TIMEOUT));
        let timeout = monitor.check(&mut arrivals, start + FIRST_FRAME_TIMEOUT);
        assert_eq!(timeout.state, FrameState::Stalled);
        assert_eq!(timeout.events, [FrameEvent::Stalled]);
        assert_eq!(timeout.deadline, None);
        let first = start + Duration::from_secs(4);
        assert!(arrivals.record(first, 1));
        let arrived = monitor.check(&mut arrivals, first);
        assert_eq!(arrived.state, FrameState::Recent);
        assert_eq!(arrived.events, [FrameEvent::Started]);
    }

    #[test]
    fn slow_capture_uses_the_same_gap_threshold_for_the_led_and_hint() {
        let start = Instant::now();
        let period = frame_interval(1, 1).unwrap();
        let mut arrivals = Arrivals::default();
        let mut monitor = FrameMonitor::new(start, period);
        arrivals.record(start, 1);
        assert_eq!(
            monitor.check(&mut arrivals, start).deadline,
            Some(start + period * FRAME_GAP_INTERVALS)
        );
        let before = monitor.check(
            &mut arrivals,
            start + period * FRAME_GAP_INTERVALS - Duration::from_nanos(1),
        );
        assert_eq!(before.state, FrameState::Recent);
        assert!(before.events.is_empty());
        let gap = monitor.check(&mut arrivals, before.deadline.unwrap());
        assert_eq!(gap.events, [FrameEvent::Gap, FrameEvent::Stalled]);
        assert_eq!(gap.state, FrameState::Stalled);
        assert_eq!(gap.deadline, None);
    }

    #[test]
    fn empty_lists_do_not_count_as_frames_or_consume_the_wakeup() {
        let start = Instant::now();
        let mut arrivals = Arrivals::default();
        assert!(!arrivals.record(start, 0));
        assert_eq!(arrivals.last, None);
        assert_eq!(arrivals.count, 0);
        assert!(arrivals.record(start, 3));
        assert!(!arrivals.record(start, 2));
        assert_eq!(arrivals.count, 5);
    }
}
