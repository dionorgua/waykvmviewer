//! Application-side HID readiness and scheduling over the serialized worker.

use super::{
    information::{StatusUpdate, hid_update},
    ui_status::{HostStatus, KeyboardLedsStatus, TargetStatus},
};
use crate::device::Device;
use crate::hardware::Ch9329HidTransport;
use crate::hardware::ControllerKind;
use crate::hardware::DeviceFailure;
use crate::hardware::hid_connection::TargetStatus as ReportedTarget;
use crate::hid_input::InputEvent;
use crate::hid_manager::{HidManager, InputSubmitError, ThreadedHidManager};
use crate::hid_output_queue::{
    DeviceCommand, DeviceCommandId, DeviceCommandResult, DeviceCommandSubmitError,
    ManagerNotification, ManagerState, ThreadedOutputQueue,
};
use std::{
    io,
    sync::Arc,
    sync::atomic::AtomicBool,
    time::{Duration, Instant},
};

const TRANSACTION_TIMEOUT: Duration = Duration::from_secs(2);
const HID_STATUS_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// One HID runtime: a real controller or a permanently unavailable sink.
pub(super) enum RuntimeHid {
    Active(ThreadedHidManager),
    Disabled,
}

impl HidManager for RuntimeHid {
    fn submit_input(&mut self, event: InputEvent) -> Result<(), InputSubmitError> {
        match self {
            Self::Active(manager) => manager.submit_input(event),
            Self::Disabled => Ok(()),
        }
    }

    fn release_all(&mut self) -> Result<(), InputSubmitError> {
        match self {
            Self::Active(manager) => manager.release_all(),
            Self::Disabled => Ok(()),
        }
    }

    fn set_key_delay_enabled(&mut self, enabled: bool) -> Result<(), InputSubmitError> {
        match self {
            Self::Active(manager) => manager.set_key_delay_enabled(enabled),
            Self::Disabled => Ok(()),
        }
    }

    fn submit_device_command(
        &mut self,
        command: DeviceCommand,
    ) -> Result<DeviceCommandId, DeviceCommandSubmitError> {
        match self {
            Self::Active(manager) => manager.submit_device_command(command),
            Self::Disabled => Err(DeviceCommandSubmitError::NotReady),
        }
    }

    fn poll_notification(&mut self) -> Option<ManagerNotification> {
        match self {
            Self::Active(manager) => manager.poll_notification(),
            Self::Disabled => None,
        }
    }

    fn request_shutdown(&mut self) {
        if let Self::Active(manager) = self {
            manager.request_shutdown();
        }
    }
}

#[derive(Default)]
enum StatusQuery {
    #[default]
    Idle,
    Scheduled(Instant),
    Pending(DeviceCommandId),
}

#[derive(Default)]
pub(super) struct Control {
    query: StatusQuery,
    opening: Option<DeviceCommandId>,
    reopen_after_reset: Option<Device>,
    reset_reboot: Option<DeviceCommandId>,
    reset_reopen: Option<DeviceCommandId>,
    reset_failed: bool,
    keyboard_leds: Option<KeyboardLedsStatus>,
    last_failure: Option<DeviceFailure>,
    last_reason: Option<String>,
}

impl Control {
    pub(super) fn needs_recovery(&self, state: ManagerState) -> bool {
        state == ManagerState::Failed && self.opening.is_none()
    }

    pub(super) fn is_connected(&self, state: ManagerState) -> bool {
        self.reopen_after_reset.is_none()
            && self.opening.is_none()
            && matches!(state, ManagerState::Ready | ManagerState::WaitingForTarget)
    }

    fn request_open(
        &mut self,
        manager: &mut impl HidManager,
        device: Device,
    ) -> Result<(), DeviceCommandSubmitError> {
        if self.opening.is_some() {
            return Err(DeviceCommandSubmitError::NotReady);
        }
        let command = manager.submit_device_command(DeviceCommand::Open(device))?;
        self.opening = Some(command);
        self.keyboard_leds = None;
        self.reset_status_schedule();
        Ok(())
    }

    pub(super) fn reopen(
        &mut self,
        manager: &mut impl HidManager,
        state: &mut ManagerState,
        device: Device,
    ) -> Result<(), DeviceCommandSubmitError> {
        if !self.needs_recovery(*state) {
            return Err(DeviceCommandSubmitError::NotReady);
        }
        self.request_open(manager, device)?;
        *state = ManagerState::Opening;
        Ok(())
    }

    /// Request one controller reboot, then reopen after the worker settles and
    /// closes the old connection. An uncertain reboot is never retried.
    pub(super) fn reset(
        &mut self,
        manager: &mut impl HidManager,
        state: &mut ManagerState,
        device: Device,
    ) -> Result<(), DeviceCommandSubmitError> {
        if !self.is_connected(*state) {
            return Err(DeviceCommandSubmitError::NotReady);
        }
        let command = manager.submit_device_command(DeviceCommand::Reboot)?;
        self.reset_reboot = Some(command);
        self.reopen_after_reset = Some(device);
        self.keyboard_leds = None;
        self.reset_status_schedule();
        *state = ManagerState::Rebooting;
        Ok(())
    }

    pub(super) fn take_reset_failure(&mut self) -> bool {
        std::mem::take(&mut self.reset_failed)
    }

    fn reset_status_schedule(&mut self) {
        // An old query still has to report completion before another is queued.
        if !matches!(self.query, StatusQuery::Pending(_)) {
            self.query = StatusQuery::Idle;
        }
    }

    pub(super) fn keyboard_leds(&self, state: ManagerState) -> KeyboardLedsStatus {
        if self.is_connected(state) && state == ManagerState::Ready {
            self.keyboard_leds
                .unwrap_or(KeyboardLedsStatus::Unavailable)
        } else {
            KeyboardLedsStatus::Unavailable
        }
    }

    pub(super) fn status_update(&mut self, state: ManagerState) -> StatusUpdate {
        let update = hid_update(state, self.last_failure);
        if matches!(state, ManagerState::Ready | ManagerState::WaitingForTarget) {
            self.last_failure = None;
            self.last_reason = None;
        }
        update
    }

    pub(super) fn status_reason(&self, state: ManagerState) -> Option<String> {
        if state == ManagerState::Failed {
            self.last_reason.clone()
        } else {
            None
        }
    }

    fn state_changed(&mut self, state: ManagerState) {
        if state != ManagerState::Ready {
            self.keyboard_leds = None;
        }
        if !matches!(state, ManagerState::Ready | ManagerState::WaitingForTarget) {
            self.reset_status_schedule();
        }
    }

    fn completed(&mut self, command: DeviceCommandId, now: Instant) {
        if self.opening == Some(command) {
            self.opening = None;
            self.reset_status_schedule();
        }
        if matches!(self.query, StatusQuery::Pending(pending) if pending == command) {
            self.query = StatusQuery::Scheduled(now + HID_STATUS_POLL_INTERVAL);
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
        if let Some(device) = self.reopen_after_reset.clone() {
            match *state {
                ManagerState::Closed | ManagerState::Failed => {
                    match manager.submit_device_command(DeviceCommand::Open(device)) {
                        Ok(command) => {
                            self.opening = Some(command);
                            self.reset_reopen = Some(command);
                            self.reopen_after_reset = None;
                            self.keyboard_leds = None;
                            self.reset_status_schedule();
                            *state = ManagerState::Opening;
                        }
                        Err(error) => {
                            log::warn!("Cannot reopen HID after reset: {error:?}");
                            self.reset_failed = true;
                            self.reopen_after_reset = None;
                            *state = ManagerState::Failed;
                        }
                    }
                }
                ManagerState::Stopping | ManagerState::Stopped => {
                    self.reopen_after_reset = None;
                }
                _ => {}
            }
            return None;
        }
        self.state_changed(*state);
        if !self.is_connected(*state) {
            return None;
        }
        if matches!(self.query, StatusQuery::Idle) {
            self.query = StatusQuery::Scheduled(now + HID_STATUS_POLL_INTERVAL);
        }
        let StatusQuery::Scheduled(deadline) = self.query else {
            return None;
        };
        if now < deadline {
            return Some(deadline);
        }
        match manager.submit_device_command(DeviceCommand::QueryStatus) {
            Ok(command) => {
                self.query = StatusQuery::Pending(command);
                None
            }
            Err(DeviceCommandSubmitError::NotReady) => {
                let deadline = now + HID_STATUS_POLL_INTERVAL;
                self.query = StatusQuery::Scheduled(deadline);
                Some(deadline)
            }
            Err(error) => {
                log::warn!("Cannot submit HID status query: {error:?}");
                self.query = StatusQuery::Idle;
                *state = ManagerState::Failed;
                None
            }
        }
    }
}

pub(super) fn open(
    device: Device,
    wakeup: impl Fn() + Send + 'static,
    protocol: Option<ControllerKind>,
    baud_rate: Option<u32>,
) -> io::Result<(ThreadedHidManager, Control, Arc<AtomicBool>)> {
    if let Some(protocol) = protocol {
        log::info!("Forcing HID protocol: {protocol}");
    }
    if let Some(baud_rate) = baud_rate {
        log::info!("Forcing HID baud rate: {baud_rate}");
    }
    let win98_workaround = Arc::new(AtomicBool::new(false));
    let backend = Ch9329HidTransport::new(TRANSACTION_TIMEOUT)
        .map_err(|error| io::Error::other(format!("Cannot create HID backend: {error:?}")))?
        .with_protocol(protocol)
        .with_baud_rate(baud_rate)
        .with_win98_workaround(Arc::clone(&win98_workaround));
    let output = ThreadedOutputQueue::spawn(backend)?;
    let mut manager = ThreadedHidManager::spawn_with_wakeup(output, wakeup)?;
    log::info!("Opening HID controller: {}", device.devnode.display());
    let mut control = Control::default();
    control
        .request_open(&mut manager, device)
        .map_err(|error| io::Error::other(format!("Cannot submit HID connection: {error:?}")))?;
    Ok((manager, control, win98_workaround))
}

pub(super) fn poll(
    manager: &mut impl HidManager,
    state: &mut ManagerState,
    control: &mut Control,
    now: Instant,
) -> Option<Instant> {
    while let Some(notification) = manager.poll_notification() {
        match notification {
            ManagerNotification::StateChanged(next) => {
                if matches!(
                    next,
                    ManagerState::Opening | ManagerState::Ready | ManagerState::WaitingForTarget
                ) {
                    control.last_failure = None;
                    control.last_reason = None;
                }
                control.state_changed(next);
                if *state != next {
                    log::info!("HID controller: {state:?} -> {next:?}");
                    *state = next;
                }
            }
            ManagerNotification::DeviceCommandCompleted { command, result } => {
                if let Err(error) = &result
                    && let Some(failure) = error.failure()
                {
                    control.last_failure = Some(failure);
                    control.last_reason = error.reason();
                }
                if control.reset_reboot == Some(command) {
                    control.reset_reboot = None;
                    if result.is_err() {
                        control.reset_failed = true;
                    }
                }
                if control.reset_reopen == Some(command) {
                    control.reset_reopen = None;
                    if result.is_err() {
                        control.reset_failed = true;
                    }
                }
                if matches!(control.query, StatusQuery::Pending(pending) if pending == command)
                    && control.is_connected(*state)
                    && *state == ManagerState::Ready
                {
                    control.keyboard_leds = Some(match &result {
                        Ok(DeviceCommandResult::Status(status))
                            if status.target != ReportedTarget::NotEnumerated =>
                        {
                            status.keyboard_leds.map_or(
                                KeyboardLedsStatus::Unsupported,
                                KeyboardLedsStatus::Available,
                            )
                        }
                        _ => KeyboardLedsStatus::Unavailable,
                    });
                }
                control.completed(command, now);
                match result {
                    Ok(result) => log::debug!("HID command {command:?}: {result:?}"),
                    Err(error) => log::warn!("HID command {command:?} failed: {error:?}"),
                }
            }
            ManagerNotification::InputFailed { error } => {
                if let Some(failure) = error.failure() {
                    control.last_failure = Some(failure);
                    control.last_reason = Some(error.reason());
                }
                log::warn!("HID input failed: {error:?}");
            }
            ManagerNotification::InputRejected { event, reason } => {
                log::debug!("HID input rejected: {reason:?}; {event:?}");
            }
        }
    }
    control.update(manager, state, now)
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
    use crate::application::information::UiState;
    use crate::hardware::hid_connection::HidStatus;
    use crate::hardware::hid_error::{HidConnectionError, HidError};
    use crate::{
        hardware::hid_connection::TargetStatus as ReportedTarget,
        hid_input::InputEvent,
        hid_manager::InputSubmitError,
        hid_output_queue::{DeviceCommandFailure, DeviceCommandResult},
    };
    use std::collections::VecDeque;
    use std::io;

    #[derive(Default)]
    struct RecordingManager {
        notifications: VecDeque<ManagerNotification>,
        attempts: u64,
        reject: Option<DeviceCommandSubmitError>,
        opens: Vec<Device>,
        reboots: u64,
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
            match command {
                DeviceCommand::QueryStatus => {}
                DeviceCommand::Open(device) => self.opens.push(device),
                DeviceCommand::Reboot => self.reboots += 1,
                _ => unreachable!("Unexpected HID control command"),
            }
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

    fn start_query(state: &mut ManagerState) -> (RecordingManager, Control, Instant) {
        let now = Instant::now();
        let mut manager = RecordingManager::default();
        let mut target = Control::default();
        let due = now + HID_STATUS_POLL_INTERVAL;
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

    fn device(path: &str) -> Device {
        Device {
            subsystem: crate::device::Subsystem::Tty,
            devnode: path.into(),
            usb: Some(crate::device::UsbIdentity {
                id: crate::device::UsbId {
                    vendor_id: 0x1a86,
                    product_id: 0xfe0c,
                },
                syspath: "/sys/devices/test-host".into(),
                link_speed_kbps: None,
            }),
            name: None,
        }
    }

    #[test]
    fn reset_reboots_once_then_reopens_after_the_worker_closes_the_connection() {
        let now = Instant::now();
        let mut manager = RecordingManager::default();
        let mut control = Control::default();
        let mut state = ManagerState::Ready;
        let path = device("/dev/ttyACM20");
        control
            .reset(&mut manager, &mut state, path.clone())
            .unwrap();
        assert_eq!(manager.reboots, 1);
        assert!(manager.opens.is_empty());
        assert_eq!(state, ManagerState::Rebooting);
        assert!(!control.is_connected(state));
        assert_eq!(
            control.reset(&mut manager, &mut state, path.clone()),
            Err(DeviceCommandSubmitError::NotReady)
        );
        assert_eq!(manager.reboots, 1);

        manager
            .notifications
            .push_back(ManagerNotification::StateChanged(ManagerState::Closed));
        manager.complete(1, Ok(DeviceCommandResult::RebootAcknowledged));
        assert_eq!(poll(&mut manager, &mut state, &mut control, now), None);
        assert_eq!(manager.opens, vec![path.clone()]);
        assert_eq!(state, ManagerState::Opening);
        assert!(!control.is_connected(state));
        assert!(!control.needs_recovery(state));
        assert!(!control.take_reset_failure());

        manager
            .notifications
            .push_back(ManagerNotification::StateChanged(ManagerState::Failed));
        manager.complete(2, Err(DeviceCommandFailure::Cancelled));
        assert_eq!(poll(&mut manager, &mut state, &mut control, now), None);
        assert_eq!(state, ManagerState::Failed);
        assert!(!control.is_connected(state));
        assert!(control.needs_recovery(state));
        assert!(control.take_reset_failure());
    }

    #[test]
    fn reset_reboot_failure_is_reported_but_still_attempts_a_fresh_open() {
        let now = Instant::now();
        let mut manager = RecordingManager::default();
        let mut control = Control::default();
        let mut state = ManagerState::Ready;
        let path = device("/dev/ttyACM22");
        control
            .reset(&mut manager, &mut state, path.clone())
            .unwrap();
        manager
            .notifications
            .push_back(ManagerNotification::StateChanged(ManagerState::Failed));
        manager.complete(1, Err(DeviceCommandFailure::Cancelled));
        assert_eq!(poll(&mut manager, &mut state, &mut control, now), None);
        assert_eq!(manager.opens, vec![path]);
        assert_eq!(state, ManagerState::Opening);
        assert!(control.take_reset_failure());
    }

    #[test]
    fn reset_is_rejected_when_the_controller_is_not_connected() {
        let mut manager = RecordingManager::default();
        let mut control = Control::default();
        for state in [
            ManagerState::Closed,
            ManagerState::Opening,
            ManagerState::Failed,
        ] {
            let mut state = state;
            assert_eq!(
                control.reset(&mut manager, &mut state, device("/dev/ttyACM21")),
                Err(DeviceCommandSubmitError::NotReady)
            );
            assert_eq!(manager.reboots, 0);
            assert_eq!(manager.opens, Vec::new());
        }
    }

    #[test]
    fn failed_opens_allow_fresh_paths_but_in_flight_attempts_do_not_repeat() {
        let now = Instant::now();
        let mut manager = RecordingManager::default();
        let mut control = Control::default();
        let mut state = ManagerState::Failed;
        for path in ["/dev/ttyACM17", "/dev/ttyACM29"] {
            assert!(control.needs_recovery(state));
            control
                .reopen(&mut manager, &mut state, device(path))
                .unwrap();
            let command = manager.attempts;
            assert_eq!(manager.opens.last(), Some(&device(path)));
            assert_eq!(state, ManagerState::Opening);
            assert!(!control.needs_recovery(state));
            // Failed is published before the owner completes failed-open cleanup.
            manager
                .notifications
                .push_back(ManagerNotification::StateChanged(ManagerState::Failed));
            manager.complete(99, Ok(DeviceCommandResult::Opened));
            assert_eq!(poll(&mut manager, &mut state, &mut control, now), None);
            assert!(!control.needs_recovery(state));
            assert_eq!(
                control.reopen(&mut manager, &mut state, device(path)),
                Err(DeviceCommandSubmitError::NotReady)
            );
            assert_eq!(manager.attempts, command);
            manager.complete(command, Err(DeviceCommandFailure::Cancelled));
            assert_eq!(poll(&mut manager, &mut state, &mut control, now), None);
            assert!(control.needs_recovery(state));
        }
        assert_eq!(
            manager.opens,
            vec![device("/dev/ttyACM17"), device("/dev/ttyACM29")]
        );
    }

    #[test]
    fn startup_open_finishes_before_status_polling_and_absent_target_is_not_host_failure() {
        let now = Instant::now();
        let mut manager = RecordingManager::default();
        let mut control = Control::default();
        let mut state = ManagerState::Closed;
        assert!(!control.needs_recovery(state));
        control
            .request_open(&mut manager, device("/dev/ttyACM8"))
            .unwrap();
        for next in [
            ManagerState::Opening,
            ManagerState::Ready,
            ManagerState::WaitingForTarget,
        ] {
            manager
                .notifications
                .push_back(ManagerNotification::StateChanged(next));
            assert_eq!(poll(&mut manager, &mut state, &mut control, now), None);
            assert!(!control.needs_recovery(state));
            assert!(!control.is_connected(state));
            assert_eq!(manager.attempts, 1);
        }
        manager.complete(1, Ok(DeviceCommandResult::Opened));
        assert_eq!(
            poll(&mut manager, &mut state, &mut control, now),
            Some(now + HID_STATUS_POLL_INTERVAL)
        );
        assert!(control.is_connected(state));
        assert!(!control.needs_recovery(state));
        assert_eq!(
            indicators(state),
            (HostStatus::Connected, TargetStatus::Unavailable)
        );
        for mut state in [
            ManagerState::Closed,
            ManagerState::Closing,
            ManagerState::Stopping,
            ManagerState::Stopped,
        ] {
            assert_eq!(poll(&mut manager, &mut state, &mut control, now), None);
            assert!(!control.needs_recovery(state)); // Intentional close is not a reconnect request.
        }
    }

    #[test]
    fn old_query_completion_cannot_finish_a_reopen_or_advance_its_poll_timer() {
        let mut state = ManagerState::Ready;
        let (mut manager, mut control, due) = start_query(&mut state);
        manager
            .notifications
            .push_back(ManagerNotification::StateChanged(ManagerState::Failed));
        poll(&mut manager, &mut state, &mut control, due);
        control
            .reopen(&mut manager, &mut state, device("/dev/ttyACM12"))
            .unwrap();
        assert_eq!(manager.attempts, 2);
        manager.complete(1, Err(DeviceCommandFailure::Cancelled));
        let later = due + HID_STATUS_POLL_INTERVAL * 10;
        assert_eq!(poll(&mut manager, &mut state, &mut control, later), None);
        assert!(!control.needs_recovery(ManagerState::Failed));
        assert_eq!(manager.attempts, 2);
        manager
            .notifications
            .push_back(ManagerNotification::StateChanged(ManagerState::Ready));
        manager.complete(2, Ok(DeviceCommandResult::Opened));
        let next = later + HID_STATUS_POLL_INTERVAL;
        assert_eq!(
            poll(&mut manager, &mut state, &mut control, later),
            Some(next)
        );
        assert!(control.is_connected(state));
        assert_eq!(poll(&mut manager, &mut state, &mut control, next), None);
        assert_eq!(manager.attempts, 3);
    }

    #[test]
    fn failed_reopen_submission_does_not_leave_a_pending_attempt() {
        let mut manager = RecordingManager {
            reject: Some(DeviceCommandSubmitError::NotReady),
            ..RecordingManager::default()
        };
        let mut control = Control::default();
        let mut state = ManagerState::Failed;
        assert_eq!(
            control.reopen(&mut manager, &mut state, device("/dev/ttyACM9")),
            Err(DeviceCommandSubmitError::NotReady)
        );
        assert_eq!(state, ManagerState::Failed);
        assert!(control.needs_recovery(state));
        control
            .reopen(&mut manager, &mut state, device("/dev/ttyACM9"))
            .unwrap();
        assert_eq!(state, ManagerState::Opening);
        assert!(!control.needs_recovery(state));
    }

    #[test]
    fn queries_wait_for_completion_and_ignore_unrelated_command_results() {
        let mut state = ManagerState::WaitingForTarget;
        let (mut manager, mut target, due) = start_query(&mut state);
        let later = due + HID_STATUS_POLL_INTERVAL * 10;
        assert_eq!(poll(&mut manager, &mut state, &mut target, later), None);
        manager.complete(99, Ok(DeviceCommandResult::Opened));
        assert_eq!(poll(&mut manager, &mut state, &mut target, later), None);
        assert_eq!(manager.attempts, 1);
        manager.complete(
            1,
            Ok(DeviceCommandResult::Status(HidStatus {
                target: ReportedTarget::NotEnumerated,
                keyboard_leds: None,
            })),
        );
        let next = later + HID_STATUS_POLL_INTERVAL;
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
            manager.complete(
                id,
                Ok(DeviceCommandResult::Status(HidStatus {
                    target: result,
                    keyboard_leds: None,
                })),
            );
            let completed = due + HID_STATUS_POLL_INTERVAL * (id as u32 - 1);
            let next = completed + HID_STATUS_POLL_INTERVAL;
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
        let mut target = Control::default();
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
            Some(now + HID_STATUS_POLL_INTERVAL)
        );
        manager
            .notifications
            .push_back(ManagerNotification::StateChanged(ManagerState::Failed));
        assert_eq!(poll(&mut manager, &mut state, &mut target, now), None);
        let later = now + HID_STATUS_POLL_INTERVAL * 10;
        manager
            .notifications
            .push_back(ManagerNotification::StateChanged(ManagerState::Ready));
        assert_eq!(
            poll(&mut manager, &mut state, &mut target, later),
            Some(later + HID_STATUS_POLL_INTERVAL)
        );
        assert_eq!(manager.attempts, 0);
        // A failure and recovery drained together must also discard the old deadline.
        let recovered = later + HID_STATUS_POLL_INTERVAL * 10;
        for next in [ManagerState::Failed, ManagerState::Ready] {
            manager
                .notifications
                .push_back(ManagerNotification::StateChanged(next));
        }
        assert_eq!(
            poll(&mut manager, &mut state, &mut target, recovered),
            Some(recovered + HID_STATUS_POLL_INTERVAL)
        );
        assert_eq!(manager.attempts, 0);
    }

    #[test]
    fn state_changes_do_not_lose_an_outstanding_query_identity() {
        let mut state = ManagerState::Ready;
        let (mut manager, mut target, due) = start_query(&mut state);
        let later = due + HID_STATUS_POLL_INTERVAL * 10;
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
            Some(later + HID_STATUS_POLL_INTERVAL)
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
            let mut target = Control::default();
            let mut state = ManagerState::Ready;
            let due = now + HID_STATUS_POLL_INTERVAL;
            assert_eq!(poll(&mut manager, &mut state, &mut target, now), Some(due));
            let deadline = poll(&mut manager, &mut state, &mut target, due);
            assert_eq!(manager.attempts, 1);
            if error == DeviceCommandSubmitError::NotReady {
                assert_eq!(deadline, Some(due + HID_STATUS_POLL_INTERVAL));
                assert_eq!(poll(&mut manager, &mut state, &mut target, due), deadline);
            } else {
                assert_eq!(deadline, None);
                assert_eq!(state, ManagerState::Failed);
                assert_eq!(
                    poll(
                        &mut manager,
                        &mut state,
                        &mut target,
                        due + HID_STATUS_POLL_INTERVAL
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

    #[test]
    fn disabled_runtime_is_an_input_sink_without_device_commands() {
        let mut runtime = RuntimeHid::Disabled;
        assert!(
            runtime
                .submit_input(InputEvent::RelativeMotion(
                    crate::hid_input::RelativeMotion { dx: 1.0, dy: 0.0 }
                ))
                .is_ok()
        );
        assert!(runtime.release_all().is_ok());
        assert!(runtime.set_key_delay_enabled(true).is_ok());
        assert_eq!(
            runtime.submit_device_command(DeviceCommand::QueryStatus),
            Err(DeviceCommandSubmitError::NotReady)
        );
        assert!(runtime.poll_notification().is_none());
        runtime.request_shutdown();
    }

    #[test]
    fn keyboard_leds_require_current_query_and_are_invalidated_on_connection_loss() {
        use crate::hardware::hid_connection::KeyboardLeds;
        let leds = KeyboardLeds {
            num_lock: true,
            caps_lock: false,
            scroll_lock: true,
        };
        let result = DeviceCommandResult::Status(HidStatus {
            target: ReportedTarget::Enumerated,
            keyboard_leds: Some(leds),
        });
        let mut state = ManagerState::Ready;
        let (mut manager, mut control, due) = start_query(&mut state);
        assert_eq!(
            control.keyboard_leds(state),
            KeyboardLedsStatus::Unavailable
        );
        manager.complete(99, Ok(result));
        poll(&mut manager, &mut state, &mut control, due);
        assert_eq!(
            control.keyboard_leds(state),
            KeyboardLedsStatus::Unavailable
        );
        manager.complete(1, Ok(result));
        poll(&mut manager, &mut state, &mut control, due);
        assert_eq!(
            control.keyboard_leds(state),
            KeyboardLedsStatus::Available(leds)
        );
        assert_eq!(manager.attempts, 1); // LEDs share the existing target query.
        for next in [ManagerState::Failed, ManagerState::Ready] {
            manager
                .notifications
                .push_back(ManagerNotification::StateChanged(next));
        }
        poll(&mut manager, &mut state, &mut control, due);
        assert_eq!(
            control.keyboard_leds(state),
            KeyboardLedsStatus::Unavailable
        );
    }

    #[test]
    fn missing_led_support_absent_target_and_failed_queries_have_distinct_presentation() {
        use crate::hardware::hid_error::HidError;
        for (result, expected) in [
            (
                Ok(DeviceCommandResult::Status(HidStatus {
                    target: ReportedTarget::Enumerated,
                    keyboard_leds: None,
                })),
                KeyboardLedsStatus::Unsupported,
            ),
            (
                Ok(DeviceCommandResult::Status(HidStatus {
                    target: ReportedTarget::NotEnumerated,
                    keyboard_leds: None,
                })),
                KeyboardLedsStatus::Unavailable,
            ),
            (
                Err(DeviceCommandFailure::Backend(HidError::Rejected {
                    status: 0xe3,
                })),
                KeyboardLedsStatus::Unavailable,
            ),
        ] {
            let mut state = ManagerState::Ready;
            let (mut manager, mut control, due) = start_query(&mut state);
            manager.complete(1, result);
            poll(&mut manager, &mut state, &mut control, due);
            assert_eq!(control.keyboard_leds(state), expected);
            assert_eq!(
                control.keyboard_leds(ManagerState::WaitingForTarget),
                KeyboardLedsStatus::Unavailable
            );
        }
    }

    #[test]
    fn old_status_payload_cannot_repopulate_leds_during_reopen() {
        use crate::hardware::hid_connection::KeyboardLeds;
        let mut state = ManagerState::Ready;
        let (mut manager, mut control, due) = start_query(&mut state);
        state = ManagerState::Failed;
        control
            .reopen(&mut manager, &mut state, device("/dev/ttyACM12"))
            .unwrap();
        manager.complete(
            1,
            Ok(DeviceCommandResult::Status(HidStatus {
                target: ReportedTarget::Enumerated,
                keyboard_leds: Some(KeyboardLeds {
                    num_lock: true,
                    caps_lock: true,
                    scroll_lock: true,
                }),
            })),
        );
        poll(&mut manager, &mut state, &mut control, due);
        state = ManagerState::Ready;
        manager.complete(2, Ok(DeviceCommandResult::Opened));
        poll(&mut manager, &mut state, &mut control, due);
        assert_eq!(
            control.keyboard_leds(state),
            KeyboardLedsStatus::Unavailable
        );
    }

    #[test]
    fn failed_hid_reports_permission_until_ready_clears_it() {
        let now = Instant::now();
        let mut manager = RecordingManager::default();
        let mut control = Control::default();
        let mut state = ManagerState::Opening;
        manager
            .notifications
            .push_back(ManagerNotification::InputFailed {
                error: HidError::ConnectionFailed(HidConnectionError::Io(
                    io::Error::from_raw_os_error(13),
                )),
            });
        manager
            .notifications
            .push_back(ManagerNotification::StateChanged(ManagerState::Failed));

        assert_eq!(poll(&mut manager, &mut state, &mut control, now), None);
        assert_eq!(state, ManagerState::Failed);
        assert_eq!(
            control.status_update(state),
            StatusUpdate::Settled(UiState::Problem(DeviceFailure::PermissionDenied))
        );
        assert!(
            control
                .status_reason(state)
                .is_some_and(|reason| reason.contains("Permission denied"))
        );

        manager
            .notifications
            .push_back(ManagerNotification::StateChanged(ManagerState::Ready));
        assert_eq!(
            poll(&mut manager, &mut state, &mut control, now),
            Some(now + HID_STATUS_POLL_INTERVAL)
        );
        assert_eq!(
            control.status_update(state),
            StatusUpdate::Settled(UiState::Ok)
        );
        assert_eq!(control.status_reason(state), None);
    }
}
