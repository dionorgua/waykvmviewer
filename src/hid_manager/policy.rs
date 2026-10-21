//! Synchronous input policy. The manager thread supplies time and drives
//! expiry; this component only calls the output queue's nonblocking submissions.

use super::{DELAYED_KEY_PREFIXES, KEY_DELAY_TIMEOUT};
use crate::hid_input::{ButtonState, InputEvent, MouseButton};
use crate::hid_key::HidKey;
use crate::hid_output_queue::{HidOutputQueue, OutputUnavailable};
use std::collections::BTreeSet;
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum HeldInput {
    Key(HidKey),
    AbsoluteButton(MouseButton),
    RelativeButton(MouseButton),
}

/// Pure policy state, separate from the asynchronous application-facing handle.
///
/// The output worker decides readiness when executing queued input. The manager
/// calls connection_lost() at connection boundaries to discard delayed keys.
/// Any failed output submission also clears local state, so neither partially
/// committed prefixes nor old holds
/// are replayed later. Queue acceptance does not establish TARGET delivery.
///
/// Timestamps/deadlines are for the policy's thread driver and tests;
/// application callers use HidManager without timer hooks.
#[derive(Debug)]
pub struct InputPolicy {
    // Matching prefixes bound this vector to the longest configured sequence.
    delayed: Vec<HidKey>,
    deadline: Option<Instant>,
    committed: BTreeSet<HeldInput>,
    key_delay_enabled: bool,
}

impl Default for InputPolicy {
    fn default() -> Self {
        Self::new()
    }
}

impl InputPolicy {
    pub fn new() -> Self {
        Self {
            delayed: Vec::new(),
            deadline: None,
            committed: BTreeSet::new(),
            key_delay_enabled: true,
        }
    }

    pub fn next_deadline(&self) -> Option<Instant> {
        self.deadline
    }

    /// Process an already received input event; no hardware call or wait occurs.
    /// Due keys are committed before processing an event at/after their deadline.
    pub fn submit_input(
        &mut self,
        event: InputEvent,
        now: Instant,
        output: &mut impl HidOutputQueue,
    ) -> Result<(), OutputUnavailable> {
        self.flush_due(now, output)?;
        match event {
            InputEvent::Key {
                key,
                state: ButtonState::Pressed,
            } => {
                if self.key_delay_enabled
                    && (!self.delayed.is_empty() || self.committed.is_empty())
                    && DELAYED_KEY_PREFIXES.iter().any(|prefix| {
                        prefix.starts_with(&self.delayed)
                            && prefix.get(self.delayed.len()) == Some(&key)
                    })
                    && let Some(deadline) = now.checked_add(KEY_DELAY_TIMEOUT)
                {
                    self.delayed.push(key);
                    self.deadline = Some(deadline);
                    return Ok(());
                }
                // An unrepresentable deadline also falls back to immediate
                // submission rather than leaving delayed keys without a timer.
                self.flush_delayed(output)?;
                self.send_to_output(event, output)
            }
            InputEvent::Key { .. }
            | InputEvent::AbsoluteButton { .. }
            | InputEvent::RelativeButton { .. }
            | InputEvent::AbsoluteWheel { .. }
            | InputEvent::RelativeWheel { .. } => {
                self.flush_delayed(output)?;
                self.send_to_output(event, output)
            }
            InputEvent::AbsoluteMotion(_) | InputEvent::RelativeMotion(_) => {
                self.send_to_output(event, output)
            }
        }
    }

    /// Commit every delayed press independently when its one-shot timer expires.
    pub fn flush_due(
        &mut self,
        now: Instant,
        output: &mut impl HidOutputQueue,
    ) -> Result<(), OutputUnavailable> {
        if self.deadline.is_some_and(|deadline| now >= deadline) {
            self.flush_delayed(output)?;
        }
        Ok(())
    }

    /// Discard uncommitted keys and append neutralization behind committed input.
    /// Fresh input needs no separate forwarding-enable operation afterward.
    pub fn release_all(
        &mut self,
        output: &mut impl HidOutputQueue,
    ) -> Result<(), OutputUnavailable> {
        self.connection_lost();
        output.release_all()
    }

    /// Discard old bookkeeping without sending or preserving reconnect backlog.
    /// The output worker owns unconditional neutral initialization on reconnect.
    pub fn connection_lost(&mut self) {
        self.delayed.clear();
        self.deadline = None;
        self.committed.clear();
    }

    /// Capture policy can disable delay without changing either mouse interface.
    /// Disabling first commits delayed keys; existing committed holds survive.
    pub fn set_key_delay_enabled(
        &mut self,
        enabled: bool,
        output: &mut impl HidOutputQueue,
    ) -> Result<(), OutputUnavailable> {
        if !enabled {
            self.flush_delayed(output)?;
        }
        self.key_delay_enabled = enabled;
        Ok(())
    }

    fn flush_delayed(&mut self, output: &mut impl HidOutputQueue) -> Result<(), OutputUnavailable> {
        self.deadline = None;
        for key in std::mem::take(&mut self.delayed) {
            self.send_to_output(
                InputEvent::Key {
                    key,
                    state: ButtonState::Pressed,
                },
                output,
            )?;
        }
        Ok(())
    }

    fn send_to_output(
        &mut self,
        event: InputEvent,
        output: &mut impl HidOutputQueue,
    ) -> Result<(), OutputUnavailable> {
        if let Err(error) = output.submit_output(event) {
            self.connection_lost();
            return Err(error);
        }
        let change = match event {
            InputEvent::Key { key, state } => Some((HeldInput::Key(key), state)),
            InputEvent::AbsoluteButton { button, state } => {
                Some((HeldInput::AbsoluteButton(button), state))
            }
            InputEvent::RelativeButton { button, state } => {
                Some((HeldInput::RelativeButton(button), state))
            }
            _ => None,
        };
        if let Some((held, state)) = change {
            match state {
                ButtonState::Pressed => {
                    self.committed.insert(held);
                }
                ButtonState::Released => {
                    self.committed.remove(&held);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid_input::{AbsolutePosition, RelativeMotion};
    use crate::hid_output_queue::{
        DeviceCommand, DeviceCommandId, DeviceCommandSubmitError, ManagerNotification,
    };
    use ButtonState::{Pressed, Released};
    use HidKey::*;
    use std::time::Duration;

    #[derive(Debug, PartialEq)]
    enum Action {
        Input(InputEvent),
        ReleaseAll,
    }

    #[derive(Default)]
    struct FakeOutput {
        actions: Vec<Action>,
        attempts: usize,
        fail_at: Option<usize>,
    }

    impl FakeOutput {
        fn accept(&mut self, action: Action) -> Result<(), OutputUnavailable> {
            self.attempts += 1;
            if self.fail_at == Some(self.attempts) {
                return Err(OutputUnavailable);
            }
            self.actions.push(action);
            Ok(())
        }
    }

    impl HidOutputQueue for FakeOutput {
        fn set_notification_wakeup(&mut self, _: crossbeam_channel::Sender<()>) {
            unreachable!("Input policy does not register notification wakeups")
        }
        fn submit_output(&mut self, event: InputEvent) -> Result<(), OutputUnavailable> {
            self.accept(Action::Input(event))
        }
        fn release_all(&mut self) -> Result<(), OutputUnavailable> {
            self.accept(Action::ReleaseAll)
        }
        fn submit_device_command(
            &mut self,
            _: DeviceCommand,
        ) -> Result<DeviceCommandId, DeviceCommandSubmitError> {
            unreachable!("Input policy does not issue device commands")
        }
        fn poll_notification(&mut self) -> Option<ManagerNotification> {
            unreachable!("The manager driver owns notification handling")
        }
        fn request_shutdown(&mut self) {
            unreachable!("The manager driver owns worker shutdown")
        }
    }

    fn key(key: HidKey, state: ButtonState) -> InputEvent {
        InputEvent::Key { key, state }
    }

    fn actions(events: &[InputEvent]) -> Vec<Action> {
        events.iter().copied().map(Action::Input).collect()
    }

    #[test]
    fn only_configured_ordered_left_prefixes_delay_and_mismatch_flushes_individually() {
        for (keys, should_delay) in [
            (&[LeftMeta][..], true),
            (&[LeftCtrl], true),
            (&[LeftCtrl, LeftShift], true),
            (&[LeftAlt], true),
            (&[LeftShift, LeftCtrl], false),
            (&[LeftCtrl, LeftAlt], false),
            (&[LeftMeta, LeftShift], false),
            (&[LeftAlt, A], false),
            (&[RightCtrl], false),
            (&[RightMeta], false),
        ] {
            let mut policy = InputPolicy::new();
            let mut output = FakeOutput::default();
            let now = Instant::now();
            for held_key in keys {
                policy
                    .submit_input(key(*held_key, Pressed), now, &mut output)
                    .unwrap();
            }
            if should_delay {
                assert!(output.actions.is_empty());
                assert_eq!(policy.next_deadline(), Some(now + KEY_DELAY_TIMEOUT));
                policy
                    .flush_due(now + KEY_DELAY_TIMEOUT, &mut output)
                    .unwrap();
            }
            assert_eq!(
                output.actions,
                keys.iter()
                    .map(|held_key| Action::Input(key(*held_key, Pressed)))
                    .collect::<Vec<_>>()
            );
            assert_eq!(policy.next_deadline(), None);
        }
    }

    #[test]
    fn extending_prefix_restarts_timer_and_expiry_needs_no_input() {
        let mut policy = InputPolicy::new();
        let mut output = FakeOutput::default();
        let start = Instant::now();
        policy
            .submit_input(key(LeftCtrl, Pressed), start, &mut output)
            .unwrap();
        let extended = start + Duration::from_millis(400);
        policy
            .submit_input(key(LeftShift, Pressed), extended, &mut output)
            .unwrap();
        let deadline = extended + KEY_DELAY_TIMEOUT;
        assert_eq!(policy.next_deadline(), Some(deadline));
        policy
            .flush_due(deadline - Duration::from_nanos(1), &mut output)
            .unwrap();
        assert!(output.actions.is_empty());
        policy.flush_due(deadline, &mut output).unwrap();
        policy.flush_due(deadline, &mut output).unwrap();
        assert_eq!(
            output.actions,
            actions(&[key(LeftCtrl, Pressed), key(LeftShift, Pressed)])
        );
        // An existing committed hold prevents a fresh delayed prefix.
        policy
            .submit_input(key(LeftMeta, Pressed), deadline, &mut output)
            .unwrap();
        assert_eq!(
            output.actions.last(),
            Some(&Action::Input(key(LeftMeta, Pressed)))
        );
        assert_eq!(policy.next_deadline(), None);
    }

    #[test]
    fn repeated_delayed_press_flushes_prefix_then_forwards_repeat_without_restarting_timer() {
        let mut policy = InputPolicy::new();
        let mut output = FakeOutput::default();
        let now = Instant::now();
        policy
            .submit_input(key(LeftCtrl, Pressed), now, &mut output)
            .unwrap();
        policy
            .submit_input(key(LeftShift, Pressed), now, &mut output)
            .unwrap();
        policy
            .submit_input(
                key(LeftCtrl, Pressed),
                now + Duration::from_millis(400),
                &mut output,
            )
            .unwrap();
        assert_eq!(
            output.actions,
            actions(&[
                key(LeftCtrl, Pressed),
                key(LeftShift, Pressed),
                key(LeftCtrl, Pressed),
            ])
        );
        assert_eq!(policy.next_deadline(), None);
        policy
            .flush_due(now + KEY_DELAY_TIMEOUT, &mut output)
            .unwrap();
        assert_eq!(output.actions.len(), 3);
    }

    #[test]
    fn input_at_deadline_commits_expired_prefix_before_new_input() {
        let mut policy = InputPolicy::new();
        let mut output = FakeOutput::default();
        let start = Instant::now();
        policy
            .submit_input(key(LeftCtrl, Pressed), start, &mut output)
            .unwrap();
        policy
            .submit_input(
                key(LeftShift, Pressed),
                start + KEY_DELAY_TIMEOUT,
                &mut output,
            )
            .unwrap();
        assert_eq!(
            output.actions,
            actions(&[key(LeftCtrl, Pressed), key(LeftShift, Pressed)])
        );
        assert_eq!(policy.next_deadline(), None);
    }

    #[test]
    fn only_motion_bypasses_delay_and_all_clicks_and_wheel_events_flush_it() {
        for trigger in [
            InputEvent::AbsoluteButton {
                button: MouseButton::Left,
                state: Pressed,
            },
            InputEvent::RelativeButton {
                button: MouseButton::Right,
                state: Pressed,
            },
            InputEvent::AbsoluteWheel { delta: 0.5 },
            InputEvent::RelativeWheel { delta: -1.0 },
            InputEvent::AbsoluteWheel { delta: 0.0 },
            InputEvent::RelativeWheel { delta: -0.0 },
        ] {
            let mut policy = InputPolicy::new();
            let mut output = FakeOutput::default();
            let start = Instant::now();
            policy
                .submit_input(key(LeftMeta, Pressed), start, &mut output)
                .unwrap();
            let bypass = [
                InputEvent::AbsoluteMotion(AbsolutePosition { x: 0.5, y: 0.25 }),
                InputEvent::RelativeMotion(RelativeMotion { dx: 2.75, dy: -1.0 }),
            ];
            for event in bypass {
                policy.submit_input(event, start, &mut output).unwrap();
            }
            assert_eq!(output.actions, actions(&bypass));
            assert_eq!(policy.next_deadline(), Some(start + KEY_DELAY_TIMEOUT));
            policy.submit_input(trigger, start, &mut output).unwrap();
            let mut expected = actions(&bypass);
            expected.extend(actions(&[key(LeftMeta, Pressed), trigger]));
            assert_eq!(output.actions, expected);
            assert_eq!(policy.next_deadline(), None);
        }
    }

    #[test]
    fn releases_flush_delayed_keys_even_when_the_release_is_unmatched() {
        for release in [
            key(LeftMeta, Released),
            key(B, Released),
            InputEvent::AbsoluteButton {
                button: MouseButton::Left,
                state: Released,
            },
            InputEvent::RelativeButton {
                button: MouseButton::Middle,
                state: Released,
            },
        ] {
            let mut policy = InputPolicy::new();
            let mut output = FakeOutput::default();
            let now = Instant::now();
            policy
                .submit_input(key(LeftMeta, Pressed), now, &mut output)
                .unwrap();
            policy.submit_input(release, now, &mut output).unwrap();
            assert_eq!(output.actions, actions(&[key(LeftMeta, Pressed), release]));
            assert_eq!(policy.next_deadline(), None);
        }
    }

    #[test]
    fn duplicates_are_forwarded_and_mouse_interface_holds_remain_independent() {
        let mut policy = InputPolicy::new();
        let mut output = FakeOutput::default();
        let now = Instant::now();
        let absolute = InputEvent::AbsoluteButton {
            button: MouseButton::Left,
            state: Pressed,
        };
        let relative = InputEvent::RelativeButton {
            button: MouseButton::Left,
            state: Pressed,
        };
        let absolute_up = InputEvent::AbsoluteButton {
            button: MouseButton::Left,
            state: Released,
        };
        let relative_up = InputEvent::RelativeButton {
            button: MouseButton::Left,
            state: Released,
        };
        let events = [
            absolute,
            absolute,
            relative,
            relative,
            absolute_up,
            absolute_up,
            key(LeftMeta, Pressed),
            key(LeftMeta, Pressed),
            key(LeftMeta, Released),
            key(LeftMeta, Released),
            relative_up,
            relative_up,
        ];
        for event in events {
            policy.submit_input(event, now, &mut output).unwrap();
        }
        assert_eq!(output.actions, actions(&events));
        // All holds were released, so the next prefix can delay again.
        policy
            .submit_input(key(LeftMeta, Pressed), now, &mut output)
            .unwrap();
        assert_eq!(policy.next_deadline(), Some(now + KEY_DELAY_TIMEOUT));
    }

    #[test]
    fn focus_release_discards_delayed_keys_and_preserves_committed_fifo_input() {
        let mut policy = InputPolicy::new();
        let mut output = FakeOutput::default();
        let now = Instant::now();
        policy
            .submit_input(key(LeftMeta, Pressed), now, &mut output)
            .unwrap();
        policy.release_all(&mut output).unwrap();
        policy
            .flush_due(now + KEY_DELAY_TIMEOUT, &mut output)
            .unwrap();
        policy
            .submit_input(key(LeftMeta, Released), now, &mut output)
            .unwrap();
        assert_eq!(
            output.actions,
            [Action::ReleaseAll, Action::Input(key(LeftMeta, Released))]
        );
        for event in [key(A, Pressed), key(A, Released), key(B, Pressed)] {
            policy.submit_input(event, now, &mut output).unwrap();
        }
        policy.release_all(&mut output).unwrap();
        assert_eq!(
            output.actions,
            [
                Action::ReleaseAll,
                Action::Input(key(LeftMeta, Released)),
                Action::Input(key(A, Pressed)),
                Action::Input(key(A, Released)),
                Action::Input(key(B, Pressed)),
                Action::ReleaseAll
            ]
        );
        policy
            .submit_input(key(LeftCtrl, Pressed), now, &mut output)
            .unwrap();
        assert_eq!(policy.next_deadline(), Some(now + KEY_DELAY_TIMEOUT));
    }

    #[test]
    fn connection_loss_discards_delays_and_committed_holds_without_replay_or_io() {
        let mut policy = InputPolicy::new();
        let mut output = FakeOutput::default();
        let now = Instant::now();
        policy
            .submit_input(key(A, Pressed), now, &mut output)
            .unwrap();
        policy.connection_lost();
        policy
            .submit_input(key(LeftCtrl, Pressed), now, &mut output)
            .unwrap();
        policy.connection_lost();
        policy
            .flush_due(now + KEY_DELAY_TIMEOUT, &mut output)
            .unwrap();
        policy
            .submit_input(key(A, Released), now, &mut output)
            .unwrap();
        policy
            .submit_input(key(A, Pressed), now, &mut output)
            .unwrap();
        assert_eq!(
            output.actions,
            actions(&[key(A, Pressed), key(A, Released), key(A, Pressed)])
        );
        assert_eq!(policy.next_deadline(), None);
    }

    #[test]
    fn partial_prefix_flush_failure_discards_remaining_input_and_old_holds() {
        let mut policy = InputPolicy::new();
        let mut output = FakeOutput {
            fail_at: Some(2),
            ..FakeOutput::default()
        };
        let now = Instant::now();
        policy
            .submit_input(key(LeftCtrl, Pressed), now, &mut output)
            .unwrap();
        policy
            .submit_input(key(LeftShift, Pressed), now, &mut output)
            .unwrap();
        assert_eq!(
            policy.submit_input(key(A, Pressed), now, &mut output),
            Err(OutputUnavailable)
        );
        assert_eq!(output.actions, actions(&[key(LeftCtrl, Pressed)]));
        assert_eq!(policy.next_deadline(), None);
        policy
            .flush_due(now + KEY_DELAY_TIMEOUT, &mut output)
            .unwrap();
        policy
            .submit_input(key(LeftMeta, Pressed), now, &mut output)
            .unwrap();
        assert_eq!(policy.next_deadline(), Some(now + KEY_DELAY_TIMEOUT));
        policy
            .flush_due(now + KEY_DELAY_TIMEOUT, &mut output)
            .unwrap();
        assert_eq!(
            output.actions,
            actions(&[key(LeftCtrl, Pressed), key(LeftMeta, Pressed)])
        );
    }

    #[test]
    fn expiry_and_release_submission_failures_clear_local_state() {
        for expire in [true, false] {
            let mut policy = InputPolicy::new();
            let mut output = FakeOutput {
                fail_at: Some(1),
                ..FakeOutput::default()
            };
            let now = Instant::now();
            policy
                .submit_input(key(LeftAlt, Pressed), now, &mut output)
                .unwrap();
            let result = if expire {
                policy.flush_due(now + KEY_DELAY_TIMEOUT, &mut output)
            } else {
                policy.release_all(&mut output)
            };
            assert_eq!(result, Err(OutputUnavailable));
            assert!(output.actions.is_empty());
            assert_eq!(policy.next_deadline(), None);
            policy
                .submit_input(key(LeftAlt, Released), now, &mut output)
                .unwrap();
            assert_eq!(output.actions, actions(&[key(LeftAlt, Released)]));
            policy
                .submit_input(key(LeftAlt, Pressed), now, &mut output)
                .unwrap();
            assert_eq!(policy.next_deadline(), Some(now + KEY_DELAY_TIMEOUT));
        }
    }

    #[test]
    fn disabling_delay_commits_pending_prefix_and_survives_release_and_connection_loss() {
        let mut policy = InputPolicy::new();
        let mut output = FakeOutput::default();
        let now = Instant::now();
        policy
            .submit_input(key(LeftCtrl, Pressed), now, &mut output)
            .unwrap();
        policy
            .submit_input(key(LeftShift, Pressed), now, &mut output)
            .unwrap();
        policy.set_key_delay_enabled(false, &mut output).unwrap();
        assert_eq!(
            output.actions,
            actions(&[key(LeftCtrl, Pressed), key(LeftShift, Pressed)])
        );
        policy.release_all(&mut output).unwrap();
        policy.connection_lost();
        policy
            .submit_input(key(LeftAlt, Pressed), now, &mut output)
            .unwrap();
        assert_eq!(
            output.actions.last(),
            Some(&Action::Input(key(LeftAlt, Pressed)))
        );
        assert_eq!(policy.next_deadline(), None);
        policy.release_all(&mut output).unwrap();
        policy.set_key_delay_enabled(true, &mut output).unwrap();
        policy
            .submit_input(key(LeftAlt, Pressed), now, &mut output)
            .unwrap();
        assert_eq!(policy.next_deadline(), Some(now + KEY_DELAY_TIMEOUT));
    }
}
