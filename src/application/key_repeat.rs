//! Shared local keyboard autorepeat timing and state.

use std::time::{Duration, Instant};

pub(super) const KEY_REPEAT_DELAY: Duration = Duration::from_millis(350);
pub(super) const KEY_REPEAT_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Debug)]
pub(super) struct KeyRepeat<K> {
    key: Option<K>,
    deadline: Option<Instant>,
}

impl<K> Default for KeyRepeat<K> {
    fn default() -> Self {
        Self {
            key: None,
            deadline: None,
        }
    }
}

impl<K> KeyRepeat<K> {
    pub(super) fn start(&mut self, key: K, now: Instant) {
        self.key = Some(key);
        self.deadline = Some(now + KEY_REPEAT_DELAY);
    }

    pub(super) fn stop(&mut self) {
        self.key = None;
        self.deadline = None;
    }

    pub(super) fn key(&self) -> Option<&K> {
        self.key.as_ref()
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.deadline
    }

    pub(super) fn stop_if_key(&mut self, key: &K)
    where
        K: PartialEq,
    {
        if self.key.as_ref() == Some(key) {
            self.stop();
        }
    }
}

impl<K: Clone> KeyRepeat<K> {
    pub(super) fn take_due(&mut self, now: Instant) -> Option<K> {
        let key = self.key.as_ref()?;
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            let key = key.clone();
            self.deadline = Some(now + KEY_REPEAT_INTERVAL);
            Some(key)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_waits_for_delay_then_repeats_until_stopped() {
        let now = Instant::now();
        let mut repeat = KeyRepeat::default();
        repeat.start(1_u8, now);
        assert_eq!(repeat.key(), Some(&1));
        assert_eq!(repeat.deadline(), Some(now + KEY_REPEAT_DELAY));
        assert_eq!(
            repeat.take_due(now + KEY_REPEAT_DELAY - Duration::from_nanos(1)),
            None
        );
        assert_eq!(repeat.take_due(now + KEY_REPEAT_DELAY), Some(1));
        assert_eq!(
            repeat.deadline(),
            Some(now + KEY_REPEAT_DELAY + KEY_REPEAT_INTERVAL)
        );
        assert_eq!(
            repeat.take_due(now + KEY_REPEAT_DELAY + KEY_REPEAT_INTERVAL),
            Some(1)
        );
        repeat.stop_if_key(&2);
        assert!(repeat.key().is_some());
        repeat.stop_if_key(&1);
        assert_eq!(repeat.deadline(), None);
        assert_eq!(repeat.take_due(now + KEY_REPEAT_DELAY * 2), None);
    }
}
