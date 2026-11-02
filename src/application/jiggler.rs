//! Idle movement policy; application control supplies activity, readiness, and time.

use crate::hid_input::{InputEvent, RelativeMotion};
use std::time::{Duration, Instant};

pub(super) const IDLE_INTERVAL: Duration = Duration::from_secs(30);
const MOVEMENT_UNITS: f64 = 1.0;

#[derive(Default)]
pub(super) struct Jiggler {
    enabled: bool,
    deadline: Option<Instant>,
    move_left: bool,
}

impl Jiggler {
    pub(super) fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub(super) fn toggle(&mut self) {
        self.enabled = !self.enabled;
        self.deadline = None;
    }

    pub(super) fn activity(&mut self, now: Instant) {
        if self.deadline.is_some() {
            self.deadline = Some(now + IDLE_INTERVAL);
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub(super) fn pause(&mut self) {
        self.deadline = None;
    }

    /// Unavailability or held input disarms the timer. Resuming starts a full
    /// interval; a late wake produces only one movement, never a catch-up burst.
    pub(super) fn update(&mut self, now: Instant, can_run: bool) -> Option<InputEvent> {
        if !self.enabled || !can_run {
            self.pause();
            return None;
        }
        let deadline = self.deadline.get_or_insert(now + IDLE_INTERVAL);
        if now < *deadline {
            return None;
        }
        *deadline = now + IDLE_INTERVAL;
        let dx = if self.move_left {
            -MOVEMENT_UNITS
        } else {
            MOVEMENT_UNITS
        };
        self.move_left = !self.move_left;
        Some(InputEvent::RelativeMotion(RelativeMotion { dx, dy: 0.0 }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movement(dx: f64) -> Option<InputEvent> {
        Some(InputEvent::RelativeMotion(RelativeMotion { dx, dy: 0.0 }))
    }

    #[test]
    fn disabled_has_no_timer_and_enabled_waits_then_alternates() {
        let now = Instant::now();
        let mut jiggler = Jiggler::default();
        assert!(!jiggler.is_enabled());
        assert_eq!(jiggler.update(now, true), None);
        assert_eq!(jiggler.deadline(), None);
        jiggler.toggle();
        assert!(jiggler.is_enabled());
        assert_eq!(jiggler.update(now, true), None);
        assert_eq!(jiggler.deadline(), Some(now + IDLE_INTERVAL));
        assert_eq!(
            jiggler.update(now + IDLE_INTERVAL - Duration::from_nanos(1), true),
            None
        );
        assert_eq!(
            jiggler.update(now + IDLE_INTERVAL, true),
            movement(MOVEMENT_UNITS)
        );
        assert_eq!(
            jiggler.update(now + IDLE_INTERVAL * 2, true),
            movement(-MOVEMENT_UNITS)
        );
    }

    #[test]
    fn activity_at_the_deadline_postpones_movement() {
        let now = Instant::now();
        let mut jiggler = Jiggler::default();
        jiggler.toggle();
        jiggler.update(now, true);
        let active = now + IDLE_INTERVAL;
        jiggler.activity(active);
        assert_eq!(jiggler.update(active, true), None);
        assert_eq!(jiggler.deadline(), Some(active + IDLE_INTERVAL));
        assert_eq!(
            jiggler.update(active + IDLE_INTERVAL, true),
            movement(MOVEMENT_UNITS)
        );
    }

    #[test]
    fn unavailable_or_held_input_disarms_timer_and_resume_waits_full_interval() {
        let now = Instant::now();
        let mut jiggler = Jiggler::default();
        jiggler.toggle();
        jiggler.update(now, true);
        assert_eq!(jiggler.update(now + IDLE_INTERVAL, false), None);
        assert!(jiggler.is_enabled());
        assert_eq!(jiggler.deadline(), None);
        let resumed = now + IDLE_INTERVAL * 10;
        assert_eq!(jiggler.update(resumed, true), None);
        assert_eq!(jiggler.deadline(), Some(resumed + IDLE_INTERVAL));
        assert_eq!(
            jiggler.update(resumed + IDLE_INTERVAL, true),
            movement(MOVEMENT_UNITS)
        );
    }

    #[test]
    fn late_wakes_never_replay_missed_ticks_and_disabling_cancels_timer() {
        let now = Instant::now();
        let mut jiggler = Jiggler::default();
        jiggler.toggle();
        jiggler.update(now, true);
        let late = now + IDLE_INTERVAL * 100;
        assert_eq!(jiggler.update(late, true), movement(MOVEMENT_UNITS));
        assert_eq!(jiggler.update(late, true), None);
        assert_eq!(jiggler.deadline(), Some(late + IDLE_INTERVAL));
        jiggler.toggle();
        assert!(!jiggler.is_enabled());
        assert_eq!(jiggler.deadline(), None);
        jiggler.activity(late);
        assert_eq!(jiggler.update(late + IDLE_INTERVAL, true), None);
        assert_eq!(jiggler.deadline(), None);
        jiggler.toggle();
        assert_eq!(jiggler.update(late + IDLE_INTERVAL, true), None);
        assert_eq!(jiggler.deadline(), Some(late + IDLE_INTERVAL * 2));
    }
}
