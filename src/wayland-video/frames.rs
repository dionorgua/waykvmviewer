//! Arrival bookkeeping and deadlines; no GStreamer, device, or UI operations.

use std::time::{Duration, Instant};

/// Fast gap threshold, in expected capture-frame intervals.
pub(crate) const FRAME_GAP_INTERVALS: u32 = 5;
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);

/// Buffer arrival at the sink, independent of HDMI signal or presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameState {
    /// No frame yet; allow three seconds after requesting playback.
    Awaiting,
    /// Buffers are arriving within the capture-rate gap threshold.
    Recent,
    /// No first frame within the grace period, or a detected frame gap.
    Stalled,
}

pub(crate) struct Arrivals {
    pub(crate) last: Option<Instant>,
    pub(crate) count: u64,
    wake_on_next: bool,
}

impl Default for Arrivals {
    fn default() -> Self {
        Self {
            last: None,
            count: 0,
            wake_on_next: true,
        }
    }
}

impl Arrivals {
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
}

pub(crate) struct FrameMonitor {
    started: Instant,
    gap_timeout: Duration,
    seen: u64,
    gap: bool,
    state: FrameState,
}

impl FrameMonitor {
    pub(crate) fn new(started: Instant, frame_interval: Duration) -> Self {
        Self {
            started,
            gap_timeout: frame_interval * FRAME_GAP_INTERVALS,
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
        let state = if arrivals.last.is_some() && self.gap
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
        arrivals.wake_on_next = arrivals.last.is_none() || self.gap || state == FrameState::Stalled;
        let fast = (!self.gap).then(|| anchor + self.gap_timeout);
        let startup = (arrivals.last.is_none() && state != FrameState::Stalled)
            .then(|| self.started + FIRST_FRAME_TIMEOUT);
        FrameCheck {
            state,
            events,
            deadline: fast.into_iter().chain(startup).min(),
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
