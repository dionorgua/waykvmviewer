//! Application input controls alongside the shared TARGET submission path.

use super::jiggler::Jiggler;
use super::paste::{Outcome, Plan, Runner};
use crate::hid_input::InputEvent;
use crate::hid_manager::{HidManager, InputSubmitError};
use crate::hid_output_queue::{
    DeviceCommand, DeviceCommandId, DeviceCommandSubmitError, ManagerNotification, ManagerState,
};
use std::time::Instant;

pub(super) struct TargetInput<M> {
    manager: M,
    suspended: bool,
    pub(super) jiggler: Jiggler,
    pub(super) paste: Runner,
}

impl<M: HidManager> TargetInput<M> {
    pub(super) fn new(manager: M) -> Self {
        Self {
            manager,
            suspended: false,
            jiggler: Jiggler::default(),
            paste: Runner::default(),
        }
    }

    pub(super) fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// Apply mute to user input after local shortcut handling.
    pub(super) fn submit_user_input(&mut self, event: InputEvent) -> Result<(), InputSubmitError> {
        if self.user_input_blocked() {
            Ok(())
        } else {
            self.submit_input(event)
        }
    }

    pub(super) fn user_input_blocked(&self) -> bool {
        self.suspended || self.paste.is_active()
    }

    pub(super) fn start_paste(&mut self, plan: Plan, now: Instant) -> Result<(), String> {
        self.jiggler.pause();
        self.paste.start(plan, &mut self.manager, now)
    }

    pub(super) fn cancel_paste(&mut self, now: Instant) {
        self.paste.cancel(&mut self.manager, now);
    }

    pub(super) fn poll_paste(&mut self, state: ManagerState, now: Instant) -> Option<Outcome> {
        self.paste.poll(&mut self.manager, state, now)
    }

    pub(super) fn toggle_suspended(&mut self) -> Result<(), InputSubmitError> {
        self.suspended = !self.suspended;
        if self.suspended {
            // Serialized after already accepted input. Discards delayed keys and
            // neutralizes keyboard and both mouse interfaces without closing HID.
            self.manager.release_all()?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn inner_mut(&mut self) -> &mut M {
        &mut self.manager
    }
}

impl<M: HidManager> HidManager for TargetInput<M> {
    /// Generated input shares HID readiness and ordering without user-input mute.
    fn submit_input(&mut self, event: InputEvent) -> Result<(), InputSubmitError> {
        self.manager.submit_input(event)
    }

    fn release_all(&mut self) -> Result<(), InputSubmitError> {
        self.manager.release_all()
    }

    fn set_key_delay_enabled(&mut self, enabled: bool) -> Result<(), InputSubmitError> {
        self.manager.set_key_delay_enabled(enabled)
    }

    fn submit_device_command(
        &mut self,
        command: DeviceCommand,
    ) -> Result<DeviceCommandId, DeviceCommandSubmitError> {
        self.manager.submit_device_command(command)
    }

    fn poll_notification(&mut self) -> Option<ManagerNotification> {
        let notification = self.manager.poll_notification();
        if let Some(notification) = &notification {
            self.paste.observe(notification, Instant::now());
        }
        if matches!(
            notification,
            Some(ManagerNotification::StateChanged(state)) if state != ManagerState::Ready
        ) {
            // Keep the connection boundary even when failure and recovery are
            // drained together before application control sees the final state.
            self.jiggler.pause();
        }
        notification
    }

    fn request_shutdown(&mut self) {
        self.manager.request_shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::tests::RecordingHid;
    use crate::hid_input::{AbsolutePosition, ButtonState, MouseButton, RelativeMotion};
    use crate::hid_key::HidKey;

    #[test]
    fn suspension_neutralizes_once_discards_user_input_and_resumes_fresh_input() {
        let mut input = TargetInput::new(RecordingHid::default());
        let key = InputEvent::Key {
            key: HidKey::A,
            state: ButtonState::Pressed,
        };
        input.submit_user_input(key).unwrap();
        input.toggle_suspended().unwrap();
        assert_eq!(input.manager.events, [Some(key), None]);
        for event in [
            key,
            InputEvent::AbsoluteMotion(AbsolutePosition { x: 0.5, y: 0.5 }),
            InputEvent::RelativeMotion(RelativeMotion { dx: 1.0, dy: 2.0 }),
            InputEvent::AbsoluteButton {
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            },
            InputEvent::RelativeButton {
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            },
            InputEvent::AbsoluteWheel { delta: 1.0 },
            InputEvent::RelativeWheel { delta: 1.0 },
        ] {
            input.submit_user_input(event).unwrap();
        }
        input.set_key_delay_enabled(false).unwrap();
        assert_eq!(input.manager.key_delays, [false]);
        assert_eq!(input.manager.events, [Some(key), None]);
        input.toggle_suspended().unwrap();
        assert_eq!(input.manager.events, [Some(key), None]);
        input.submit_user_input(key).unwrap();
        assert_eq!(input.manager.events, [Some(key), None, Some(key)]);
    }

    #[test]
    fn generated_movement_remains_ordered_after_neutralization_while_user_input_is_muted() {
        let mut input = TargetInput::new(RecordingHid::default());
        let button = InputEvent::RelativeButton {
            button: MouseButton::Left,
            state: ButtonState::Pressed,
        };
        input.submit_user_input(button).unwrap();
        input.toggle_suspended().unwrap();
        let movement = InputEvent::RelativeMotion(RelativeMotion { dx: 1.0, dy: 0.0 });
        input.submit_user_input(movement).unwrap();
        input.submit_input(movement).unwrap();
        assert!(input.is_suspended());
        assert_eq!(input.manager.events, [Some(button), None, Some(movement)]);
        input.toggle_suspended().unwrap();
        assert_eq!(input.manager.events, [Some(button), None, Some(movement)]);
    }

    #[test]
    fn generated_input_still_reports_manager_failure_while_muted() {
        let mut input = TargetInput::new(RecordingHid {
            fail: true,
            ..RecordingHid::default()
        });
        input.toggle_suspended().unwrap();
        let movement = InputEvent::RelativeMotion(RelativeMotion { dx: 1.0, dy: 0.0 });
        assert_eq!(input.submit_user_input(movement), Ok(()));
        assert_eq!(
            input.submit_input(movement),
            Err(InputSubmitError::ManagerUnavailable)
        );
        assert_eq!(input.manager.events, [None]);
    }

    #[test]
    fn failure_and_recovery_notifications_discard_the_previous_jiggler_deadline() {
        use super::super::jiggler::IDLE_INTERVAL;
        let now = Instant::now();
        let mut input = TargetInput::new(RecordingHid::default());
        input.jiggler.toggle();
        input.jiggler.update(now, true);
        input.manager.notifications.extend([
            ManagerNotification::StateChanged(ManagerState::Failed),
            ManagerNotification::StateChanged(ManagerState::Ready),
        ]);
        assert!(input.poll_notification().is_some());
        assert!(input.poll_notification().is_some());
        assert!(input.poll_notification().is_none());
        assert!(input.jiggler.is_enabled());
        assert_eq!(input.jiggler.deadline(), None);
        let resumed = now + IDLE_INTERVAL * 10;
        assert_eq!(input.jiggler.update(resumed, true), None);
        assert_eq!(input.jiggler.deadline(), Some(resumed + IDLE_INTERVAL));
    }

    #[test]
    fn failed_neutralization_keeps_input_suspended_and_reports_failure() {
        let mut input = TargetInput::new(RecordingHid {
            fail_release: true,
            ..RecordingHid::default()
        });
        assert_eq!(
            input.toggle_suspended(),
            Err(InputSubmitError::ManagerUnavailable)
        );
        assert!(input.is_suspended());
        input
            .submit_user_input(InputEvent::RelativeWheel { delta: 1.0 })
            .unwrap();
        assert!(input.manager.events.is_empty());
    }
}
