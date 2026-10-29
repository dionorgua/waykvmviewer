//! Physical key bookkeeping on the application control thread.

use super::ui_status::KeyboardStatus;
use crate::{hid_input::ButtonState, hid_key::HidKey};
use std::collections::{BTreeMap, BTreeSet};

/// Unique for each keyboard capability lifetime, independent of native handles.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct KeyboardId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyboardEvent {
    Enter(KeyboardId),
    Leave(KeyboardId),
    Key {
        keyboard: KeyboardId,
        key: HidKey,
        state: ButtonState,
    },
    /// Transitions were lost. Require fresh focus before accepting more input.
    Overflow,
}

#[derive(Default)]
pub(super) struct Keyboard {
    focused: BTreeMap<KeyboardId, BTreeSet<HidKey>>,
}

impl Keyboard {
    pub(super) fn handle(&mut self, event: KeyboardEvent) {
        log::debug!("Keyboard: {event:?}");
        match event {
            KeyboardEvent::Enter(keyboard) => {
                // Enter is a fresh session, never a replay of compositor-held keys.
                self.focused.insert(keyboard, BTreeSet::new());
            }
            KeyboardEvent::Leave(keyboard) => {
                self.focused.remove(&keyboard);
            }
            KeyboardEvent::Key {
                keyboard,
                key,
                state,
            } => {
                if let Some(held) = self.focused.get_mut(&keyboard) {
                    match state {
                        ButtonState::Pressed => {
                            held.insert(key);
                        }
                        ButtonState::Released => {
                            held.remove(&key);
                        }
                    }
                }
            }
            KeyboardEvent::Overflow => {
                log::warn!("Keyboard event queue overflow; input cleared until focus returns");
                self.focused.clear();
            }
        }
    }

    pub(super) fn status(&self) -> KeyboardStatus {
        if self.focused.is_empty() {
            return KeyboardStatus::Unfocused;
        }
        // Multiple seats may hold the same key; releasing one must not clear
        // the other. Only presentation combines the sets.
        let held: BTreeSet<_> = self
            .focused
            .values()
            .flat_map(|held| held.iter().copied())
            .collect();
        let mut keys: Vec<_> = held.into_iter().collect();
        keys.sort_by_key(|key| ((*key as u8) < 0xe0, *key));
        KeyboardStatus::Focused(keys)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(keyboard: u64, key: HidKey, state: ButtonState) -> KeyboardEvent {
        KeyboardEvent::Key {
            keyboard: KeyboardId(keyboard),
            key,
            state,
        }
    }

    #[test]
    fn presses_releases_and_focus_are_owned_by_control() {
        let mut keyboard = Keyboard::default();
        assert_eq!(keyboard.status(), KeyboardStatus::Unfocused);
        keyboard.handle(key(1, HidKey::A, ButtonState::Pressed));
        assert_eq!(keyboard.status(), KeyboardStatus::Unfocused);
        keyboard.handle(KeyboardEvent::Enter(KeyboardId(1)));
        for event in [
            key(1, HidKey::A, ButtonState::Pressed),
            key(1, HidKey::LeftCtrl, ButtonState::Pressed),
            key(1, HidKey::A, ButtonState::Pressed),
            key(1, HidKey::B, ButtonState::Released),
        ] {
            keyboard.handle(event);
        }
        assert_eq!(
            keyboard.status(),
            KeyboardStatus::Focused(vec![HidKey::LeftCtrl, HidKey::A])
        );
        keyboard.handle(key(1, HidKey::A, ButtonState::Released));
        assert_eq!(
            keyboard.status(),
            KeyboardStatus::Focused(vec![HidKey::LeftCtrl])
        );
        keyboard.handle(KeyboardEvent::Leave(KeyboardId(1)));
        assert_eq!(keyboard.status(), KeyboardStatus::Unfocused);
        keyboard.handle(KeyboardEvent::Enter(KeyboardId(1)));
        assert_eq!(keyboard.status(), KeyboardStatus::Focused(vec![]));
    }

    #[test]
    fn keyboards_have_independent_lifetimes_and_holds() {
        let mut keyboard = Keyboard::default();
        for id in [1, 2] {
            keyboard.handle(KeyboardEvent::Enter(KeyboardId(id)));
            keyboard.handle(key(id, HidKey::A, ButtonState::Pressed));
        }
        keyboard.handle(KeyboardEvent::Leave(KeyboardId(1)));
        keyboard.handle(key(1, HidKey::B, ButtonState::Pressed));
        assert_eq!(keyboard.status(), KeyboardStatus::Focused(vec![HidKey::A]));
        keyboard.handle(key(2, HidKey::A, ButtonState::Released));
        assert_eq!(keyboard.status(), KeyboardStatus::Focused(vec![]));
    }

    #[test]
    fn overflow_requires_fresh_focus_without_replaying_old_holds() {
        let mut keyboard = Keyboard::default();
        keyboard.handle(KeyboardEvent::Enter(KeyboardId(1)));
        keyboard.handle(key(1, HidKey::LeftCtrl, ButtonState::Pressed));
        keyboard.handle(KeyboardEvent::Overflow);
        keyboard.handle(key(1, HidKey::A, ButtonState::Pressed));
        assert_eq!(keyboard.status(), KeyboardStatus::Unfocused);
        keyboard.handle(KeyboardEvent::Enter(KeyboardId(1)));
        assert_eq!(keyboard.status(), KeyboardStatus::Focused(vec![]));
    }
}
