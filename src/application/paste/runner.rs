//! Clock-driven paste dispatch. At most one key event awaits a FIFO status
//! barrier, so a slow controller cannot accumulate an entire paste in its queue.

use super::Plan;
use crate::{
    hardware::hid_connection::TargetStatus,
    hid_input::InputEvent,
    hid_key::HidKey,
    hid_manager::HidManager,
    hid_output_queue::{
        DeviceCommand, DeviceCommandId, DeviceCommandResult, ManagerNotification, ManagerState,
    },
    text_input::Replacement,
};
use std::time::{Duration, Instant};

const KEY_DELAY: Duration = Duration::from_millis(20);
const BARRIER_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
pub(in crate::application) enum Outcome {
    Complete {
        replaced: usize,
        marker: Option<Replacement>,
    },
    Cancelled,
    Failed(String),
}

#[derive(Default)]
pub(in crate::application) struct Runner {
    active: Option<Active>,
    outcome: Option<Outcome>,
}

struct Active {
    plan: Plan,
    group: usize,
    event: usize,
    characters: usize,
    phase: Phase,
    cancel_requested: bool,
}

impl Active {
    fn current_event(&self) -> Option<InputEvent> {
        self.plan.groups.get(self.group)?.get(self.event).copied()
    }

    fn group_len(&self) -> usize {
        self.plan.groups.get(self.group).map_or(0, Vec::len)
    }

    /// Advance past the event whose status barrier just succeeded. Returns true
    /// when the whole plan is complete.
    fn advance(&mut self) -> bool {
        self.event += 1;
        if self.event < self.group_len() {
            return false;
        }
        self.group += 1;
        self.event = 0;
        self.characters += 1;
        self.group == self.plan.groups.len()
    }

    /// Whether no event of a character is in flight, so cancellation cannot
    /// leave a half-sent character (for example a pending dead key) behind.
    fn at_character_boundary(&self) -> bool {
        match self.phase {
            Phase::Ready(_) => self.event == 0,
            Phase::Waiting {
                work: Work::Neutralize,
                ..
            } => true,
            Phase::Waiting {
                work: Work::Event, ..
            }
            | Phase::Waiting {
                work: Work::Cancel, ..
            } => false,
        }
    }
}

enum Phase {
    Ready(Instant),
    Waiting {
        command: DeviceCommandId,
        deadline: Instant,
        work: Work,
    },
}

#[derive(Clone, Copy)]
enum Work {
    Neutralize,
    Event,
    Cancel,
}

impl Runner {
    pub(in crate::application) fn is_active(&self) -> bool {
        self.active.is_some()
    }

    pub(in crate::application) fn start(
        &mut self,
        plan: Plan,
        manager: &mut impl HidManager,
        now: Instant,
    ) -> Result<(), String> {
        if self.is_active() {
            return Err("A paste is already active".into());
        }
        manager
            .release_all()
            .map_err(|error| format!("Cannot neutralize input: {error:?}"))?;
        manager
            .set_key_delay_enabled(false)
            .map_err(|error| format!("Cannot disable key delay: {error:?}"))?;
        let command = manager
            .submit_device_command(DeviceCommand::QueryStatus)
            .map_err(|error| format!("Cannot start paste barrier: {error:?}"))?;
        self.outcome = None;
        self.active = Some(Active {
            plan,
            group: 0,
            event: 0,
            characters: 0,
            phase: Phase::Waiting {
                command,
                deadline: now + BARRIER_TIMEOUT,
                work: Work::Neutralize,
            },
            cancel_requested: false,
        });
        Ok(())
    }

    pub(in crate::application) fn cancel(&mut self, manager: &mut impl HidManager, now: Instant) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        if active.cancel_requested
            || matches!(
                active.phase,
                Phase::Waiting {
                    work: Work::Cancel,
                    ..
                }
            )
        {
            return;
        }
        if active.at_character_boundary() {
            self.cancel_now(manager, now);
        } else if let Some(active) = self.active.as_mut() {
            // Never split a character whose events are already in flight. A
            // released dead key is not in the held set, so releasing keys cannot
            // clear a pending composition.
            active.cancel_requested = true;
        }
    }

    fn cancel_now(&mut self, manager: &mut impl HidManager, now: Instant) {
        let Some(active) = self.active.as_ref() else {
            return;
        };
        if matches!(
            active.phase,
            Phase::Waiting {
                work: Work::Cancel,
                ..
            }
        ) {
            return;
        }
        let result = manager
            .release_all()
            .map_err(|error| format!("Cannot release pasted keys: {error:?}"))
            .and_then(|()| {
                manager
                    .submit_device_command(DeviceCommand::QueryStatus)
                    .map_err(|error| format!("Cannot confirm paste cancellation: {error:?}"))
            });
        match result {
            Ok(command) => {
                if let Some(active) = self.active.as_mut() {
                    active.cancel_requested = false;
                    active.phase = Phase::Waiting {
                        command,
                        deadline: now + BARRIER_TIMEOUT,
                        work: Work::Cancel,
                    };
                }
            }
            Err(error) => self.finish(Outcome::Failed(error)),
        }
    }

    pub(in crate::application) fn observe(
        &mut self,
        notification: &ManagerNotification,
        now: Instant,
    ) {
        if !self.is_active() {
            return;
        }
        match notification {
            ManagerNotification::StateChanged(state) if *state != ManagerState::Ready => {
                self.finish(Outcome::Failed("HID became unavailable".into()));
            }
            ManagerNotification::InputFailed { .. } | ManagerNotification::InputRejected { .. } => {
                self.finish(Outcome::Failed(
                    "HID rejected or failed pasted input".into(),
                ));
            }
            ManagerNotification::DeviceCommandCompleted { command, result } => {
                let Some(active) = self.active.as_ref() else {
                    return;
                };
                let (expected, work) = match active.phase {
                    Phase::Waiting {
                        command: expected,
                        work,
                        ..
                    } => (expected, work),
                    Phase::Ready(_) => return,
                };
                if *command != expected {
                    return;
                }
                if !matches!(result, Ok(DeviceCommandResult::Status(status)) if status.target != TargetStatus::NotEnumerated)
                {
                    self.finish(Outcome::Failed("Paste status barrier failed".into()));
                    return;
                }
                match work {
                    Work::Cancel => self.finish(Outcome::Cancelled),
                    Work::Neutralize => {
                        if let Some(active) = self.active.as_mut() {
                            active.phase = Phase::Ready(now);
                        }
                    }
                    Work::Event => {
                        let finished = self.active.as_mut().is_some_and(|active| active.advance());
                        if self
                            .active
                            .as_ref()
                            .is_some_and(|active| active.cancel_requested)
                        {
                            // Keep the normal inter-event delay even while a
                            // cancellation is pending. poll() applies it at the
                            // next character boundary without splitting the
                            // current character's pacing.
                            if let Some(active) = self.active.as_mut() {
                                active.phase = Phase::Ready(now + KEY_DELAY);
                            }
                        } else if finished {
                            self.finish_complete();
                        } else if let Some(active) = self.active.as_mut() {
                            active.phase = Phase::Ready(now + KEY_DELAY);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub(in crate::application) fn poll(
        &mut self,
        manager: &mut impl HidManager,
        state: ManagerState,
        now: Instant,
    ) -> Option<Outcome> {
        if self.is_active() && state != ManagerState::Ready {
            self.finish(Outcome::Failed("HID is unavailable".into()));
        }

        if self
            .active
            .as_ref()
            .is_some_and(|active| active.cancel_requested && active.at_character_boundary())
        {
            self.cancel_now(manager, now);
        }

        enum Action {
            Nothing,
            CancelTimedOut,
            Cancel,
            Submit(InputEvent),
            Complete,
        }

        let action = match self.active.as_ref() {
            None => Action::Nothing,
            Some(active) => match active.phase {
                Phase::Waiting {
                    deadline,
                    work: Work::Cancel,
                    ..
                } if now >= deadline => Action::CancelTimedOut,
                Phase::Waiting { deadline, .. } if now >= deadline => Action::Cancel,
                Phase::Ready(deadline) if now >= deadline => match active.current_event() {
                    Some(event) => Action::Submit(event),
                    None => Action::Complete,
                },
                _ => Action::Nothing,
            },
        };

        match action {
            Action::Nothing => {}
            Action::CancelTimedOut => {
                self.finish(Outcome::Failed("Paste cancellation timed out".into()))
            }
            Action::Cancel => self.cancel_now(manager, now),
            Action::Complete => self.finish_complete(),
            Action::Submit(event) => {
                let result = manager
                    .submit_input(event)
                    .map_err(|error| format!("Cannot submit pasted input: {error:?}"))
                    .and_then(|()| {
                        manager
                            .submit_device_command(DeviceCommand::QueryStatus)
                            .map_err(|error| format!("Cannot submit paste barrier: {error:?}"))
                    });
                match result {
                    Ok(command) => {
                        if let Some(active) = self.active.as_mut() {
                            active.phase = Phase::Waiting {
                                command,
                                deadline: now + BARRIER_TIMEOUT,
                                work: Work::Event,
                            };
                        }
                    }
                    Err(error) => self.finish(Outcome::Failed(error)),
                }
            }
        }
        self.outcome.take()
    }

    pub(in crate::application) fn deadline(&self) -> Option<Instant> {
        self.active.as_ref().map(|active| match active.phase {
            Phase::Ready(deadline) | Phase::Waiting { deadline, .. } => deadline,
        })
    }

    pub(in crate::application) fn progress(&self, menu_key: HidKey) -> Option<String> {
        self.active.as_ref().map(|active| {
            if matches!(
                active.phase,
                Phase::Waiting {
                    work: Work::Cancel,
                    ..
                }
            ) {
                return "Cancelling paste...".into();
            }
            let total = active.plan.characters();
            let filled = active.characters * 16 / total.max(1);
            format!(
                "Pasting [{}{}] {}/{}  Esc/{menu_key} cancels",
                "#".repeat(filled.min(16)),
                "-".repeat(16 - filled.min(16)),
                active.characters,
                total
            )
        })
    }

    fn finish_complete(&mut self) {
        let (replaced, marker) = self
            .active
            .as_ref()
            .map(|active| (active.plan.replaced, active.plan.marker))
            .unwrap_or((0, None));
        self.active = None;
        self.outcome = Some(Outcome::Complete { replaced, marker });
    }

    fn finish(&mut self, outcome: Outcome) {
        self.active = None;
        self.outcome = Some(outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::tests::RecordingHid, hardware::hid_connection::HidStatus,
        hid_input::ButtonState,
    };
    use ButtonState::{Pressed, Released};

    fn key(key: HidKey, state: ButtonState) -> InputEvent {
        InputEvent::Key { key, state }
    }

    fn plan() -> Plan {
        Plan {
            layout: "Test".into(),
            groups: vec![
                vec![key(HidKey::A, Pressed), key(HidKey::A, Released)],
                vec![key(HidKey::A, Pressed), key(HidKey::A, Released)],
            ],
            replaced: 0,
            marker: None,
        }
    }

    fn flat(plan: &Plan) -> Vec<InputEvent> {
        plan.groups.iter().flatten().copied().collect()
    }

    fn acknowledge(runner: &mut Runner, manager: &RecordingHid, now: Instant) {
        runner.observe(
            &ManagerNotification::DeviceCommandCompleted {
                command: *manager.commands.last().unwrap(),
                result: Ok(DeviceCommandResult::Status(HidStatus {
                    target: TargetStatus::Enumerated,
                    keyboard_leds: None,
                })),
            },
            now,
        );
    }

    #[test]
    fn pacing_waits_for_each_completion_and_never_accumulates_a_backlog() {
        let now = Instant::now();
        let mut runner = Runner::default();
        let mut manager = RecordingHid::default();
        runner.start(plan(), &mut manager, now).unwrap();
        assert_eq!(manager.events, [None]);
        runner.poll(
            &mut manager,
            ManagerState::Ready,
            now + Duration::from_secs(1),
        );
        assert_eq!(manager.events, [None]);
        let mut time = now + Duration::from_secs(1);
        acknowledge(&mut runner, &manager, time);
        for index in 0..4 {
            assert_eq!(runner.poll(&mut manager, ManagerState::Ready, time), None);
            assert_eq!(manager.events.len(), index + 2);
            runner.poll(
                &mut manager,
                ManagerState::Ready,
                time + Duration::from_secs(1),
            );
            assert_eq!(manager.events.len(), index + 2);
            time += Duration::from_secs(1);
            acknowledge(&mut runner, &manager, time);
            if index < 3 {
                assert_eq!(
                    runner.poll(
                        &mut manager,
                        ManagerState::Ready,
                        time + KEY_DELAY - Duration::from_nanos(1)
                    ),
                    None
                );
                assert_eq!(manager.events.len(), index + 2);
            }
            if index == 1 {
                assert!(
                    runner
                        .progress(HidKey::ScrollLock)
                        .unwrap()
                        .contains("1/2  Esc/ScrollLock cancels")
                );
            }
            time += KEY_DELAY;
        }
        assert_eq!(
            runner.poll(&mut manager, ManagerState::Ready, time),
            Some(Outcome::Complete {
                replaced: 0,
                marker: None
            })
        );
        assert!(!runner.is_active());
        assert_eq!(
            manager.events[1..],
            flat(&plan()).into_iter().map(Some).collect::<Vec<_>>()
        );
    }

    #[test]
    fn cancellation_at_a_character_boundary_releases_and_ignores_the_old_barrier() {
        let now = Instant::now();
        let mut runner = Runner::default();
        let mut manager = RecordingHid::default();
        runner.start(plan(), &mut manager, now).unwrap();
        acknowledge(&mut runner, &manager, now);
        let old = *manager.commands.last().unwrap();
        runner.cancel(&mut manager, now);
        runner.cancel(&mut manager, now);
        assert_eq!(manager.events, [None, None]);
        runner.observe(
            &ManagerNotification::DeviceCommandCompleted {
                command: old,
                result: Err(crate::hid_output_queue::DeviceCommandFailure::Cancelled),
            },
            now,
        );
        assert!(runner.is_active());
        acknowledge(&mut runner, &manager, now);
        assert_eq!(
            runner.poll(&mut manager, ManagerState::Ready, now),
            Some(Outcome::Cancelled)
        );
        assert_eq!(manager.events.len(), 2);
    }

    #[test]
    fn multi_event_character_is_never_split_and_counts_once() {
        let now = Instant::now();
        let mut runner = Runner::default();
        let mut manager = RecordingHid::default();
        let mut shifted = plan();
        shifted.groups = vec![vec![
            key(HidKey::LeftShift, Pressed),
            key(HidKey::A, Pressed),
            key(HidKey::A, Released),
            key(HidKey::LeftShift, Released),
        ]];
        runner.start(shifted, &mut manager, now).unwrap();
        acknowledge(&mut runner, &manager, now);
        runner.poll(&mut manager, ManagerState::Ready, now);
        assert_eq!(manager.events.len(), 2);
        let mut time = now;
        runner.cancel(&mut manager, time);
        // Deferred: nothing is released while the character is in flight.
        assert_eq!(manager.events.len(), 2);
        for remaining in 1..4 {
            time += KEY_DELAY;
            acknowledge(&mut runner, &manager, time);
            // The next event keeps the normal delay even though a cancellation
            // is pending; only the character boundary is special.
            assert_eq!(runner.poll(&mut manager, ManagerState::Ready, time), None);
            time += KEY_DELAY;
            runner.poll(&mut manager, ManagerState::Ready, time);
            assert_eq!(manager.events.len(), 2 + remaining);
        }
        // The final event is in flight; completing it makes the character whole.
        time += KEY_DELAY;
        acknowledge(&mut runner, &manager, time);
        assert!(
            runner
                .progress(HidKey::ScrollLock)
                .unwrap()
                .contains("1/1  Esc/ScrollLock cancels")
        );
        runner.poll(&mut manager, ManagerState::Ready, time);
        assert_eq!(manager.events.len(), 6);
        assert_eq!(manager.events.last(), Some(&None));
        acknowledge(&mut runner, &manager, time);
        assert_eq!(
            runner.poll(&mut manager, ManagerState::Ready, time),
            Some(Outcome::Cancelled)
        );
    }

    #[test]
    fn pending_cancellation_keeps_the_per_event_delay() {
        let now = Instant::now();
        let mut runner = Runner::default();
        let mut manager = RecordingHid::default();
        let mut shifted = plan();
        shifted.groups = vec![vec![
            key(HidKey::LeftShift, Pressed),
            key(HidKey::A, Pressed),
            key(HidKey::A, Released),
            key(HidKey::LeftShift, Released),
        ]];
        runner.start(shifted, &mut manager, now).unwrap();
        acknowledge(&mut runner, &manager, now);
        runner.poll(&mut manager, ManagerState::Ready, now);
        assert_eq!(manager.events.len(), 2);
        runner.cancel(&mut manager, now);
        acknowledge(&mut runner, &manager, now);
        // Still inside the character: the next event must wait KEY_DELAY.
        assert_eq!(runner.poll(&mut manager, ManagerState::Ready, now), None);
        assert_eq!(manager.events.len(), 2);
        runner.poll(&mut manager, ManagerState::Ready, now + KEY_DELAY);
        assert_eq!(manager.events.len(), 3);
    }

    #[test]
    fn disconnect_and_reconnect_never_resume_the_old_plan() {
        let now = Instant::now();
        let mut runner = Runner::default();
        let mut manager = RecordingHid::default();
        runner.start(plan(), &mut manager, now).unwrap();
        runner.observe(
            &ManagerNotification::StateChanged(ManagerState::Failed),
            now,
        );
        runner.observe(&ManagerNotification::StateChanged(ManagerState::Ready), now);
        acknowledge(&mut runner, &manager, now);
        assert!(matches!(
            runner.poll(&mut manager, ManagerState::Ready, now),
            Some(Outcome::Failed(_))
        ));
        assert_eq!(manager.events, [None]);
        assert!(runner.deadline().is_none());
    }

    #[test]
    fn stalled_barriers_cancel_once_and_then_fail_without_retries() {
        let now = Instant::now();
        let mut runner = Runner::default();
        let mut manager = RecordingHid::default();
        runner.start(plan(), &mut manager, now).unwrap();
        assert_eq!(
            runner.poll(&mut manager, ManagerState::Ready, now + BARRIER_TIMEOUT),
            None
        );
        assert_eq!(manager.events, [None, None]);
        assert!(matches!(
            runner.poll(&mut manager, ManagerState::Ready, now + BARRIER_TIMEOUT * 2),
            Some(Outcome::Failed(_))
        ));
        assert_eq!(manager.commands.len(), 2);
        assert!(runner.deadline().is_none());
    }

    #[test]
    fn submission_failure_stops_instead_of_retrying_the_event() {
        let now = Instant::now();
        let mut runner = Runner::default();
        let mut manager = RecordingHid::default();
        runner.start(plan(), &mut manager, now).unwrap();
        acknowledge(&mut runner, &manager, now);
        manager.fail = true;
        assert!(matches!(
            runner.poll(&mut manager, ManagerState::Ready, now),
            Some(Outcome::Failed(_))
        ));
        assert_eq!(manager.events, [None]);
        assert_eq!(
            runner.poll(&mut manager, ManagerState::Ready, now + KEY_DELAY),
            None
        );
    }
}
