//! Device lifecycle on the same thread that dispatches input reports.

use super::dispatch::DispatchState;
use super::{
    CannotApply, DeviceCommand, DeviceCommandFailure, DeviceCommandId, DeviceCommandResult,
    ManagerNotification, ManagerState,
};
use crate::hardware::hid_connection::TargetStatus;
use crate::hardware::hid_device::HidDevice;
use crate::hardware::hid_error::HidError;
use crate::hid_input::{InputEvent, InputRejection};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};

pub(super) struct WorkerStatus {
    pub(super) state: ManagerState,
    // One latest diagnostic, without filling or blocking the critical result FIFO.
    pub(super) rejection: Option<(InputEvent, InputRejection)>,
    pub(super) wakeup: Option<crossbeam_channel::Sender<()>>,
}

impl WorkerStatus {
    pub(super) fn closed() -> Self {
        Self {
            state: ManagerState::Closed,
            rejection: None,
            wakeup: None,
        }
    }
    pub(super) fn wake(&self) {
        if let Some(wakeup) = &self.wakeup {
            // Full means an earlier token is still waiting; disconnected means
            // the consumer is gone. Neither case should block the hardware owner.
            let _ = wakeup.try_send(());
        }
    }
}

pub(super) fn lock_status(status: &Mutex<WorkerStatus>) -> MutexGuard<'_, WorkerStatus> {
    // Only small metadata updates happen under this lock, never backend calls.
    status
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) struct OutputWorker<T: HidDevice> {
    backend: T,
    reports: DispatchState,
    status: Arc<Mutex<WorkerStatus>>,
    notifications: SyncSender<ManagerNotification>,
    generation: Arc<AtomicU64>,
}

impl<T: HidDevice> OutputWorker<T> {
    pub(super) fn new(
        mut backend: T,
        status: Arc<Mutex<WorkerStatus>>,
        notifications: SyncSender<ManagerNotification>,
        generation: Arc<AtomicU64>,
    ) -> Self {
        // The queue always starts closed, even if the supplied owner was open.
        backend.close();
        Self {
            backend,
            reports: DispatchState::new(),
            status,
            notifications,
            generation,
        }
    }

    pub(super) fn is_current_generation(&self, generation: u64) -> bool {
        generation == self.generation.load(Ordering::Acquire)
    }

    fn state(&self) -> ManagerState {
        lock_status(&self.status).state
    }

    fn transition(&self, state: ManagerState) {
        {
            let mut status = lock_status(&self.status);
            if status.state != state
                && (matches!(
                    status.state,
                    ManagerState::Ready | ManagerState::WaitingForTarget
                ) || state == ManagerState::Ready)
            {
                // The hardware owner is the only writer. Rotate before leaving
                // a connection and after neutral initialization establishes Ready.
                // Intermediate-generation input cannot cross either boundary.
                let next = self
                    .generation
                    .load(Ordering::Relaxed)
                    .checked_add(1)
                    .expect("HID output generation exhausted");
                self.generation.store(next, Ordering::Release);
            }
            status.state = state;
        }
        self.publish(ManagerNotification::StateChanged(state));
    }

    fn connected(&self) -> bool {
        matches!(
            self.state(),
            ManagerState::Ready | ManagerState::WaitingForTarget
        )
    }

    pub(super) fn same_report(&mut self, first: InputEvent, second: InputEvent) -> bool {
        self.reports.same_report(first, second)
    }

    pub(super) fn input(&mut self, event: InputEvent) -> Result<bool, CannotApply> {
        if self.state() == ManagerState::Ready {
            return self.reports.get_output_report(event).apply(&event);
        }
        // Old queued input is discarded while closed, waiting, or failed. Since
        // Open shares the FIFO, it cannot overtake old input and replay it later.
        self.reject_input(event, InputRejection::NotReady);
        Ok(false)
    }

    pub(super) fn flush(&mut self, event: InputEvent) -> Result<(), HidError> {
        self.reports.flush(event, &mut self.backend)
    }

    pub(super) fn release_all(&mut self) -> Result<(), HidError> {
        if self.state() == ManagerState::Ready {
            self.reports.release_all(&mut self.backend)?;
        }
        Ok(())
    }

    pub(super) fn input_rejected(&self, event: InputEvent, error: CannotApply) {
        let reason = match error {
            CannotApply::InvalidPosition => InputRejection::InvalidPosition,
            CannotApply::InvalidDelta | CannotApply::IncompatibleEvent => {
                InputRejection::InvalidDelta
            }
            CannotApply::KeySlotsFull => InputRejection::KeySlotsFull,
        };
        self.reject_input(event, reason);
    }

    fn reject_input(&self, event: InputEvent, reason: InputRejection) {
        log::warn!("HID input rejected: {reason:?}; event: {event:?}");
        let mut status = lock_status(&self.status);
        status.rejection = Some((event, reason));
        status.wake();
    }

    pub(super) fn input_failed(&mut self, error: HidError) {
        self.fail_connection();
        self.publish(ManagerNotification::InputFailed { error });
    }

    fn publish(&self, notification: ManagerNotification) {
        publish(&self.notifications, &self.status, notification);
    }

    fn fail_connection(&mut self) {
        self.transition(ManagerState::Failed);
        self.reports.reset();
        self.backend.close();
    }

    pub(super) fn device_command(&mut self, id: DeviceCommandId, command: DeviceCommand) {
        let result = match command {
            DeviceCommand::Open(device) => {
                if matches!(self.state(), ManagerState::Closed | ManagerState::Failed) {
                    self.open(&device)
                } else {
                    Err(DeviceCommandFailure::Cancelled)
                }
            }
            DeviceCommand::Close => self.close(),
            DeviceCommand::Reboot => {
                if self.connected() {
                    self.reboot()
                } else {
                    Err(DeviceCommandFailure::Cancelled)
                }
            }
            DeviceCommand::QueryTargetStatus => {
                if self.connected() {
                    self.query_target()
                } else {
                    Err(DeviceCommandFailure::Cancelled)
                }
            }
        };
        // Restore the consumer's authoritative observation even when a rejected
        // command or a status query did not change the backend state.
        self.publish(ManagerNotification::StateChanged(self.state()));
        self.publish(ManagerNotification::DeviceCommandCompleted {
            command: id,
            result,
        });
    }

    fn open(
        &mut self,
        device: &crate::device::Device,
    ) -> Result<DeviceCommandResult, DeviceCommandFailure> {
        self.transition(ManagerState::Opening);
        self.reports.reset();
        self.backend.close();
        if let Err(error) = self.backend.open(device) {
            self.fail_connection();
            return Err(DeviceCommandFailure::Backend(error));
        }
        let target = match self.backend.query_target_status() {
            Ok(target) => target,
            Err(error) => {
                self.fail_connection();
                return Err(DeviceCommandFailure::Backend(error));
            }
        };
        self.establish_readiness(target)?;
        Ok(DeviceCommandResult::Opened)
    }

    fn establish_readiness(&mut self, target: TargetStatus) -> Result<(), DeviceCommandFailure> {
        if target == TargetStatus::NotEnumerated {
            self.reports.reset();
            self.transition(ManagerState::WaitingForTarget);
        } else {
            // Backends without target-status support still require neutral
            // initialization. Ready never claims independently observed delivery.
            if let Err(error) = self.reports.release_all(&mut self.backend) {
                self.fail_connection();
                return Err(DeviceCommandFailure::Neutralization(error));
            }
            self.transition(ManagerState::Ready);
        }
        Ok(())
    }

    fn close(&mut self) -> Result<DeviceCommandResult, DeviceCommandFailure> {
        let connected = self.connected();
        self.transition(ManagerState::Closing);
        let result = if connected {
            self.reports
                .release_all(&mut self.backend)
                .map_err(DeviceCommandFailure::Neutralization)
        } else {
            Ok(())
        };
        // Close must release the endpoint even when neutralization failed.
        self.backend.close();
        self.reports.reset();
        self.transition(ManagerState::Closed);
        result.map(|()| DeviceCommandResult::Closed)
    }

    fn reboot(&mut self) -> Result<DeviceCommandResult, DeviceCommandFailure> {
        self.transition(ManagerState::Rebooting);
        if let Err(error) = self.reports.release_all(&mut self.backend) {
            self.fail_connection();
            return Err(DeviceCommandFailure::Neutralization(error));
        }
        // Exactly one request. The backend owns its reboot settle delay and
        // closes its session even if acceptance cannot be acknowledged.
        let result = self.backend.reboot();
        self.backend.close();
        self.reports.reset();
        self.transition(if result.is_ok() {
            ManagerState::Closed
        } else {
            ManagerState::Failed
        });
        result
            .map(|()| DeviceCommandResult::RebootAcknowledged)
            .map_err(DeviceCommandFailure::Backend)
    }

    fn query_target(&mut self) -> Result<DeviceCommandResult, DeviceCommandFailure> {
        let was_ready = self.state() == ManagerState::Ready;
        let target = match self.backend.query_target_status() {
            Ok(target) => target,
            Err(error) => {
                if matches!(&error, HidError::ConnectionFailed(_)) {
                    self.fail_connection();
                }
                return Err(DeviceCommandFailure::Backend(error));
            }
        };
        if target == TargetStatus::NotEnumerated || !was_ready {
            self.establish_readiness(target)?;
        }
        Ok(DeviceCommandResult::TargetStatus(target))
    }

    pub(super) fn finish(mut self) {
        let connected = self.connected();
        self.transition(ManagerState::Stopping);
        if connected && let Err(error) = self.reports.release_all(&mut self.backend) {
            self.publish(ManagerNotification::InputFailed { error });
        }
        self.backend.close();
        let status = Arc::clone(&self.status);
        let notifications = self.notifications.clone();
        drop(self);
        // Stopped is published only after backend cleanup. Its explicit message
        // follows all command completions and errors in the notification FIFO.
        let rejection = {
            let mut status = lock_status(&status);
            status.state = ManagerState::Stopped;
            status.rejection.take()
        };
        // Preserve the latest unpolled rejection ahead of Stopped, so cleanup
        // remains the final notification even when the application never polls.
        if let Some((event, reason)) = rejection {
            publish(
                &notifications,
                &status,
                ManagerNotification::InputRejected { event, reason },
            );
        }
        publish(
            &notifications,
            &status,
            ManagerNotification::StateChanged(ManagerState::Stopped),
        );
    }
}

impl<T: HidDevice> Drop for OutputWorker<T> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            // An unexpected backend panic must also wake a waiting manager.
            // Notification-capacity exhaustion is already a fatal overflow.
            let _ = self
                .notifications
                .try_send(ManagerNotification::StateChanged(ManagerState::Stopped));
            let mut status = lock_status(&self.status);
            status.state = ManagerState::Stopped;
            status.wake();
        }
    }
}

fn publish(
    notifications: &SyncSender<ManagerNotification>,
    status: &Mutex<WorkerStatus>,
    notification: ManagerNotification,
) {
    match notifications.try_send(notification) {
        Ok(()) | Err(TrySendError::Disconnected(_)) => {}
        Err(TrySendError::Full(_)) => panic!("HID output notification queue is full"),
    }
    lock_status(status).wake();
}
