//! Application-side handle and the single owner of input policy.

use super::{HidManager, InputPolicy, InputSubmitError};
use crate::hardware::hid_error::{HidConnectionError, HidError};
use crate::hid_input::{InputEvent, InputRejection};
use crate::hid_output_queue::{
    DeviceCommand, DeviceCommandFailure, DeviceCommandId, DeviceCommandSubmitError, HidOutputQueue,
    ManagerNotification, ManagerState,
};
use crossbeam_channel::{Receiver, Sender, TrySendError, at, bounded, never, select_biased};
use std::collections::BTreeMap;
use std::io;
use std::thread::{self, JoinHandle};
use std::time::Instant;

const INPUT_QUEUE_CAPACITY: usize = 4096;
// State changes, rejections, and results share one bounded notification FIFO.
const NOTIFICATION_QUEUE_CAPACITY: usize = 4096;
const OUTPUT_NOTIFICATIONS_PER_PASS: usize = 16;

#[derive(Debug)]
enum Command {
    Input(InputEvent),
    ReleaseAll,
    KeyDelayEnabled(bool),
    #[cfg(test)]
    Barrier(Sender<()>),
    Device {
        id: DeviceCommandId,
        command: DeviceCommand,
    },
}

/// Nonblocking application handle. The manager thread owns policy and the output
/// handle; the separate output worker remains the sole hardware owner.
///
/// Supply a freshly spawned output queue with no outstanding device command.
/// Shutdown drains accepted manager commands, discards remaining delayed keys,
/// and asks the output worker to drain/neutralize/close. Drop joins the manager
/// and may wait for hardware cleanup; keep Drop off the input thread, or wait
/// for Stopped first. All queue-full conditions panic for now.
pub struct ThreadedHidManager {
    sender: Option<Sender<Command>>,
    notifications: Receiver<ManagerNotification>,
    next_device_command: u64,
    worker: Option<JoinHandle<()>>,
}

impl ThreadedHidManager {
    pub fn spawn<Q: HidOutputQueue + Send + 'static>(output: Q) -> io::Result<Self> {
        Self::spawn_with_capacity(output, INPUT_QUEUE_CAPACITY)
    }

    /// Wake application control after publishing a notification, including the
    /// terminal Stopped notification after output-owner cleanup. Register before
    /// the worker starts so no notification can race wakeup registration.
    /// The callback must only signal a bounded wakeup; it must not block or panic.
    pub fn spawn_with_wakeup<Q: HidOutputQueue + Send + 'static>(
        output: Q,
        wakeup: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        Self::spawn_with_options(output, INPUT_QUEUE_CAPACITY, Some(Box::new(wakeup)))
    }

    fn spawn_with_capacity<Q: HidOutputQueue + Send + 'static>(
        output: Q,
        capacity: usize,
    ) -> io::Result<Self> {
        Self::spawn_with_options(output, capacity, None)
    }

    fn spawn_with_options<Q: HidOutputQueue + Send + 'static>(
        mut output: Q,
        capacity: usize,
        application_wakeup: Option<Box<dyn Fn() + Send>>,
    ) -> io::Result<Self> {
        let (sender, receiver) = bounded(capacity);
        let (notifications, results) = bounded(NOTIFICATION_QUEUE_CAPACITY);
        let (wakeup, output_changed) = bounded(1);
        output.set_notification_wakeup(wakeup);
        let worker = thread::Builder::new()
            .name("hid-manager".into())
            .spawn(move || {
                ManagerWorker {
                    output,
                    policy: InputPolicy::new(),
                    notifications,
                    wakeup: application_wakeup,
                    state: ManagerState::Closed,
                    pending_devices: BTreeMap::new(),
                    shutting_down: false,
                    output_stopped: false,
                }
                .run(receiver, output_changed);
            })?;
        Ok(Self {
            sender: Some(sender),
            notifications: results,
            next_device_command: 1,
            worker: Some(worker),
        })
    }

    fn enqueue(&self, command: Command) -> Result<(), InputSubmitError> {
        let sender = self.sender.as_ref().ok_or(InputSubmitError::Stopping)?;
        match sender.try_send(command) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => panic!("HID manager input queue is full"),
            Err(TrySendError::Disconnected(_)) => Err(InputSubmitError::ManagerUnavailable),
        }
    }
}

impl HidManager for ThreadedHidManager {
    fn submit_input(&mut self, event: InputEvent) -> Result<(), InputSubmitError> {
        self.enqueue(Command::Input(event))
    }
    fn release_all(&mut self) -> Result<(), InputSubmitError> {
        self.enqueue(Command::ReleaseAll)
    }
    fn set_key_delay_enabled(&mut self, enabled: bool) -> Result<(), InputSubmitError> {
        self.enqueue(Command::KeyDelayEnabled(enabled))
    }
    fn submit_device_command(
        &mut self,
        command: DeviceCommand,
    ) -> Result<DeviceCommandId, DeviceCommandSubmitError> {
        let id = DeviceCommandId(self.next_device_command);
        let next = self
            .next_device_command
            .checked_add(1)
            .ok_or(DeviceCommandSubmitError::WorkerUnavailable)?;
        self.enqueue(Command::Device { id, command })
            .map_err(|error| match error {
                InputSubmitError::Stopping => DeviceCommandSubmitError::Stopping,
                InputSubmitError::ManagerUnavailable => DeviceCommandSubmitError::WorkerUnavailable,
            })?;
        self.next_device_command = next;
        Ok(id)
    }
    fn poll_notification(&mut self) -> Option<ManagerNotification> {
        self.notifications.try_recv().ok()
    }
    fn request_shutdown(&mut self) {
        // Disconnecting wakes select even with no key deadline or output activity.
        self.sender.take();
    }
}

impl Drop for ThreadedHidManager {
    fn drop(&mut self) {
        self.request_shutdown();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            log::error!("HID manager thread panicked");
        }
    }
}

struct ManagerWorker<Q: HidOutputQueue> {
    output: Q,
    state: ManagerState,
    policy: InputPolicy,
    notifications: Sender<ManagerNotification>,
    wakeup: Option<Box<dyn Fn() + Send>>,
    // Application acceptance IDs need not equal the output queue's local IDs.
    pending_devices: BTreeMap<u64, DeviceCommandId>,
    shutting_down: bool,
    output_stopped: bool,
}

impl<Q: HidOutputQueue> ManagerWorker<Q> {
    fn run(mut self, commands: Receiver<Command>, output_changed: Receiver<()>) {
        loop {
            let more_output = self.process_output_notifications();
            if self.output_stopped {
                break;
            }
            // Check every pass, not just the timer arm: output wakeups must not
            // starve expiry. Only this thread can change the policy deadline.
            if !self.shutting_down
                && self
                    .policy
                    .flush_due(Instant::now(), &mut self.output)
                    .is_err()
            {
                self.connection_lost();
            }
            if more_output {
                continue;
            }
            let timer = self.policy.next_deadline().map(at).unwrap_or_else(never);
            let application = if self.shutting_down {
                never()
            } else {
                commands.clone()
            };
            select_biased! {
                recv(output_changed) -> changed => {
                    if changed.is_err() {
                        self.publish(ManagerNotification::InputFailed {
                            error: HidError::ConnectionFailed(HidConnectionError::Disconnected),
                        });
                        break;
                    }
                }
                recv(timer) -> _ => {} // Expiry is checked at the top of the loop.
                recv(application) -> command => match command {
                    Ok(command) => self.handle_command(command),
                    Err(_) => self.begin_shutdown(),
                }
            }
        }
        self.finish(commands);
    }

    fn process_output_notifications(&mut self) -> bool {
        for _ in 0..OUTPUT_NOTIFICATIONS_PER_PASS {
            let Some(notification) = self.output.poll_notification() else {
                return false;
            };
            match notification {
                ManagerNotification::StateChanged(ManagerState::Stopped) => {
                    self.output_stopped = true;
                    self.policy.connection_lost();
                }
                ManagerNotification::StateChanged(state) => {
                    if state != ManagerState::Ready {
                        self.policy.connection_lost();
                    }
                    if !self.shutting_down {
                        self.set_state(state);
                    }
                }
                ManagerNotification::InputFailed { error } => {
                    self.connection_lost();
                    self.publish(ManagerNotification::InputFailed { error });
                }
                ManagerNotification::InputRejected { event, reason } => self.reject(event, reason),
                ManagerNotification::DeviceCommandCompleted { command, result } => {
                    if let Some(application) = self.pending_devices.remove(&command.0) {
                        self.publish(ManagerNotification::DeviceCommandCompleted {
                            command: application,
                            result,
                        });
                    } else {
                        log::warn!("Unexpected output command completion: {command:?}");
                    }
                }
            }
        }
        true
    }

    fn handle_command(&mut self, command: Command) {
        match command {
            Command::Input(event) => {
                if self.state != ManagerState::Ready {
                    self.reject(event, InputRejection::NotReady);
                    return;
                }
                if self
                    .policy
                    .submit_input(event, Instant::now(), &mut self.output)
                    .is_err()
                {
                    self.connection_lost();
                    self.reject(event, InputRejection::NotReady);
                }
            }
            Command::ReleaseAll => {
                if self.policy.release_all(&mut self.output).is_err() {
                    self.connection_lost();
                }
            }
            Command::KeyDelayEnabled(enabled) => {
                if self
                    .policy
                    .set_key_delay_enabled(enabled, &mut self.output)
                    .is_err()
                {
                    self.connection_lost();
                }
            }
            #[cfg(test)]
            Command::Barrier(done) => {
                let _ = done.try_send(());
            }
            Command::Device { id, command } => {
                let clears_policy = !matches!(&command, DeviceCommand::QueryStatus);
                match self.output.submit_device_command(command) {
                    Ok(backend) => {
                        if clears_policy {
                            self.policy.connection_lost();
                        }
                        self.pending_devices.insert(backend.0, id);
                    }
                    Err(error) => self.publish(ManagerNotification::DeviceCommandCompleted {
                        command: id,
                        result: Err(DeviceCommandFailure::Submission(error)),
                    }),
                }
            }
        }
    }

    fn connection_lost(&mut self) {
        self.policy.connection_lost();
        if !self.shutting_down {
            self.set_state(ManagerState::Failed);
        }
    }
    fn reject(&self, event: InputEvent, reason: InputRejection) {
        self.publish(ManagerNotification::InputRejected { event, reason });
    }
    fn set_state(&mut self, state: ManagerState) {
        if self.state != state {
            self.state = state;
            self.publish(ManagerNotification::StateChanged(state));
        }
    }
    fn publish(&self, notification: ManagerNotification) {
        publish(&self.notifications, self.wakeup.as_deref(), notification);
    }
    fn begin_shutdown(&mut self) {
        self.shutting_down = true;
        self.policy.connection_lost();
        self.set_state(ManagerState::Stopping);
        // Output shutdown already neutralizes. Do not enqueue duplicate releases.
        self.output.request_shutdown();
    }
    fn finish(mut self, commands: Receiver<Command>) {
        self.set_state(ManagerState::Stopping);
        self.policy.connection_lost();
        for (_, application) in std::mem::take(&mut self.pending_devices) {
            self.publish(ManagerNotification::DeviceCommandCompleted {
                command: application,
                result: Err(DeviceCommandFailure::Backend(HidError::ConnectionFailed(
                    HidConnectionError::Disconnected,
                ))),
            });
        }
        // Bound discarding to this snapshot: input producers may still be active
        // after an unexpected output stop, and must not delay terminal cleanup.
        let queued = commands.len();
        for command in commands.try_iter().take(queued) {
            if let Command::Device { id, .. } = command {
                self.publish(ManagerNotification::DeviceCommandCompleted {
                    command: id,
                    result: Err(DeviceCommandFailure::Cancelled),
                });
            }
        }
        // Disconnect application submissions before publishing terminal cleanup.
        drop(commands);
        self.output.request_shutdown();
        let notifications = self.notifications.clone();
        let wakeup = self.wakeup.take();
        drop(self); // Joins/drops the output owner before publishing manager Stopped.
        publish(
            &notifications,
            wakeup.as_deref(),
            ManagerNotification::StateChanged(ManagerState::Stopped),
        );
    }
}

fn publish(
    sender: &Sender<ManagerNotification>,
    wakeup: Option<&(dyn Fn() + Send)>,
    notification: ManagerNotification,
) {
    match sender.try_send(notification) {
        Ok(()) => {
            if let Some(wakeup) = wakeup {
                wakeup();
            }
        }
        Err(TrySendError::Disconnected(_)) => {}
        Err(TrySendError::Full(_)) => panic!("HID manager notification queue is full"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{Device, Subsystem, UsbId, UsbIdentity};
    use crate::hardware::hid_connection::HidStatus;
    use crate::hardware::hid_connection::TargetStatus;
    use crate::hid_input::{AbsolutePosition, ButtonState, MouseButton};
    use crate::hid_key::HidKey;
    use crate::hid_output_queue::DeviceCommandResult;
    use std::collections::VecDeque;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum DeviceOperation {
        Open,
        Close,
        Reboot,
        Query,
    }
    #[derive(Debug, PartialEq)]
    enum Observed {
        Input(InputEvent),
        ReleaseAll,
        Device(DeviceCommandId, DeviceOperation),
        Shutdown,
        Dropped,
        Polling,
    }
    struct FakeState {
        notifications: VecDeque<ManagerNotification>,
        wakeup: Option<Sender<()>>,
        submission_error: Option<DeviceCommandSubmitError>,
        input_fails: bool,
        auto_stop: bool,
        stopped: bool,
        poll_gate: Option<Receiver<()>>,
    }
    #[derive(Clone)]
    struct Control(Arc<Mutex<FakeState>>);
    impl Control {
        fn emit(&self, notifications: impl IntoIterator<Item = ManagerNotification>) {
            let mut state = self.0.lock().unwrap();
            state.notifications.extend(notifications);
            if let Some(wakeup) = &state.wakeup {
                let _ = wakeup.try_send(());
            }
        }
        fn complete(
            &self,
            id: DeviceCommandId,
            state: ManagerState,
            result: Result<DeviceCommandResult, DeviceCommandFailure>,
        ) {
            self.emit([
                ManagerNotification::StateChanged(state),
                ManagerNotification::DeviceCommandCompleted {
                    command: id,
                    result,
                },
            ]);
        }
    }
    struct FakeOutput {
        control: Control,
        observed: Sender<Observed>,
        next_id: u64,
    }
    impl HidOutputQueue for FakeOutput {
        fn set_notification_wakeup(&mut self, wakeup: Sender<()>) {
            let _ = wakeup.try_send(());
            self.control.0.lock().unwrap().wakeup = Some(wakeup);
        }
        fn submit_output(
            &mut self,
            event: InputEvent,
        ) -> Result<(), crate::hid_output_queue::OutputUnavailable> {
            if self.control.0.lock().unwrap().input_fails {
                return Err(crate::hid_output_queue::OutputUnavailable);
            }
            self.observed.send(Observed::Input(event)).unwrap();
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), crate::hid_output_queue::OutputUnavailable> {
            self.observed.send(Observed::ReleaseAll).unwrap();
            Ok(())
        }
        fn submit_device_command(
            &mut self,
            command: DeviceCommand,
        ) -> Result<DeviceCommandId, DeviceCommandSubmitError> {
            if let Some(error) = self.control.0.lock().unwrap().submission_error.take() {
                return Err(error);
            }
            let operation = match command {
                DeviceCommand::Open(_) => DeviceOperation::Open,
                DeviceCommand::Close => DeviceOperation::Close,
                DeviceCommand::Reboot => DeviceOperation::Reboot,
                DeviceCommand::QueryStatus => DeviceOperation::Query,
            };
            let id = DeviceCommandId(self.next_id);
            self.next_id += 1;
            self.observed.send(Observed::Device(id, operation)).unwrap();
            Ok(id)
        }
        fn poll_notification(&mut self) -> Option<ManagerNotification> {
            let gate = self.control.0.lock().unwrap().poll_gate.take();
            if let Some(gate) = gate {
                self.observed.send(Observed::Polling).unwrap();
                gate.recv_timeout(TEST_TIMEOUT).unwrap();
            }
            self.control.0.lock().unwrap().notifications.pop_front()
        }
        fn request_shutdown(&mut self) {
            let auto_stop = {
                let mut state = self.control.0.lock().unwrap();
                if state.stopped {
                    return;
                }
                state.stopped = true;
                state.auto_stop
            };
            self.observed.send(Observed::Shutdown).unwrap();
            if auto_stop {
                self.control.emit([
                    ManagerNotification::StateChanged(ManagerState::Stopping),
                    ManagerNotification::StateChanged(ManagerState::Stopped),
                ]);
            }
        }
    }
    impl Drop for FakeOutput {
        fn drop(&mut self) {
            let _ = self.observed.try_send(Observed::Dropped);
        }
    }
    fn fixture() -> (FakeOutput, Control, Receiver<Observed>) {
        let (sender, observed) = bounded(128);
        let control = Control(Arc::new(Mutex::new(FakeState {
            notifications: VecDeque::from([ManagerNotification::StateChanged(
                ManagerState::Closed,
            )]),
            wakeup: None,
            submission_error: None,
            input_fails: false,
            auto_stop: true,
            stopped: false,
            poll_gate: None,
        })));
        (
            FakeOutput {
                control: control.clone(),
                observed: sender,
                next_id: 100,
            },
            control,
            observed,
        )
    }
    fn device() -> Device {
        Device {
            subsystem: Subsystem::Tty,
            devnode: "/test/tty".into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x1a86,
                    product_id: 0xfe0c,
                },
                syspath: "/test/usb".into(),
                link_speed_kbps: None,
            }),
            name: None,
        }
    }
    fn key(key: HidKey, state: ButtonState) -> InputEvent {
        InputEvent::Key { key, state }
    }
    fn motion() -> InputEvent {
        InputEvent::AbsoluteMotion(AbsolutePosition { x: 0.5, y: 0.25 })
    }
    fn observe(receiver: &Receiver<Observed>) -> Observed {
        receiver.recv_timeout(TEST_TIMEOUT).unwrap()
    }
    fn notice(manager: &mut ThreadedHidManager) -> ManagerNotification {
        crate::hid_output_queue::tests::next_result(|| {
            manager.notifications.recv_timeout(TEST_TIMEOUT).unwrap()
        })
    }

    fn assert_enumerated_status(notification: ManagerNotification, id: DeviceCommandId) {
        let ManagerNotification::DeviceCommandCompleted { command, result } = notification else {
            panic!("Expected status completion, got {notification:?}");
        };
        assert_eq!(command, id);
        assert_eq!(
            result.unwrap(),
            DeviceCommandResult::Status(HidStatus {
                target: TargetStatus::Enumerated,
                keyboard_leds: None,
            })
        );
    }

    fn barrier(manager: &ThreadedHidManager) {
        let (done, completed) = bounded(1);
        manager.enqueue(Command::Barrier(done)).unwrap();
        completed.recv_timeout(TEST_TIMEOUT).unwrap();
    }
    fn open(manager: &mut ThreadedHidManager, control: &Control, observed: &Receiver<Observed>) {
        let id = manager
            .submit_device_command(DeviceCommand::Open(device()))
            .unwrap();
        let Observed::Device(backend, DeviceOperation::Open) = observe(observed) else {
            panic!("Expected Open");
        };
        assert_ne!(id, backend);
        control.complete(
            backend,
            ManagerState::Ready,
            Ok(DeviceCommandResult::Opened),
        );
        assert!(
            matches!(notice(manager), ManagerNotification::DeviceCommandCompleted {
            command, result: Ok(DeviceCommandResult::Opened),
        } if command == id)
        );
    }
    fn ready() -> (ThreadedHidManager, Control, Receiver<Observed>) {
        let (output, control, observed) = fixture();
        let mut manager = ThreadedHidManager::spawn(output).unwrap();
        open(&mut manager, &control, &observed);
        (manager, control, observed)
    }
    fn shutdown(manager: &mut ThreadedHidManager, observed: &Receiver<Observed>) {
        manager.request_shutdown();
        assert_eq!(observe(observed), Observed::Shutdown);
        assert_eq!(observe(observed), Observed::Dropped);
        loop {
            match notice(manager) {
                ManagerNotification::InputRejected { .. } => {}
                ManagerNotification::StateChanged(ManagerState::Stopped) => break,
                other => panic!("Unexpected shutdown result: {other:?}"),
            }
        }
        assert!(manager.poll_notification().is_none());
    }

    #[test]
    fn device_readiness_is_validated_at_execution_without_application_polling() {
        let (mut manager, control, observed) = ready();
        control.emit([ManagerNotification::StateChanged(ManagerState::Failed)]);
        barrier(&manager);
        // The application has not collected Failed, but can still enqueue a query.
        let id = manager
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        let Observed::Device(backend, DeviceOperation::Query) = observe(&observed) else {
            panic!("Expected query");
        };
        control.complete(
            backend,
            ManagerState::Failed,
            Err(DeviceCommandFailure::Cancelled),
        );
        assert!(
            matches!(notice(&mut manager), ManagerNotification::DeviceCommandCompleted {
            command, result: Err(DeviceCommandFailure::Cancelled),
        } if command == id)
        );
        assert!(observed.try_recv().is_err());
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn state_changes_and_rejections_are_retained_in_notification_order() {
        let (mut manager, control, observed) = ready();
        control.emit([
            ManagerNotification::StateChanged(ManagerState::Failed),
            ManagerNotification::InputRejected {
                event: motion(),
                reason: InputRejection::InvalidPosition,
            },
            ManagerNotification::InputRejected {
                event: key(HidKey::A, ButtonState::Pressed),
                reason: InputRejection::NotReady,
            },
            ManagerNotification::StateChanged(ManagerState::Closed),
        ]);
        barrier(&manager);
        assert!(matches!(
            manager.poll_notification(),
            Some(ManagerNotification::StateChanged(ManagerState::Failed))
        ));
        assert!(
            matches!(manager.poll_notification(), Some(ManagerNotification::InputRejected { event, reason: InputRejection::InvalidPosition }) if event == motion())
        );
        assert!(matches!(
            manager.poll_notification(),
            Some(ManagerNotification::InputRejected {
                reason: InputRejection::NotReady,
                ..
            })
        ));
        assert!(matches!(
            manager.poll_notification(),
            Some(ManagerNotification::StateChanged(ManagerState::Closed))
        ));
        assert!(manager.poll_notification().is_none());
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn input_release_and_delay_setting_are_processed_in_fifo_order_without_hardware_waits() {
        let (mut manager, _, observed) = ready();
        manager
            .submit_input(key(HidKey::LeftMeta, ButtonState::Pressed))
            .unwrap();
        manager.submit_input(motion()).unwrap();
        assert_eq!(observe(&observed), Observed::Input(motion()));
        manager.release_all().unwrap();
        assert_eq!(observe(&observed), Observed::ReleaseAll);
        manager.set_key_delay_enabled(false).unwrap();
        manager
            .submit_input(key(HidKey::LeftMeta, ButtonState::Pressed))
            .unwrap();
        assert_eq!(
            observe(&observed),
            Observed::Input(key(HidKey::LeftMeta, ButtonState::Pressed))
        );
        let button = InputEvent::RelativeButton {
            button: MouseButton::Left,
            state: ButtonState::Pressed,
        };
        manager.submit_input(button).unwrap();
        assert_eq!(observe(&observed), Observed::Input(button));
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn closed_manager_rejects_input_and_open_starts_without_older_delayed_keys() {
        let (output, control, observed) = fixture();
        let mut manager = ThreadedHidManager::spawn(output).unwrap();
        manager
            .submit_input(key(HidKey::LeftCtrl, ButtonState::Pressed))
            .unwrap();
        manager.submit_input(motion()).unwrap();
        barrier(&manager);
        for event in [key(HidKey::LeftCtrl, ButtonState::Pressed), motion()] {
            assert!(matches!(notice(&mut manager),
                ManagerNotification::InputRejected { event: rejected, reason: InputRejection::NotReady }
                if rejected == event));
        }
        assert!(observed.try_recv().is_err());
        open(&mut manager, &control, &observed);
        // The rejected Ctrl from before Open must not join the new connection.
        manager
            .submit_input(key(HidKey::A, ButtonState::Pressed))
            .unwrap();
        assert_eq!(
            observe(&observed),
            Observed::Input(key(HidKey::A, ButtonState::Pressed))
        );
        manager.release_all().unwrap();
        assert_eq!(observe(&observed), Observed::ReleaseAll);
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn delayed_key_timer_fires_while_no_application_events_arrive() {
        let (mut manager, _, observed) = ready();
        let event = key(HidKey::LeftAlt, ButtonState::Pressed);
        manager.submit_input(event).unwrap();
        // Wait for actual expiry, not an arbitrary sleep. The synchronous policy
        // tests cover exact before/at-deadline behavior with explicit timestamps.
        assert_eq!(observe(&observed), Observed::Input(event));
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn idle_failure_wakes_manager_without_application_polling_and_reconnect_starts_clean() {
        let (mut manager, control, observed) = ready();
        manager
            .submit_input(key(HidKey::LeftCtrl, ButtonState::Pressed))
            .unwrap();
        manager.submit_input(motion()).unwrap();
        assert_eq!(observe(&observed), Observed::Input(motion()));
        control.emit([
            ManagerNotification::StateChanged(ManagerState::Failed),
            ManagerNotification::InputFailed {
                error: HidError::ConnectionFailed(HidConnectionError::Disconnected),
            },
        ]);
        // Waiting on the result receiver does not drive policy processing. No
        // input arrives until the output-only wakeup has delivered the failure.
        assert!(matches!(
            notice(&mut manager),
            ManagerNotification::InputFailed { .. }
        ));
        manager
            .submit_input(key(HidKey::A, ButtonState::Pressed))
            .unwrap();
        barrier(&manager);
        assert!(matches!(
            notice(&mut manager),
            ManagerNotification::InputRejected {
                reason: InputRejection::NotReady,
                ..
            }
        ));
        assert!(observed.try_recv().is_err());

        open(&mut manager, &control, &observed);
        // This mismatch would have flushed the old Ctrl if failure had not cleared it.
        manager
            .submit_input(key(HidKey::A, ButtonState::Pressed))
            .unwrap();
        assert_eq!(
            observe(&observed),
            Observed::Input(key(HidKey::A, ButtonState::Pressed))
        );
        control.emit([ManagerNotification::InputFailed {
            error: HidError::ConnectionFailed(HidConnectionError::Timeout),
        }]);
        barrier(&manager);
        assert!(matches!(
            notice(&mut manager),
            ManagerNotification::InputFailed { .. }
        ));
        open(&mut manager, &control, &observed);
        manager
            .submit_input(key(HidKey::LeftMeta, ButtonState::Pressed))
            .unwrap();
        manager.submit_input(motion()).unwrap();
        assert_eq!(observe(&observed), Observed::Input(motion()));
        // Stale committed A would have disabled this new Meta delay.
        manager.release_all().unwrap();
        assert_eq!(observe(&observed), Observed::ReleaseAll);
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn asynchronous_submission_error_and_backend_id_mapping_preserve_healthy_input() {
        let (mut manager, control, observed) = ready();
        control.0.lock().unwrap().submission_error = Some(DeviceCommandSubmitError::NotReady);
        let id = manager
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        assert!(
            matches!(notice(&mut manager), ManagerNotification::DeviceCommandCompleted {
            command, result: Err(DeviceCommandFailure::Submission(DeviceCommandSubmitError::NotReady)),
        } if command == id)
        );
        manager
            .submit_input(key(HidKey::A, ButtonState::Pressed))
            .unwrap();
        assert_eq!(
            observe(&observed),
            Observed::Input(key(HidKey::A, ButtonState::Pressed))
        );
        let id = manager
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        let Observed::Device(backend, DeviceOperation::Query) = observe(&observed) else {
            panic!("Expected query");
        };
        control.complete(
            backend,
            ManagerState::Ready,
            Ok(DeviceCommandResult::Status(HidStatus {
                target: TargetStatus::Enumerated,
                keyboard_leds: None,
            })),
        );
        barrier(&manager);
        assert_enumerated_status(notice(&mut manager), id);
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn multiple_queued_commands_keep_their_ids_without_waiting_for_results() {
        let (mut manager, control, observed) = ready();
        let mut commands = Vec::new();
        for _ in 0..3 {
            let id = manager
                .submit_device_command(DeviceCommand::QueryStatus)
                .unwrap();
            let Observed::Device(backend, DeviceOperation::Query) = observe(&observed) else {
                panic!("Expected query");
            };
            assert_ne!(id, backend);
            commands.push((id, backend));
        }
        // All three reached output before any completion or application polling.
        for &(_, backend) in &commands {
            control.complete(
                backend,
                ManagerState::Ready,
                Ok(DeviceCommandResult::Status(HidStatus {
                    target: TargetStatus::Enumerated,
                    keyboard_leds: None,
                })),
            );
        }
        for &(id, _) in &commands {
            assert_enumerated_status(notice(&mut manager), id);
        }
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn close_and_reboot_cancel_delayed_keys_and_never_issue_duplicate_releases() {
        for (command, operation, result) in [
            (
                DeviceCommand::Close,
                DeviceOperation::Close,
                DeviceCommandResult::Closed,
            ),
            (
                DeviceCommand::Reboot,
                DeviceOperation::Reboot,
                DeviceCommandResult::RebootAcknowledged,
            ),
        ] {
            let (mut manager, control, observed) = ready();
            manager
                .submit_input(key(HidKey::LeftMeta, ButtonState::Pressed))
                .unwrap();
            manager.submit_input(motion()).unwrap();
            assert_eq!(observe(&observed), Observed::Input(motion()));
            let id = manager.submit_device_command(command).unwrap();
            let Observed::Device(backend, seen) = observe(&observed) else {
                panic!("Expected device command");
            };
            assert_eq!(seen, operation);
            manager
                .submit_input(key(HidKey::A, ButtonState::Pressed))
                .unwrap();
            barrier(&manager);
            // The output worker, not manager policy, decides readiness in FIFO order.
            assert_eq!(
                observe(&observed),
                Observed::Input(key(HidKey::A, ButtonState::Pressed))
            );
            assert!(observed.try_recv().is_err());
            control.complete(backend, ManagerState::Closed, Ok(result));
            assert!(
                matches!(notice(&mut manager), ManagerNotification::DeviceCommandCompleted {
                command, result: Ok(actual),
            } if command == id && actual == result)
            );
            shutdown(&mut manager, &observed);
        }
    }

    #[test]
    fn shutdown_does_not_wait_for_command_completion_and_stopped_follows_owner_drop() {
        let (mut manager, control, observed) = ready();
        control.0.lock().unwrap().auto_stop = false;
        let id = manager
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        let Observed::Device(backend, DeviceOperation::Query) = observe(&observed) else {
            panic!("Expected query");
        };
        manager.request_shutdown();
        assert_eq!(
            manager.submit_input(motion()),
            Err(InputSubmitError::Stopping)
        );
        assert_eq!(
            manager.submit_device_command(DeviceCommand::Close),
            Err(DeviceCommandSubmitError::Stopping)
        );
        assert_eq!(observe(&observed), Observed::Shutdown);
        control.complete(
            backend,
            ManagerState::Ready,
            Ok(DeviceCommandResult::Status(HidStatus {
                target: TargetStatus::Enumerated,
                keyboard_leds: None,
            })),
        );
        control.emit([ManagerNotification::StateChanged(ManagerState::Stopped)]);
        assert_eq!(observe(&observed), Observed::Dropped);
        // No application polling was needed to finish cleanup.
        assert!(
            matches!(notice(&mut manager), ManagerNotification::DeviceCommandCompleted {
            command, result: Ok(_),
        } if command == id)
        );
        assert!(matches!(
            notice(&mut manager),
            ManagerNotification::StateChanged(ManagerState::Stopped)
        ));
        assert!(manager.poll_notification().is_none());
    }

    #[test]
    fn rejected_input_is_reported_and_failed_enqueue_clears_policy() {
        let (mut manager, control, observed) = ready();
        control.0.lock().unwrap().input_fails = true;
        let event = key(HidKey::A, ButtonState::Pressed);
        manager.submit_input(event).unwrap();
        barrier(&manager);
        assert!(
            matches!(notice(&mut manager), ManagerNotification::InputRejected {
            event: rejected, reason: InputRejection::NotReady,
        } if rejected == event)
        );
        control.0.lock().unwrap().input_fails = false;
        control.emit([ManagerNotification::StateChanged(ManagerState::Ready)]);
        manager
            .submit_input(key(HidKey::LeftMeta, ButtonState::Pressed))
            .unwrap();
        manager.submit_input(motion()).unwrap();
        assert_eq!(observe(&observed), Observed::Input(motion()));
        control.emit([ManagerNotification::InputRejected {
            event: motion(),
            reason: InputRejection::InvalidPosition,
        }]);
        barrier(&manager);
        // Application receives the rejection, while the thread remains ready.
        let mut saw_rejection = false;
        while let Some(notification) = manager.poll_notification() {
            if let ManagerNotification::InputRejected { event, reason } = notification {
                saw_rejection = true;
                assert_eq!((event, reason), (motion(), InputRejection::InvalidPosition));
            }
        }
        assert!(saw_rejection);
        manager.release_all().unwrap();
        assert_eq!(observe(&observed), Observed::ReleaseAll);
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn unavailable_input_cannot_be_delayed_until_a_later_ready_state() {
        let (mut manager, control, observed) = ready();
        control.emit([ManagerNotification::StateChanged(
            ManagerState::WaitingForTarget,
        )]);
        barrier(&manager);
        let event = key(HidKey::LeftMeta, ButtonState::Pressed);
        manager.submit_input(event).unwrap();
        barrier(&manager);
        assert!(matches!(
            notice(&mut manager),
            ManagerNotification::InputRejected { event: rejected, reason: InputRejection::NotReady }
                if rejected == event
        ));
        assert!(observed.try_recv().is_err());
        control.emit([ManagerNotification::StateChanged(ManagerState::Ready)]);
        barrier(&manager);
        let fresh = key(HidKey::A, ButtonState::Pressed);
        manager.submit_input(fresh).unwrap();
        barrier(&manager);
        assert_eq!(observe(&observed), Observed::Input(fresh));
        assert!(observed.try_recv().is_err());
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn full_input_queue_panics_without_waiting_and_shutdown_wakes_an_idle_manager() {
        let (output, control, observed) = fixture();
        let (unblock, gate) = bounded(1);
        control.0.lock().unwrap().poll_gate = Some(gate);
        let mut manager = ThreadedHidManager::spawn_with_capacity(output, 1).unwrap();
        assert_eq!(observe(&observed), Observed::Polling);
        manager.submit_input(motion()).unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| manager.submit_input(motion())));
        unblock.send(()).unwrap();
        assert!(result.is_err());
        assert!(matches!(
            notice(&mut manager),
            ManagerNotification::InputRejected {
                reason: InputRejection::NotReady,
                ..
            }
        ));
        assert!(observed.try_recv().is_err());
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn unexpected_output_stop_completes_all_uncertain_commands_and_stops_manager() {
        let (mut manager, control, observed) = ready();
        let mut ids = Vec::new();
        for _ in 0..3 {
            ids.push(
                manager
                    .submit_device_command(DeviceCommand::QueryStatus)
                    .unwrap(),
            );
            assert!(matches!(
                observe(&observed),
                Observed::Device(_, DeviceOperation::Query)
            ));
        }
        control.emit([ManagerNotification::StateChanged(ManagerState::Stopped)]);
        assert_eq!(observe(&observed), Observed::Shutdown);
        assert_eq!(observe(&observed), Observed::Dropped);
        for id in ids {
            assert!(
                matches!(notice(&mut manager), ManagerNotification::DeviceCommandCompleted {
                command,
                result: Err(DeviceCommandFailure::Backend(HidError::ConnectionFailed(HidConnectionError::Disconnected))),
            } if command == id)
            );
        }
        assert!(matches!(
            notice(&mut manager),
            ManagerNotification::StateChanged(ManagerState::Stopped)
        ));
        assert_eq!(
            manager.submit_input(motion()),
            Err(InputSubmitError::ManagerUnavailable)
        );
    }

    #[test]
    fn concrete_manager_wraps_ch9329_output_and_shuts_down_without_opening_hardware() {
        let backend = crate::hardware::Ch9329HidTransport::new(Duration::from_secs(1)).unwrap();
        let output = crate::hid_output_queue::ThreadedOutputQueue::spawn(backend).unwrap();
        let mut manager = ThreadedHidManager::spawn(output).unwrap();
        manager.request_shutdown();
        assert!(matches!(
            notice(&mut manager),
            ManagerNotification::StateChanged(ManagerState::Stopped)
        ));
        assert!(manager.poll_notification().is_none());
    }

    #[test]
    fn application_wakeup_follows_publication_of_state_rejection_and_failure() {
        let (output, control, observed) = fixture();
        let (wake, awakened) = bounded(1);
        let mut manager = ThreadedHidManager::spawn_with_wakeup(output, move || {
            let _ = wake.try_send(thread::current().name().unwrap().to_owned());
        })
        .unwrap();
        control.emit([ManagerNotification::StateChanged(ManagerState::Ready)]);
        assert_eq!(awakened.recv_timeout(TEST_TIMEOUT).unwrap(), "hid-manager");
        assert!(matches!(
            manager.poll_notification(),
            Some(ManagerNotification::StateChanged(ManagerState::Ready))
        ));

        control.emit([ManagerNotification::InputRejected {
            event: motion(),
            reason: InputRejection::InvalidPosition,
        }]);
        awakened.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(matches!(
            manager.poll_notification(),
            Some(ManagerNotification::InputRejected {
                reason: InputRejection::InvalidPosition,
                ..
            })
        ));

        control.emit([ManagerNotification::InputFailed {
            error: HidError::ConnectionFailed(HidConnectionError::Timeout),
        }]);
        barrier(&manager);
        awakened.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(matches!(
            manager.poll_notification(),
            Some(ManagerNotification::StateChanged(ManagerState::Failed))
        ));
        assert!(matches!(
            manager.poll_notification(),
            Some(ManagerNotification::InputFailed { .. })
        ));
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn bounded_application_wakeups_coalesce_without_losing_states_or_command_results() {
        let (output, control, observed) = fixture();
        let (wake, awakened) = bounded(1);
        let mut manager = ThreadedHidManager::spawn_with_wakeup(output, move || {
            let _ = wake.try_send(());
        })
        .unwrap();
        for _ in 0..20 {
            control.emit([
                ManagerNotification::StateChanged(ManagerState::WaitingForTarget),
                ManagerNotification::StateChanged(ManagerState::Ready),
            ]);
        }
        barrier(&manager);
        assert_eq!(awakened.len(), 1);
        awakened.recv_timeout(TEST_TIMEOUT).unwrap();
        for _ in 0..20 {
            assert!(matches!(
                manager.poll_notification(),
                Some(ManagerNotification::StateChanged(
                    ManagerState::WaitingForTarget
                ))
            ));
            assert!(matches!(
                manager.poll_notification(),
                Some(ManagerNotification::StateChanged(ManagerState::Ready))
            ));
        }
        assert!(manager.poll_notification().is_none());
        let id = manager
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        let Observed::Device(backend, DeviceOperation::Query) = observe(&observed) else {
            panic!("Expected status query");
        };
        control.complete(
            backend,
            ManagerState::Ready,
            Ok(DeviceCommandResult::Status(HidStatus {
                target: TargetStatus::Enumerated,
                keyboard_leds: None,
            })),
        );
        awakened.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(
            matches!(manager.poll_notification(), Some(ManagerNotification::DeviceCommandCompleted { command, result: Ok(DeviceCommandResult::Status(HidStatus { target: TargetStatus::Enumerated, keyboard_leds: None })) }) if command == id)
        );
        shutdown(&mut manager, &observed);
    }

    #[test]
    fn terminal_wakeup_is_published_after_output_owner_cleanup() {
        let (output, control, observed) = fixture();
        control.0.lock().unwrap().auto_stop = false;
        let (wake, awakened) = bounded(1);
        let mut manager = ThreadedHidManager::spawn_with_wakeup(output, move || {
            let _ = wake.try_send(());
        })
        .unwrap();
        manager.request_shutdown();
        assert_eq!(observe(&observed), Observed::Shutdown);
        awakened.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(matches!(
            manager.poll_notification(),
            Some(ManagerNotification::StateChanged(ManagerState::Stopping))
        ));
        assert!(manager.poll_notification().is_none());
        control.emit([ManagerNotification::StateChanged(ManagerState::Stopped)]);
        awakened.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(matches!(
            manager.poll_notification(),
            Some(ManagerNotification::StateChanged(ManagerState::Stopped))
        ));
        assert_eq!(observed.try_recv().unwrap(), Observed::Dropped);
        assert!(manager.poll_notification().is_none());
    }

    #[test]
    fn dropping_application_handle_disconnects_input_and_joins_both_owners() {
        let (manager, _, observed) = ready();
        let (done, completed) = bounded(1);
        let thread = thread::spawn(move || {
            drop(manager);
            done.send(()).unwrap();
        });
        completed.recv_timeout(TEST_TIMEOUT).unwrap();
        thread.join().unwrap();
        assert_eq!(observe(&observed), Observed::Shutdown);
        assert_eq!(observe(&observed), Observed::Dropped);
    }
}
