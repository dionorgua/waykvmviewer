//! Startup HID connection and application-side readiness.

use super::ui_status::{HostStatus, TargetStatus};
use crate::device::Device;
use crate::hardware::Ch9329HidTransport;
use crate::hid_manager::{HidManager, ThreadedHidManager};
use crate::hid_output_queue::{
    DeviceCommand, ManagerNotification, ManagerState, ThreadedOutputQueue,
};
use std::{io, time::Duration};

const TRANSACTION_TIMEOUT: Duration = Duration::from_secs(2);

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

pub(super) fn poll(manager: &mut ThreadedHidManager, state: &mut ManagerState) {
    while let Some(notification) = manager.poll_notification() {
        match notification {
            ManagerNotification::StateChanged(next) => {
                if *state != next {
                    log::info!("HID controller: {state:?} -> {next:?}");
                    *state = next;
                }
            }
            ManagerNotification::DeviceCommandCompleted { command, result } => match result {
                Ok(result) => log::debug!("HID command {command:?}: {result:?}"),
                Err(error) => log::warn!("HID command {command:?} failed: {error:?}"),
            },
            ManagerNotification::InputFailed { error } => {
                log::warn!("HID input failed: {error:?}");
            }
            ManagerNotification::InputRejected { event, reason } => {
                log::debug!("HID input rejected: {reason:?}; {event:?}");
            }
        }
    }
}

pub(super) fn indicators(state: ManagerState, focused: bool) -> (HostStatus, TargetStatus) {
    // This application currently selects only CH9329, which supports TARGET
    // status. Its Ready follows reported enumeration and neutral initialization.
    // No idle status polling. Forwarding requires readiness and keyboard focus.
    match state {
        ManagerState::Ready => (
            if focused {
                HostStatus::Connected
            } else {
                HostStatus::Muted
            },
            TargetStatus::ReportedPresent,
        ),
        ManagerState::WaitingForTarget => (HostStatus::Muted, TargetStatus::Unavailable),
        _ => (HostStatus::Unavailable, TargetStatus::Unavailable),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_initialized_connections_report_host_readiness_and_target_enumeration() {
        assert_eq!(
            indicators(ManagerState::Ready, false),
            (HostStatus::Muted, TargetStatus::ReportedPresent)
        );
        assert_eq!(
            indicators(ManagerState::WaitingForTarget, true),
            (HostStatus::Muted, TargetStatus::Unavailable)
        );
        assert_eq!(
            indicators(ManagerState::Ready, true),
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
                indicators(state, true),
                (HostStatus::Unavailable, TargetStatus::Unavailable)
            );
        }
    }
}
