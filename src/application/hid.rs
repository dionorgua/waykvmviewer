//! Application-side HID readiness and scheduling over the serialized worker.

use super::ui_status::{HostStatus, TargetStatus};
use crate::device::Device;
use crate::hardware::Ch9329HidTransport;
use crate::hid_manager::{HidManager, ThreadedHidManager};
use crate::hid_output_queue::{
    DeviceCommand, DeviceCommandId, DeviceCommandSubmitError, ManagerNotification, ManagerState,
    ThreadedOutputQueue,
};
use std::{
    io,
    time::{Duration, Instant},
};

const TRANSACTION_TIMEOUT: Duration = Duration::from_secs(2);
const TARGET_STATUS_POLL_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Default)]
enum TargetQuery {
    #[default]
    Idle,
    Scheduled(Instant),
    Pending(DeviceCommandId),
}

#[derive(Default)]
pub(super) struct TargetPolling {
    query: TargetQuery,
}

impl TargetPolling {
    fn state_changed(&mut self, state: ManagerState) {
        if !matches!(state, ManagerState::Ready | ManagerState::WaitingForTarget)
            && !matches!(self.query, TargetQuery::Pending(_))
        {
            self.query = TargetQuery::Idle;
        }
    }

    fn completed(&mut self, command: DeviceCommandId, now: Instant) {
        if matches!(self.query, TargetQuery::Pending(pending) if pending == command) {
            self.query = TargetQuery::Scheduled(now + TARGET_STATUS_POLL_INTERVAL);
        }
    }

    /// No deadline while disconnected or awaiting a command completion. The
    /// worker's existing notification wakes control when that command finishes.
    fn update(
        &mut self,
        manager: &mut impl HidManager,
        state: &mut ManagerState,
        now: Instant,
    ) -> Option<Instant> {
        self.state_changed(*state);
        if !matches!(*state, ManagerState::Ready | ManagerState::WaitingForTarget) {
            // Retain the identity of an outstanding query across state changes.
            return None;
        }
        if matches!(self.query, TargetQuery::Idle) {
            self.query = TargetQuery::Scheduled(now + TARGET_STATUS_POLL_INTERVAL);
        }
        let TargetQuery::Scheduled(deadline) = self.query else {
            return None;
        };
        if now < deadline {
            return Some(deadline);
        }
        match manager.submit_device_command(DeviceCommand::QueryTargetStatus) {
            Ok(command) => {
                self.query = TargetQuery::Pending(command);
                None
            }
            Err(DeviceCommandSubmitError::NotReady) => {
                let deadline = now + TARGET_STATUS_POLL_INTERVAL;
                self.query = TargetQuery::Scheduled(deadline);
                Some(deadline)
            }
            Err(error) => {
                log::warn!("Cannot submit TARGET status query: {error:?}");
                self.query = TargetQuery::Idle;
                *state = ManagerState::Failed;
                None
            }
        }
    }
}

pub(super) fn open(
    device: Device,
    wakeup: impl Fn() + Send + 'static,
) -> io::Result<ThreadedHidManager> {
    let backend = Ch9329HidTransport::new(TRANSACTION_TIMEOUT)
        .map_err(|error| io::Error::other(format!("Cannot create HID backend: {error:?}")))?;
    let output = ThreadedOutputQueue::spawn(backend)?;
    let mut manager = ThreadedHidManager::spawn_with_wakeup(output, wakeup)?;
    log::info!("Opening HID controller: {}", device.devnode.display());
    manager
        .submit_device_command(DeviceCommand::Open(device))
        .map_err(|error| io::Error::other(format!("Cannot submit HID connection: {error:?}")))?;
    Ok(manager)
}

pub(super) fn poll(
    manager: &mut impl HidManager,
    state: &mut ManagerState,
    target: &mut TargetPolling,
    now: Instant,
) -> Option<Instant> {
    while let Some(notification) = manager.poll_notification() {
        match notification {
            ManagerNotification::StateChanged(next) => {
                target.state_changed(next);
                if *state != next {
                    log::info!("HID controller: {state:?} -> {next:?}");
                    *state = next;
                }
            }
            ManagerNotification::DeviceCommandCompleted { command, result } => {
                target.completed(command, now);
                match result {
                    Ok(result) => log::debug!("HID command {command:?}: {result:?}"),
                    Err(error) => log::warn!("HID command {command:?} failed: {error:?}"),
                }
            }
            ManagerNotification::InputFailed { error } => {
                log::warn!("HID input failed: {error:?}");
            }
            ManagerNotification::InputRejected { event, reason } => {
                log::debug!("HID input rejected: {reason:?}; {event:?}");
            }
        }
    }
    target.update(manager, state, now)
}

pub(super) fn indicators(state: ManagerState) -> (HostStatus, TargetStatus) {
    // This application currently selects only CH9329, which supports TARGET
    // status. Its Ready follows reported enumeration and neutral initialization.
    // HOST reports controller communication independently of TARGET enumeration.
    // Neither indicator depends on window focus.
    match state {
        ManagerState::Ready => (HostStatus::Connected, TargetStatus::ReportedPresent),
        ManagerState::WaitingForTarget => (HostStatus::Connected, TargetStatus::Unavailable),
        _ => (HostStatus::Unavailable, TargetStatus::Unavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        hardware::hid_connection::TargetStatus as ReportedTarget,
        hid_input::InputEvent,
        hid_manager::InputSubmitError,
        hid_output_queue::{DeviceCommandFailure, DeviceCommandResult},
    };
    use std::collections::VecDeque;

    #[derive(Default)]
    struct RecordingManager {
        notifications: VecDeque<ManagerNotification>,
        attempts: u64,
        reject: Option<DeviceCommandSubmitError>,
    }

    impl RecordingManager {
        fn complete(
            &mut self,
            command: u64,
            result: Result<DeviceCommandResult, DeviceCommandFailure>,
        ) {
            self.notifications
                .push_back(ManagerNotification::DeviceCommandCompleted {
                    command: DeviceCommandId(command),
                    result,
                });
        }
    }

    impl HidManager for RecordingManager {
        fn submit_input(&mut self, _: InputEvent) -> Result<(), InputSubmitError> {
            unreachable!("Status polling must not submit input")
        }
        fn release_all(&mut self) -> Result<(), InputSubmitError> {
            unreachable!("Initialization belongs to the HID worker")
        }
        fn set_key_delay_enabled(&mut self, _: bool) -> Result<(), InputSubmitError> {
            unreachable!("Status polling must not change input policy")
        }
        fn submit_device_command(
            &mut self,
            command: DeviceCommand,
        ) -> Result<DeviceCommandId, DeviceCommandSubmitError> {
            assert!(matches!(command, DeviceCommand::QueryTargetStatus));
            self.attempts += 1;
            match self.reject.take() {
                Some(error) => Err(error),
                None => Ok(DeviceCommandId(self.attempts)),
            }
        }
        fn poll_notification(&mut self) -> Option<ManagerNotification> {
            self.notifications.pop_front()
        }
        fn request_shutdown(&mut self) {}
    }

    fn start_query(state: &mut ManagerState) -> (RecordingManager, TargetPolling, Instant) {
        let now = Instant::now();
        let mut manager = RecordingManager::default();
        let mut target = TargetPolling::default();
        let due = now + TARGET_STATUS_POLL_INTERVAL;
        assert_eq!(poll(&mut manager, state, &mut target, now), Some(due));
        assert_eq!(
            poll(
                &mut manager,
                state,
                &mut target,
                due - Duration::from_nanos(1)
            ),
            Some(due)
        );
        assert_eq!(manager.attempts, 0);
        assert_eq!(poll(&mut manager, state, &mut target, due), None);
        assert_eq!(manager.attempts, 1);
        (manager, target, due)
    }

    #[test]
    fn queries_wait_for_completion_and_ignore_unrelated_command_results() {
        let mut state = ManagerState::WaitingForTarget;
        let (mut manager, mut target, due) = start_query(&mut state);
        let later = due + TARGET_STATUS_POLL_INTERVAL * 10;
        assert_eq!(poll(&mut manager, &mut state, &mut target, later), None);
        manager.complete(99, Ok(DeviceCommandResult::Opened));
        assert_eq!(poll(&mut manager, &mut state, &mut target, later), None);
        assert_eq!(manager.attempts, 1);
        manager.complete(
            1,
            Ok(DeviceCommandResult::TargetStatus(
                ReportedTarget::NotEnumerated,
            )),
        );
        let next = later + TARGET_STATUS_POLL_INTERVAL;
        assert_eq!(
            poll(&mut manager, &mut state, &mut target, later),
            Some(next)
        );
        assert_eq!(poll(&mut manager, &mut state, &mut target, next), None);
        assert_eq!(manager.attempts, 2);
    }

    #[test]
    fn refreshed_target_readiness_updates_indicators_without_affecting_host_connection() {
        let mut state = ManagerState::WaitingForTarget;
        let (mut manager, mut target, due) = start_query(&mut state);
        for (id, next_state, result, expected_target) in [
            (
                1,
                ManagerState::Ready,
                ReportedTarget::Enumerated,
                TargetStatus::ReportedPresent,
            ),
            (
                2,
                ManagerState::WaitingForTarget,
                ReportedTarget::NotEnumerated,
                TargetStatus::Unavailable,
            ),
        ] {
            manager
                .notifications
                .push_back(ManagerNotification::StateChanged(next_state));
            manager.complete(id, Ok(DeviceCommandResult::TargetStatus(result)));
            let completed = due + TARGET_STATUS_POLL_INTERVAL * (id as u32 - 1);
            let next = completed + TARGET_STATUS_POLL_INTERVAL;
            assert_eq!(
                poll(&mut manager, &mut state, &mut target, completed),
                Some(next)
            );
            assert_eq!(state, next_state);
            assert_eq!(indicators(state), (HostStatus::Connected, expected_target));
            assert_eq!(poll(&mut manager, &mut state, &mut target, next), None);
        }
    }

    #[test]
    fn disconnected_states_have_no_query_timer_and_recovery_starts_a_fresh_interval() {
        let now = Instant::now();
        let mut manager = RecordingManager::default();
        let mut target = TargetPolling::default();
        for mut state in [
            ManagerState::Closed,
            ManagerState::Opening,
            ManagerState::Failed,
            ManagerState::Closing,
            ManagerState::Rebooting,
            ManagerState::Stopping,
            ManagerState::Stopped,
        ] {
            assert_eq!(poll(&mut manager, &mut state, &mut target, now), None);
        }
        assert_eq!(manager.attempts, 0);
        let mut state = ManagerState::Ready;
        assert_eq!(
            poll(&mut manager, &mut state, &mut target, now),
            Some(now + TARGET_STATUS_POLL_INTERVAL)
        );
        manager
            .notifications
            .push_back(ManagerNotification::StateChanged(ManagerState::Failed));
        assert_eq!(poll(&mut manager, &mut state, &mut target, now), None);
        let later = now + TARGET_STATUS_POLL_INTERVAL * 10;
        manager
            .notifications
            .push_back(ManagerNotification::StateChanged(ManagerState::Ready));
        assert_eq!(
            poll(&mut manager, &mut state, &mut target, later),
            Some(later + TARGET_STATUS_POLL_INTERVAL)
        );
        assert_eq!(manager.attempts, 0);
        // A failure and recovery drained together must also discard the old deadline.
        let recovered = later + TARGET_STATUS_POLL_INTERVAL * 10;
        for next in [ManagerState::Failed, ManagerState::Ready] {
            manager
                .notifications
                .push_back(ManagerNotification::StateChanged(next));
        }
        assert_eq!(
            poll(&mut manager, &mut state, &mut target, recovered),
            Some(recovered + TARGET_STATUS_POLL_INTERVAL)
        );
        assert_eq!(manager.attempts, 0);
    }

    #[test]
    fn state_changes_do_not_lose_an_outstanding_query_identity() {
        let mut state = ManagerState::Ready;
        let (mut manager, mut target, due) = start_query(&mut state);
        let later = due + TARGET_STATUS_POLL_INTERVAL * 10;
        for next in [
            ManagerState::Failed,
            ManagerState::Opening,
            ManagerState::Ready,
        ] {
            manager
                .notifications
                .push_back(ManagerNotification::StateChanged(next));
            assert_eq!(poll(&mut manager, &mut state, &mut target, later), None);
        }
        assert_eq!(manager.attempts, 1);
        manager.complete(1, Err(DeviceCommandFailure::Cancelled));
        assert_eq!(
            poll(&mut manager, &mut state, &mut target, later),
            Some(later + TARGET_STATUS_POLL_INTERVAL)
        );
    }

    #[test]
    fn submission_errors_retry_not_ready_with_a_delay_and_stop_if_manager_is_gone() {
        let now = Instant::now();
        for error in [
            DeviceCommandSubmitError::NotReady,
            DeviceCommandSubmitError::Stopping,
            DeviceCommandSubmitError::WorkerUnavailable,
        ] {
            let mut manager = RecordingManager {
                reject: Some(error),
                ..RecordingManager::default()
            };
            let mut target = TargetPolling::default();
            let mut state = ManagerState::Ready;
            let due = now + TARGET_STATUS_POLL_INTERVAL;
            assert_eq!(poll(&mut manager, &mut state, &mut target, now), Some(due));
            let deadline = poll(&mut manager, &mut state, &mut target, due);
            assert_eq!(manager.attempts, 1);
            if error == DeviceCommandSubmitError::NotReady {
                assert_eq!(deadline, Some(due + TARGET_STATUS_POLL_INTERVAL));
                assert_eq!(poll(&mut manager, &mut state, &mut target, due), deadline);
            } else {
                assert_eq!(deadline, None);
                assert_eq!(state, ManagerState::Failed);
                assert_eq!(
                    poll(
                        &mut manager,
                        &mut state,
                        &mut target,
                        due + TARGET_STATUS_POLL_INTERVAL
                    ),
                    None
                );
            }
            assert_eq!(manager.attempts, 1);
        }
    }

    #[test]
    fn host_connection_is_independent_of_target_enumeration() {
        assert_eq!(
            indicators(ManagerState::WaitingForTarget),
            (HostStatus::Connected, TargetStatus::Unavailable)
        );
        assert_eq!(
            indicators(ManagerState::Ready),
            (HostStatus::Connected, TargetStatus::ReportedPresent)
        );
        for state in [
            ManagerState::Closed,
            ManagerState::Opening,
            ManagerState::Closing,
            ManagerState::Rebooting,
            ManagerState::Failed,
            ManagerState::Stopping,
            ManagerState::Stopped,
        ] {
            assert_eq!(
                indicators(state),
                (HostStatus::Unavailable, TargetStatus::Unavailable)
            );
        }
    }
}
