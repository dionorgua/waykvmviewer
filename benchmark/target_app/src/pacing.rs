//! Idle animation pacing; input submissions do not use this scheduler.

use std::time::{Duration, Instant};

const FRAME_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 60);

pub(crate) enum FramePacing {
    Compositor,
    Timer { next_frame: Instant },
}

impl FramePacing {
    pub(crate) fn timer(now: Instant) -> Self {
        Self::Timer {
            next_frame: now + FRAME_INTERVAL,
        }
    }

    pub(crate) fn request_due(&mut self, now: Instant) -> bool {
        let Self::Timer { next_frame } = self else {
            // Winit holds this request until the compositor's frame callback.
            return true;
        };
        if now < *next_frame {
            return false;
        }
        // Preserve the original phase despite late wakes or drawing work.
        // Skip missed deadlines in constant time, without catch-up renders.
        let remainder = now.duration_since(*next_frame).as_nanos() % FRAME_INTERVAL.as_nanos();
        // The remainder is smaller than the fixed 16.7 ms interval, so it fits u64.
        *next_frame = now + FRAME_INTERVAL - Duration::from_nanos(remainder as u64);
        true
    }

    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        match self {
            Self::Compositor => None,
            Self::Timer { next_frame } => Some(*next_frame),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_preserves_phase_through_late_wakes_and_input_events() {
        let start = Instant::now();
        let mut pacing = FramePacing::timer(start);
        let lateness = Duration::from_millis(2);
        for frame in 1..=600 {
            let due = start + FRAME_INTERVAL * frame;
            // Early input wakes must not postpone the scheduled frame.
            assert!(!pacing.request_due(due - Duration::from_millis(1)));
            assert_eq!(pacing.next_deadline(), Some(due));
            assert!(pacing.request_due(due + lateness));
            assert_eq!(pacing.next_deadline(), Some(due + FRAME_INTERVAL));
        }
    }

    #[test]
    fn timer_skips_long_pauses_without_a_burst_of_stale_frames() {
        let start = Instant::now();
        let mut pacing = FramePacing::timer(start);
        let resumed = start + FRAME_INTERVAL * 1_000_000 + Duration::from_millis(3);
        assert!(pacing.request_due(resumed));
        assert!(!pacing.request_due(resumed));
        assert_eq!(
            pacing.next_deadline(),
            Some(start + FRAME_INTERVAL * 1_000_001)
        );
    }

    #[test]
    fn compositor_pacing_leaves_the_animation_request_pending_without_a_timer() {
        let now = Instant::now();
        let mut pacing = FramePacing::Compositor;
        assert!(pacing.request_due(now));
        assert!(pacing.request_due(now + Duration::from_millis(1)));
        assert_eq!(pacing.next_deadline(), None);
    }
}
