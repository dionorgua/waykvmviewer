//! Clock-driven paste dispatch. At most one key event awaits a FIFO status
//! barrier, so a slow controller cannot accumulate an entire paste in its queue.

use super::Plan;
use crate::{
    hardware::hid_connection::TargetStatus,
    hid_input::{ButtonState, InputEvent},
    hid_key::HidKey,
    hid_manager::HidManager,
    hid_output_queue::{
        DeviceCommand, DeviceCommandId, DeviceCommandResult, ManagerNotification, ManagerState,
    },
};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

const KEY_DELAY: Duration = Duration::from_millis(20);
const BARRIER_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, PartialEq, Eq)]
pub(in crate::application) enum Outcome {
    Complete,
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
    position: usize,
    characters: usize,
    held: BTreeSet<HidKey>,
    phase: Phase,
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
    Event(InputEvent),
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
            position: 0,
            characters: 0,
            held: BTreeSet::new(),
            phase: Phase::Waiting {
                command,
                deadline: now + BARRIER_TIMEOUT,
                work: Work::Neutralize,
            },
        });
        Ok(())
    }

    pub(in crate::application) fn cancel(&mut self, manager: &mut impl HidManager, now: Instant) {
        let Some(active) = self.active.as_mut() else {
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
        // Only the current event can already be in flight. Neutralization is
        // ordered after it; no further planned events are submitted.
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
                active.phase = Phase::Waiting {
                    command,
                    deadline: now + BARRIER_TIMEOUT,
                    work: Work::Cancel,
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
                let active = self.active.as_mut().expect("Active paste checked above");
                let Phase::Waiting {
                    command: expected,
                    work,
                    ..
                } = active.phase
                else {
                    return;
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
                    Work::Neutralize => active.phase = Phase::Ready(now),
                    Work::Event(event) => {
                        if let InputEvent::Key { key, state } = event {
                            match state {
                                ButtonState::Pressed => {
                                    active.held.insert(key);
                                }
                                ButtonState::Released => {
                                    active.held.remove(&key);
                                }
                            }
                        }
                        active.position += 1;
                        if active.held.is_empty() {
                            active.characters += 1;
                        }
                        if active.position == active.plan.events.len() {
                            self.finish(Outcome::Complete);
                        } else {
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
        if let Some(active) = self.active.as_ref() {
            match active.phase {
                Phase::Waiting {
                    deadline,
                    work: Work::Cancel,
                    ..
                } if now >= deadline => {
                    self.finish(Outcome::Failed("Paste cancellation timed out".into()));
                }
                Phase::Waiting { deadline, .. } if now >= deadline => {
                    self.cancel(manager, now);
                }
                Phase::Ready(deadline) if now >= deadline => {
                    if let Some(&event) = active.plan.events.get(active.position) {
                        let result = manager
                            .submit_input(event)
                            .map_err(|error| format!("Cannot submit pasted input: {error:?}"))
                            .and_then(|()| {
                                manager
                                    .submit_device_command(DeviceCommand::QueryStatus)
                                    .map_err(|error| {
                                        format!("Cannot submit paste barrier: {error:?}")
                                    })
                            });
                        match result {
                            Ok(command) => {
                                self.active
                                    .as_mut()
                                    .expect("Active paste checked above")
                                    .phase = Phase::Waiting {
                                    command,
                                    deadline: now + BARRIER_TIMEOUT,
                                    work: Work::Event(event),
                                }
                            }
                            Err(error) => self.finish(Outcome::Failed(error)),
                        }
                    } else {
                        self.finish(Outcome::Complete);
                    }
                }
                _ => {}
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
            let filled = active.characters * 16 / active.plan.characters.max(1);
            format!(
                "Pasting [{}{}] {}/{}  Esc/{menu_key} cancels",
                "#".repeat(filled.min(16)),
                "-".repeat(16 - filled.min(16)),
                active.characters,
                active.plan.characters
            )
        })
    }

    fn finish(&mut self, outcome: Outcome) {
        self.active = None;
        self.outcome = Some(outcome);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{application::tests::RecordingHid, hardware::hid_connection::HidStatus};
    use ButtonState::{Pressed, Released};

    fn key(key: HidKey, state: ButtonState) -> InputEvent {
        InputEvent::Key { key, state }
    }

    fn plan() -> Plan {
        Plan {
            layout: "Test".into(),
            characters: 2,
            events: [Pressed, Released, Pressed, Released]
                .map(|state| key(HidKey::A, state))
                .to_vec(),
        }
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
            Some(Outcome::Complete)
        );
        assert!(!runner.is_active());
        assert_eq!(
            manager.events[1..],
            plan().events.into_iter().map(Some).collect::<Vec<_>>()
        );
    }

    #[test]
    fn cancellation_releases_a_held_modifier_and_ignores_the_old_barrier() {
        let now = Instant::now();
        let mut runner = Runner::default();
        let mut manager = RecordingHid::default();
        let mut shifted = plan();
        shifted.events.insert(0, key(HidKey::LeftShift, Pressed));
        runner.start(shifted, &mut manager, now).unwrap();
        acknowledge(&mut runner, &manager, now);
        runner.poll(&mut manager, ManagerState::Ready, now);
        let old = *manager.commands.last().unwrap();
        runner.cancel(&mut manager, now);
        runner.cancel(&mut manager, now);
        assert_eq!(
            manager.events,
            [None, Some(key(HidKey::LeftShift, Pressed)), None]
        );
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
