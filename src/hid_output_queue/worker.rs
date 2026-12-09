//! Nonblocking submissions and one FIFO for input, releases, and device commands.

use super::lifecycle::{OutputWorker, WorkerStatus, lock_status};
use super::{
    DeviceCommand, DeviceCommandId, DeviceCommandSubmitError, HidOutputQueue, ManagerNotification,
    ManagerState, OutputUnavailable,
};
use crate::hardware::hid_device::HidDevice;
use crate::hardware::hid_error::HidError;
use crate::hid_input::InputEvent;
use std::io;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

const OUTPUT_QUEUE_CAPACITY: usize = 4096;
/// Continuous motion must not postpone sending indefinitely.
const MAX_COMMANDS_PER_BATCH: usize = 64;
/// Command results and failures are retained in a bounded FIFO. Full panics,
/// rather than blocking the hardware owner waiting for notification collection.
const NOTIFICATION_CAPACITY: usize = 4096;

#[derive(Debug)]
enum WorkerCommand {
    Input(InputEvent),
    ReleaseAll,
    Device {
        id: DeviceCommandId,
        command: DeviceCommand,
    },
}

/// Every entry is stamped at output submission. Device commands keep FIFO
/// semantics across generations; only obsolete input and releases are filtered.
#[derive(Debug)]
struct QueuedCommand {
    generation: u64,
    command: WorkerCommand,
}

impl QueuedCommand {
    fn new(command: WorkerCommand, generation: &AtomicU64) -> Self {
        Self {
            generation: generation.load(Ordering::Acquire),
            command,
        }
    }
}

/// Owns a FIFO and one worker for all synchronous backend calls. Starts closed;
/// use Open with a fresh Device. Input is sent only after neutral initialization.
/// Rejected input is logged and notified through a coalesced latest observation.
/// Device errors and accepted command completions are retained separately.
/// Entries are tagged here, after manager policy. The worker discards obsolete
/// input/releases across connection boundaries while always processing device commands.
///
/// request_shutdown() is nonblocking: accepted work drains, then neutralization
/// and close run on the worker. Drop joins it and may wait for backend I/O;
/// drop off the input thread or after the Stopped notification.
pub struct ThreadedOutputQueue {
    sender: Option<SyncSender<QueuedCommand>>,
    notifications: Receiver<ManagerNotification>,
    status: Arc<Mutex<WorkerStatus>>,
    generation: Arc<AtomicU64>,
    next_device_command: u64,
    worker: Option<JoinHandle<()>>,
}

impl ThreadedOutputQueue {
    pub fn spawn<T: HidDevice + Send + 'static>(backend: T) -> io::Result<Self> {
        Self::spawn_with_capacity(backend, OUTPUT_QUEUE_CAPACITY)
    }

    fn spawn_with_capacity<T: HidDevice + Send + 'static>(
        backend: T,
        capacity: usize,
    ) -> io::Result<Self> {
        let (sender, receiver) = mpsc::sync_channel(capacity);
        let (notification_sender, notifications) = mpsc::sync_channel(NOTIFICATION_CAPACITY);
        // Seed the initial observation before returning the application handle.
        notification_sender
            .try_send(ManagerNotification::StateChanged(ManagerState::Closed))
            .expect("A fresh notification queue has space for its initial state");
        let status = Arc::new(Mutex::new(WorkerStatus::closed()));
        let worker_status = Arc::clone(&status);
        let generation = Arc::new(AtomicU64::new(0));
        let worker_generation = Arc::clone(&generation);
        let worker = thread::Builder::new()
            .name("hid-output".into())
            .spawn(move || {
                run(
                    backend,
                    receiver,
                    notification_sender,
                    worker_status,
                    worker_generation,
                );
            })?;
        Ok(Self {
            sender: Some(sender),
            notifications,
            status,
            generation,
            next_device_command: 1,
            worker: Some(worker),
        })
    }

    fn enqueue_input(&mut self, command: WorkerCommand) -> Result<(), OutputUnavailable> {
        let sender = self.sender.as_ref().ok_or(OutputUnavailable)?;
        match sender.try_send(QueuedCommand::new(command, &self.generation)) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => panic!("HID output queue is full"),
            Err(TrySendError::Disconnected(_)) => Err(OutputUnavailable),
        }
    }
}

impl HidOutputQueue for ThreadedOutputQueue {
    fn set_notification_wakeup(&mut self, wakeup: crossbeam_channel::Sender<()>) {
        let mut status = lock_status(&self.status);
        status.wakeup = Some(wakeup);
        status.wake();
    }

    fn submit_output(&mut self, event: InputEvent) -> Result<(), OutputUnavailable> {
        self.enqueue_input(WorkerCommand::Input(event))
    }

    fn release_all(&mut self) -> Result<(), OutputUnavailable> {
        self.enqueue_input(WorkerCommand::ReleaseAll)
    }

    fn submit_device_command(
        &mut self,
        command: DeviceCommand,
    ) -> Result<DeviceCommandId, DeviceCommandSubmitError> {
        let sender = self
            .sender
            .as_ref()
            .ok_or(DeviceCommandSubmitError::Stopping)?;
        let id = DeviceCommandId(self.next_device_command);
        let next = self
            .next_device_command
            .checked_add(1)
            .ok_or(DeviceCommandSubmitError::WorkerUnavailable)?;
        match sender.try_send(QueuedCommand::new(
            WorkerCommand::Device { id, command },
            &self.generation,
        )) {
            Ok(()) => {
                self.next_device_command = next;
                Ok(id)
            }
            Err(TrySendError::Full(_)) => panic!("HID output queue is full"),
            Err(TrySendError::Disconnected(_)) => Err(DeviceCommandSubmitError::WorkerUnavailable),
        }
    }

    fn poll_notification(&mut self) -> Option<ManagerNotification> {
        if let Ok(notification) = self.notifications.try_recv() {
            return Some(notification);
        }
        let mut status = lock_status(&self.status);
        if let Some((event, reason)) = status.rejection.take() {
            return Some(ManagerNotification::InputRejected { event, reason });
        }
        None
    }

    fn request_shutdown(&mut self) {
        self.sender.take();
    }
}

impl Drop for ThreadedOutputQueue {
    fn drop(&mut self) {
        self.request_shutdown();
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .unwrap_or_else(|_| log::error!("HID output worker panicked"));
        }
    }
}

fn run<T: HidDevice>(
    backend: T,
    receiver: Receiver<QueuedCommand>,
    notifications: SyncSender<ManagerNotification>,
    status: Arc<Mutex<WorkerStatus>>,
    generation: Arc<AtomicU64>,
) {
    let mut worker = OutputWorker::new(backend, status, notifications, generation);
    while let Ok(command) = receiver.recv() {
        if let Err(error) = dispatch_batch(command, &receiver, &mut worker) {
            worker.input_failed(error);
        }
    }
    worker.finish();
}

fn dispatch_batch<T: HidDevice>(
    command: QueuedCommand,
    receiver: &Receiver<QueuedCommand>,
    worker: &mut OutputWorker<T>,
) -> Result<(), HidError> {
    let mut previous = None;
    for command in std::iter::once(command)
        .chain(receiver.try_iter())
        .take(MAX_COMMANDS_PER_BATCH)
    {
        let QueuedCommand {
            generation,
            command,
        } = command;
        if !matches!(&command, WorkerCommand::Device { .. })
            && !worker.is_current_generation(generation)
        {
            log::debug!(
                "Discarding obsolete HID input/release from generation {generation}: {command:?}"
            );
            continue;
        }
        match command {
            WorkerCommand::Input(event) => {
                if previous.is_some_and(|previous| !worker.same_report(previous, event)) {
                    flush_previous(worker, &mut previous)?;
                }
                let result = match worker.input(event) {
                    Err(super::CannotApply::IncompatibleEvent) => {
                        flush_previous(worker, &mut previous)?;
                        worker.input(event)
                    }
                    result => result,
                };
                match result {
                    Ok(true) => {
                        previous = Some(event);
                        // Every key, button, and wheel event gets its own send.
                        if !matches!(
                            event,
                            InputEvent::AbsoluteMotion(_) | InputEvent::RelativeMotion(_)
                        ) {
                            flush_previous(worker, &mut previous)?;
                        }
                    }
                    Ok(false) => {}
                    Err(error) => worker.input_rejected(event, error),
                }
            }
            WorkerCommand::ReleaseAll => {
                flush_previous(worker, &mut previous)?;
                worker.release_all()?;
            }
            WorkerCommand::Device { id, command } => {
                if let Err(error) = flush_previous(worker, &mut previous) {
                    worker.input_failed(error);
                }
                // A failed preceding report must not lose this command's ID.
                // Execute against the resulting state (or complete as cancelled).
                worker.device_command(id, command);
            }
        }
    }
    flush_previous(worker, &mut previous)
}

fn flush_previous<T: HidDevice>(
    worker: &mut OutputWorker<T>,
    previous: &mut Option<InputEvent>,
) -> Result<(), HidError> {
    if let Some(event) = previous.take() {
        worker.flush(event)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{Device, Subsystem, UsbId, UsbIdentity};
    use crate::hardware::hid_connection::HidStatus;
    use crate::hardware::hid_connection::{HidConnection, TargetStatus};
    use crate::hardware::hid_error::HidConnectionError;
    use crate::hardware::hid_transport::HidTransport;
    use crate::hardware::hid_transport::{
        AbsoluteMouseReport, KeyboardReport, MouseButtons, RelativeMouseReport,
    };
    use crate::hid_input::{AbsolutePosition, ButtonState, MouseButton, RelativeMotion};
    use crate::hid_key::HidKey;
    use crate::hid_output_queue::{DeviceCommandFailure, DeviceCommandResult};
    use std::collections::VecDeque;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::path::PathBuf;
    use std::sync::mpsc::Sender;
    use std::time::Duration;

    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SentReport {
        Keyboard(KeyboardReport),
        AbsoluteMouse(AbsoluteMouseReport),
        RelativeMouse(RelativeMouseReport),
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Observed {
        Opened(PathBuf),
        Queried,
        Closed,
        Rebooted,
        Report(SentReport),
        Dropped,
    }

    #[derive(Default)]
    struct FakeConfig {
        fail_on_send: Option<usize>,
        panic_on_send: Option<usize>,
        open_error: Option<HidError>,
        reboot_error: Option<HidError>,
        reboot_gate: Option<Receiver<()>>,
        targets: VecDeque<Result<TargetStatus, HidError>>,
        keyboard_leds: Option<crate::hardware::hid_connection::KeyboardLeds>,
        win98_workaround: bool,
    }

    struct FakeTransport {
        observed: Sender<Observed>,
        first_send_gate: Option<Receiver<()>>,
        gate_on_send: usize,
        config: FakeConfig,
        sent: usize,
        opened: bool,
    }

    impl FakeTransport {
        fn new(observed: Sender<Observed>, config: FakeConfig) -> Self {
            Self {
                observed,
                first_send_gate: None,
                gate_on_send: 4,
                config,
                sent: 0,
                opened: false,
            }
        }

        fn send(&mut self, event: SentReport) -> Result<(), HidError> {
            assert!(self.opened, "Report sent while backend is closed");
            self.sent += 1;
            self.observed.send(Observed::Report(event)).unwrap();
            // Open sends three neutral reports. Block the first user report.
            if self.sent == self.gate_on_send
                && let Some(gate) = self.first_send_gate.take()
            {
                gate.recv_timeout(TEST_TIMEOUT)
                    .map_err(|_| HidError::ConnectionFailed(HidConnectionError::Timeout))?;
            }
            assert_ne!(
                self.config.panic_on_send,
                Some(self.sent),
                "Injected backend panic"
            );
            if self.config.fail_on_send == Some(self.sent) {
                Err(HidError::ConnectionFailed(HidConnectionError::Disconnected))
            } else {
                Ok(())
            }
        }
    }

    impl HidConnection for FakeTransport {
        fn open(&mut self, device: &Device) -> Result<(), HidError> {
            assert!(
                !self.opened,
                "Existing endpoint must be closed before opening"
            );
            self.observed
                .send(Observed::Opened(device.devnode.clone()))
                .unwrap();
            if let Some(error) = self.config.open_error.take() {
                return Err(error);
            }
            self.opened = true;
            Ok(())
        }

        fn close(&mut self) {
            if self.opened {
                self.opened = false;
                self.observed.send(Observed::Closed).unwrap();
            }
        }

        fn reboot(&mut self) -> Result<(), HidError> {
            assert!(self.opened);
            self.observed.send(Observed::Rebooted).unwrap();
            self.opened = false;
            if let Some(gate) = self.config.reboot_gate.take() {
                gate.recv_timeout(TEST_TIMEOUT).unwrap();
            }
            match self.config.reboot_error.take() {
                Some(error) => Err(error),
                None => Ok(()),
            }
        }

        fn query_status(&mut self) -> Result<HidStatus, HidError> {
            assert!(self.opened);
            self.observed.send(Observed::Queried).unwrap();
            self.config
                .targets
                .pop_front()
                .unwrap_or(Ok(TargetStatus::Enumerated))
                .map(|target| HidStatus {
                    target,
                    keyboard_leds: self.config.keyboard_leds,
                })
        }
    }

    impl HidDevice for FakeTransport {}

    impl HidTransport for FakeTransport {
        fn send_keyboard(&mut self, report: &KeyboardReport) -> Result<(), HidError> {
            self.send(SentReport::Keyboard(*report))
        }

        fn send_absolute_mouse(&mut self, report: &AbsoluteMouseReport) -> Result<(), HidError> {
            self.send(SentReport::AbsoluteMouse(*report))
        }

        fn send_relative_mouse(&mut self, report: &RelativeMouseReport) -> Result<(), HidError> {
            self.send(SentReport::RelativeMouse(*report))
        }

        fn win98_workaround(&self) -> bool {
            self.config.win98_workaround
        }
    }

    impl Drop for FakeTransport {
        fn drop(&mut self) {
            let _ = self.observed.send(Observed::Dropped);
        }
    }

    fn device(path: &str) -> Device {
        Device {
            subsystem: Subsystem::Tty,
            devnode: path.into(),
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

    fn notice(queue: &mut ThreadedOutputQueue) -> ManagerNotification {
        crate::hid_output_queue::tests::next_result(|| {
            queue.notifications.recv_timeout(TEST_TIMEOUT).unwrap()
        })
    }

    fn assert_stopped(queue: &mut ThreadedOutputQueue) {
        loop {
            match notice(queue) {
                ManagerNotification::InputRejected { .. } => {}
                ManagerNotification::StateChanged(ManagerState::Stopped) => break,
                other => panic!("Unexpected result during shutdown: {other:?}"),
            }
        }
    }

    fn completion(
        queue: &mut ThreadedOutputQueue,
        id: DeviceCommandId,
    ) -> Result<DeviceCommandResult, DeviceCommandFailure> {
        match notice(queue) {
            ManagerNotification::DeviceCommandCompleted { command, result } => {
                assert_eq!(command, id);
                result
            }
            other => panic!("Expected command completion, got {other:?}"),
        }
    }

    fn unopened_queue(config: FakeConfig) -> (ThreadedOutputQueue, Receiver<Observed>) {
        let (sender, observed) = mpsc::channel();
        let queue = ThreadedOutputQueue::spawn(FakeTransport::new(sender, config)).unwrap();
        (queue, observed)
    }

    fn open(queue: &mut ThreadedOutputQueue, path: &str) -> DeviceCommandResult {
        let id = queue
            .submit_device_command(DeviceCommand::Open(device(path)))
            .unwrap();
        completion(queue, id).unwrap()
    }

    fn blocked_queue(
        capacity: usize,
        fail_on_send: Option<usize>,
    ) -> (ThreadedOutputQueue, Receiver<Observed>, Sender<()>) {
        blocked_ready_queue(
            capacity,
            FakeConfig {
                fail_on_send: fail_on_send.map(|index| index + 3),
                ..FakeConfig::default()
            },
        )
    }

    fn blocked_ready_queue(
        capacity: usize,
        config: FakeConfig,
    ) -> (ThreadedOutputQueue, Receiver<Observed>, Sender<()>) {
        let (sender, observed) = mpsc::channel();
        let (unblock, gate) = mpsc::channel();
        let mut backend = FakeTransport::new(sender, config);
        backend.first_send_gate = Some(gate);
        let mut queue = ThreadedOutputQueue::spawn_with_capacity(backend, capacity).unwrap();
        assert!(matches!(
            open(&mut queue, "/test/host"),
            DeviceCommandResult::Opened
        ));
        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [
                Observed::Opened("/test/host".into()),
                Observed::Queried,
                Observed::Report(keyboard(None)),
                Observed::Report(abs_report(0, 0, NO_BUTTONS, 0)),
                Observed::Report(rel_report(0, 0, NO_BUTTONS, 0)),
            ]
        );
        assert_eq!(lock_status(&queue.status).state, ManagerState::Ready);
        (queue, observed, unblock)
    }

    fn keyboard(key: Option<HidKey>) -> SentReport {
        SentReport::Keyboard(KeyboardReport {
            modifiers: 0,
            keys: [key, None, None, None, None, None],
        })
    }

    fn key(key: HidKey, state: ButtonState) -> InputEvent {
        InputEvent::Key { key, state }
    }

    fn absolute(x: f64, y: f64) -> InputEvent {
        InputEvent::AbsoluteMotion(AbsolutePosition { x, y })
    }

    fn relative(dx: f64, dy: f64) -> InputEvent {
        InputEvent::RelativeMotion(RelativeMotion { dx, dy })
    }

    const NO_BUTTONS: MouseButtons = MouseButtons {
        left: false,
        right: false,
        middle: false,
    };

    fn abs_report(x: u16, y: u16, buttons: MouseButtons, wheel: i8) -> SentReport {
        SentReport::AbsoluteMouse(AbsoluteMouseReport {
            x,
            y,
            buttons,
            wheel,
        })
    }

    fn rel_report(dx: i8, dy: i8, buttons: MouseButtons, wheel: i8) -> SentReport {
        SentReport::RelativeMouse(RelativeMouseReport {
            dx,
            dy,
            buttons,
            wheel,
        })
    }

    fn motion_fixture(capacity: usize) -> (ThreadedOutputQueue, Receiver<Observed>, Sender<()>) {
        let (mut queue, observed, unblock) = blocked_queue(capacity.max(1), None);
        // Waiting for this observation also proves that a lone motion event is
        // sent immediately, without waiting for another event or a timer.
        queue.submit_output(absolute(0.0, 0.0)).unwrap();
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Report(abs_report(0, 0, NO_BUTTONS, 0))
        );
        (queue, observed, unblock)
    }

    fn finish(
        mut queue: ThreadedOutputQueue,
        observed: Receiver<Observed>,
        unblock: Sender<()>,
    ) -> Vec<SentReport> {
        queue.request_shutdown();
        unblock.send(()).unwrap();
        loop {
            match notice(&mut queue) {
                ManagerNotification::InputRejected { .. } => {}
                ManagerNotification::StateChanged(ManagerState::Stopped) => break,
                other => panic!("Unexpected notification while finishing input trace: {other:?}"),
            }
        }
        assert!(queue.poll_notification().is_none());
        let mut output = observed.try_iter().collect::<Vec<_>>();
        assert_eq!(output.pop(), Some(Observed::Dropped));
        assert_eq!(output.pop(), Some(Observed::Closed));
        assert_eq!(
            output.pop(),
            Some(Observed::Report(rel_report(0, 0, NO_BUTTONS, 0)))
        );
        let Some(Observed::Report(SentReport::AbsoluteMouse(neutral))) = output.pop() else {
            panic!("Expected absolute neutral on shutdown");
        };
        assert_eq!(neutral.buttons, NO_BUTTONS);
        assert_eq!(neutral.wheel, 0);
        assert_eq!(output.pop(), Some(Observed::Report(keyboard(None))));
        let position = output
            .iter()
            .rev()
            .find_map(|event| match event {
                Observed::Report(SentReport::AbsoluteMouse(report)) => Some([report.x, report.y]),
                _ => None,
            })
            .unwrap_or([0, 0]);
        assert_eq!([neutral.x, neutral.y], position);
        output
            .into_iter()
            .map(|event| match event {
                Observed::Report(report) => report,
                other => panic!("Unexpected backend operation: {other:?}"),
            })
            .collect()
    }

    fn run_inputs(events: &[InputEvent]) -> Vec<SentReport> {
        let (mut queue, observed, unblock) = motion_fixture(events.len());
        for event in events {
            queue.submit_output(*event).unwrap();
        }
        finish(queue, observed, unblock)
    }

    #[test]
    fn one_batch_drains_mixed_input_and_control_commands_in_order() {
        let (observations, observed) = mpsc::channel();
        let backend = FakeTransport::new(observations, FakeConfig::default());
        let (notifications, results) = mpsc::sync_channel(NOTIFICATION_CAPACITY);
        let status = Arc::new(Mutex::new(WorkerStatus::closed()));
        let generation = Arc::new(AtomicU64::new(0));
        let mut worker = OutputWorker::new(backend, status, notifications, Arc::clone(&generation));
        worker.device_command(DeviceCommandId(1), DeviceCommand::Open(device("/test/tty")));
        assert!(matches!(
            results
                .try_iter()
                .find(|notification| matches!(
                    notification,
                    ManagerNotification::DeviceCommandCompleted { .. }
                ))
                .unwrap(),
            ManagerNotification::DeviceCommandCompleted {
                result: Ok(DeviceCommandResult::Opened),
                ..
            }
        ));
        // Opening and neutral initialization are covered by lifecycle tests.
        observed.try_iter().for_each(drop);
        let (sender, receiver) = mpsc::sync_channel(8);
        for command in [
            WorkerCommand::Input(absolute(0.5, 0.25)),
            WorkerCommand::Input(InputEvent::RelativeButton {
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            }),
            WorkerCommand::Input(key(HidKey::A, ButtonState::Pressed)),
            WorkerCommand::Device {
                id: DeviceCommandId(2),
                command: DeviceCommand::QueryStatus,
            },
            WorkerCommand::ReleaseAll,
            WorkerCommand::Input(relative(3.0, 4.0)),
        ] {
            sender
                .try_send(QueuedCommand::new(command, &generation))
                .unwrap();
        }
        dispatch_batch(
            QueuedCommand::new(WorkerCommand::Input(absolute(0.25, 0.25)), &generation),
            &receiver,
            &mut worker,
        )
        .unwrap();
        assert!(receiver.try_recv().is_err());
        let left = MouseButtons {
            left: true,
            ..NO_BUTTONS
        };
        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [
                Observed::Report(abs_report(2048, 1024, NO_BUTTONS, 0)),
                Observed::Report(rel_report(0, 0, left, 0)),
                Observed::Report(keyboard(Some(HidKey::A))),
                Observed::Queried,
                Observed::Report(keyboard(None)),
                Observed::Report(abs_report(2048, 1024, NO_BUTTONS, 0)),
                Observed::Report(rel_report(0, 0, NO_BUTTONS, 0)),
                Observed::Report(rel_report(3, 4, NO_BUTTONS, 0)),
            ]
        );
    }

    #[test]
    fn submission_and_shutdown_do_not_wait_for_io_and_keys_are_never_merged() {
        let (mut queue, observed, unblock) = blocked_queue(4, None);
        let first = key(HidKey::A, ButtonState::Pressed);
        queue.submit_output(first).unwrap();
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Report(keyboard(Some(HidKey::A)))
        );
        for event in [
            first,
            key(HidKey::A, ButtonState::Released),
            key(HidKey::B, ButtonState::Pressed),
            key(HidKey::B, ButtonState::Released),
        ] {
            queue.submit_output(event).unwrap();
        }
        queue.request_shutdown();
        assert_eq!(queue.submit_output(first), Err(OutputUnavailable));
        assert_eq!(
            finish(queue, observed, unblock),
            [
                keyboard(Some(HidKey::A)),
                keyboard(None),
                keyboard(Some(HidKey::B)),
                keyboard(None),
            ]
        );
    }

    #[test]
    fn absolute_motion_accumulates_without_crossing_click_or_wheel_boundaries() {
        let left = MouseButtons {
            left: true,
            ..NO_BUTTONS
        };
        assert_eq!(
            run_inputs(&[
                absolute(0.25, 0.25),
                absolute(0.5, 0.5),
                InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: ButtonState::Pressed
                },
                absolute(0.75, 0.5),
                absolute(1.0, 1.0),
                InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: ButtonState::Released
                },
                InputEvent::AbsoluteWheel { delta: 1.0 },
                InputEvent::AbsoluteWheel { delta: -1.0 },
            ]),
            [
                abs_report(2048, 2048, NO_BUTTONS, 0),
                abs_report(2048, 2048, left, 0),
                abs_report(4095, 4095, left, 0),
                abs_report(4095, 4095, NO_BUTTONS, 0),
                abs_report(4095, 4095, NO_BUTTONS, 1),
                abs_report(4095, 4095, NO_BUTTONS, -1),
            ]
        );
    }

    #[test]
    fn relative_motion_and_wheel_keep_fractions_and_split_wide_movement() {
        assert_eq!(
            run_inputs(&[
                relative(100.0, -100.0),
                relative(27.0, -27.0),
                relative(1.0, -1.0),
                relative(126.75, -125.25),
                relative(0.5, 0.5),
                InputEvent::RelativeWheel { delta: 2.5 },
                InputEvent::RelativeWheel { delta: 0.5 },
                InputEvent::RelativeButton {
                    button: MouseButton::Right,
                    state: ButtonState::Pressed
                },
            ]),
            [
                rel_report(127, -127, NO_BUTTONS, 0),
                rel_report(127, -125, NO_BUTTONS, 0),
                rel_report(1, 0, NO_BUTTONS, 0),
                rel_report(0, 0, NO_BUTTONS, 2),
                rel_report(0, 0, NO_BUTTONS, 1),
                rel_report(
                    0,
                    0,
                    MouseButtons {
                        right: true,
                        ..NO_BUTTONS
                    },
                    0
                ),
            ]
        );
    }

    #[test]
    fn a_single_wide_motion_event_is_split_across_reports() {
        let left = MouseButtons {
            left: true,
            ..NO_BUTTONS
        };
        assert_eq!(
            run_inputs(&[
                InputEvent::RelativeButton {
                    button: MouseButton::Left,
                    state: ButtonState::Pressed,
                },
                relative(-220.0, 0.0),
                InputEvent::RelativeButton {
                    button: MouseButton::Left,
                    state: ButtonState::Released,
                },
            ]),
            [
                rel_report(0, 0, left, 0),
                rel_report(-127, 0, left, 0),
                rel_report(-93, 0, left, 0),
                rel_report(0, 0, NO_BUTTONS, 0),
            ]
        );
    }

    #[test]
    fn win98_workaround_follows_every_relative_wheel_with_a_clear_report() {
        let config = FakeConfig {
            win98_workaround: true,
            ..FakeConfig::default()
        };
        let (mut queue, observed, unblock) = blocked_ready_queue(16, config);
        for event in [
            InputEvent::RelativeWheel { delta: 1.0 },
            relative(5.0, 0.0),
            InputEvent::RelativeWheel { delta: -1.0 },
        ] {
            queue.submit_output(event).unwrap();
        }
        assert_eq!(
            finish(queue, observed, unblock),
            [
                rel_report(0, 0, NO_BUTTONS, 1),
                rel_report(0, 0, NO_BUTTONS, 0),
                rel_report(5, 0, NO_BUTTONS, 0),
                rel_report(0, 0, NO_BUTTONS, -1),
                rel_report(0, 0, NO_BUTTONS, 0),
            ]
        );
    }

    #[test]
    fn mouse_interfaces_keep_buttons_and_wheel_fractions_independent() {
        let left = MouseButtons {
            left: true,
            ..NO_BUTTONS
        };
        let right = MouseButtons {
            right: true,
            ..NO_BUTTONS
        };
        assert_eq!(
            run_inputs(&[
                absolute(0.5, 0.25),
                InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: ButtonState::Pressed
                },
                relative(4.75, -3.0),
                InputEvent::RelativeButton {
                    button: MouseButton::Right,
                    state: ButtonState::Pressed
                },
                InputEvent::AbsoluteWheel { delta: 0.75 },
                InputEvent::RelativeWheel { delta: 0.5 },
                InputEvent::AbsoluteWheel { delta: 0.25 },
                InputEvent::RelativeWheel { delta: 0.5 },
                absolute(1.0, 0.5),
                relative(0.25, 0.0),
                InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: ButtonState::Released
                },
                relative(1.0, 2.0),
                InputEvent::RelativeButton {
                    button: MouseButton::Right,
                    state: ButtonState::Released
                },
            ]),
            [
                abs_report(2048, 1024, NO_BUTTONS, 0),
                abs_report(2048, 1024, left, 0),
                rel_report(4, -3, NO_BUTTONS, 0),
                rel_report(0, 0, right, 0),
                abs_report(2048, 1024, left, 1),
                rel_report(0, 0, right, 1),
                abs_report(4095, 2048, left, 0),
                rel_report(1, 0, right, 0),
                abs_report(4095, 2048, NO_BUTTONS, 0),
                rel_report(1, 2, right, 0),
                rel_report(0, 0, NO_BUTTONS, 0),
            ]
        );
    }

    #[test]
    fn releases_follow_prior_input_clear_holds_and_fractions_and_preserve_position() {
        let (mut queue, observed, unblock) = motion_fixture(16);
        for event in [
            key(HidKey::A, ButtonState::Pressed),
            absolute(0.5, 0.25),
            InputEvent::AbsoluteButton {
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            },
            InputEvent::RelativeButton {
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            },
            relative(5.75, -2.75),
            InputEvent::RelativeWheel { delta: 0.75 },
            InputEvent::AbsoluteWheel { delta: 0.75 },
        ] {
            queue.submit_output(event).unwrap();
        }
        queue.release_all().unwrap();
        for event in [
            relative(1.5, 0.0),
            InputEvent::RelativeWheel { delta: 0.5 },
            InputEvent::AbsoluteWheel { delta: 0.5 },
            key(HidKey::B, ButtonState::Pressed),
        ] {
            queue.submit_output(event).unwrap();
        }
        let output = finish(queue, observed, unblock);
        let left = MouseButtons {
            left: true,
            ..NO_BUTTONS
        };
        assert_eq!(
            output,
            [
                keyboard(Some(HidKey::A)),
                abs_report(2048, 1024, NO_BUTTONS, 0),
                abs_report(2048, 1024, left, 0),
                rel_report(0, 0, left, 0),
                rel_report(5, -2, left, 0),
                keyboard(None),
                abs_report(2048, 1024, NO_BUTTONS, 0),
                rel_report(0, 0, NO_BUTTONS, 0),
                rel_report(1, 0, NO_BUTTONS, 0),
                keyboard(Some(HidKey::B)),
            ]
        );
    }

    #[test]
    fn full_keyboard_drops_press_and_accepts_a_later_press_when_a_slot_is_free() {
        use ButtonState::*;
        use HidKey::*;
        let output = run_inputs(&[
            key(A, Pressed),
            key(B, Pressed),
            key(C, Pressed),
            key(D, Pressed),
            key(Enter, Pressed),
            key(Escape, Pressed),
            key(ScrollLock, Pressed),
            key(A, Released),
            key(ScrollLock, Pressed),
            key(ScrollLock, Released),
            key(ScrollLock, Pressed),
        ]);
        assert_eq!(output.len(), 10);
        // The dropped seventh press was never held. Its unmatched release is harmless.
        // Once A frees a slot, a later press can use it without any rejection history.
        let SentReport::Keyboard(after_later_press) = output[7] else {
            unreachable!()
        };
        assert_eq!(after_later_press.keys[0], Some(ScrollLock));
        assert_eq!(
            output.last(),
            Some(&SentReport::Keyboard(KeyboardReport {
                modifiers: 0,
                keys: [
                    Some(ScrollLock),
                    Some(B),
                    Some(C),
                    Some(D),
                    Some(Enter),
                    Some(Escape)
                ],
            }))
        );
    }

    #[test]
    fn input_rejections_are_typed_and_leave_the_connection_usable() {
        use crate::hid_input::InputRejection;
        use ButtonState::Pressed;
        use HidKey::*;
        let (mut queue, observed) = unopened_queue(FakeConfig::default());
        open(&mut queue, "/test/tty");
        observed.try_iter().for_each(drop);
        for (events, expected) in [
            (vec![absolute(0.0, 1.5)], InputRejection::InvalidPosition),
            (
                vec![relative(f64::INFINITY, 0.0)],
                InputRejection::InvalidDelta,
            ),
            (vec![relative(32768.0, 0.0)], InputRejection::InvalidDelta),
            (
                vec![
                    key(A, Pressed),
                    key(B, Pressed),
                    key(C, Pressed),
                    key(D, Pressed),
                    key(Enter, Pressed),
                    key(Escape, Pressed),
                    key(ScrollLock, Pressed),
                ],
                InputRejection::KeySlotsFull,
            ),
        ] {
            let rejected = *events.last().unwrap();
            for event in events {
                queue.submit_output(event).unwrap();
            }
            // The completion proves all preceding input was processed. Rejections
            // must not occupy or block the critical completion FIFO.
            let id = queue
                .submit_device_command(DeviceCommand::QueryStatus)
                .unwrap();
            assert_eq!(
                completion(&mut queue, id).unwrap(),
                DeviceCommandResult::Status(HidStatus {
                    target: TargetStatus::Enumerated,
                    keyboard_leds: None
                })
            );
            loop {
                match queue
                    .poll_notification()
                    .expect("Missing rejection notification")
                {
                    ManagerNotification::StateChanged(ManagerState::Ready) => {}
                    ManagerNotification::InputRejected { event, reason } => {
                        assert_eq!((event, reason), (rejected, expected));
                        break;
                    }
                    other => panic!("Unexpected notification: {other:?}"),
                }
            }
            assert!(queue.poll_notification().is_none());
        }
        queue.request_shutdown();
        assert_stopped(&mut queue);
    }

    #[test]
    fn status_completion_includes_leds_without_an_additional_backend_query() {
        use crate::hardware::hid_connection::KeyboardLeds;
        let leds = KeyboardLeds {
            num_lock: true,
            caps_lock: false,
            scroll_lock: true,
        };
        let (mut queue, observed) = unopened_queue(FakeConfig {
            keyboard_leds: Some(leds),
            ..FakeConfig::default()
        });
        open(&mut queue, "/test/tty");
        observed.try_iter().for_each(drop);
        let id = queue
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        assert_eq!(
            completion(&mut queue, id).unwrap(),
            DeviceCommandResult::Status(HidStatus {
                target: TargetStatus::Enumerated,
                keyboard_leds: Some(leds)
            })
        );
        assert_eq!(observed.try_iter().collect::<Vec<_>>(), [Observed::Queried]);
        queue.request_shutdown();
        assert_stopped(&mut queue);
    }

    #[test]
    fn unpolled_rejections_coalesce_and_cleanup_finishes_before_stopped() {
        use crate::hid_input::InputRejection;
        let (mut queue, observed, unblock) = motion_fixture(128);
        for index in 0..100 {
            queue
                .submit_output(absolute(2.0 + f64::from(index), 0.0))
                .unwrap();
        }
        queue.request_shutdown();
        unblock.send(()).unwrap();
        // No notification polling until backend cleanup has completed. More
        // rejected inputs than result-channel slots must not block the worker.
        for expected in [
            Observed::Report(keyboard(None)),
            Observed::Report(abs_report(0, 0, NO_BUTTONS, 0)),
            Observed::Report(rel_report(0, 0, NO_BUTTONS, 0)),
            Observed::Closed,
            Observed::Dropped,
        ] {
            assert_eq!(observed.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
        }
        assert!(matches!(
            notice(&mut queue),
            ManagerNotification::InputRejected {
                event: InputEvent::AbsoluteMotion(AbsolutePosition { x: 101.0, y: 0.0 }),
                reason: InputRejection::InvalidPosition,
            }
        ));
        assert_stopped(&mut queue);
        assert!(queue.poll_notification().is_none());
    }

    #[test]
    fn wide_motion_and_wheel_are_split_without_losing_fractions_or_sending_empty_reports() {
        assert_eq!(
            run_inputs(&[
                relative(0.75, -0.75),
                relative(300.5, 2.5),
                relative(0.25, -0.25),
                relative(100.0, 0.0),
                relative(50.0, 0.0),
                relative(300.0, 0.0),
                relative(5.0, 0.0),
                InputEvent::AbsoluteWheel { delta: 0.75 },
                InputEvent::AbsoluteWheel { delta: 200.5 },
                InputEvent::AbsoluteWheel { delta: 0.25 },
                InputEvent::RelativeWheel { delta: -0.75 },
                InputEvent::RelativeWheel { delta: -200.5 },
                InputEvent::RelativeWheel { delta: -0.25 },
            ]),
            [
                rel_report(127, 1, NO_BUTTONS, 0),
                rel_report(127, 0, NO_BUTTONS, 0),
                rel_report(127, 0, NO_BUTTONS, 0),
                rel_report(127, 0, NO_BUTTONS, 0),
                rel_report(127, 0, NO_BUTTONS, 0),
                rel_report(121, 0, NO_BUTTONS, 0),
                abs_report(0, 0, NO_BUTTONS, 127),
                abs_report(0, 0, NO_BUTTONS, 74),
                rel_report(0, 0, NO_BUTTONS, -127),
                rel_report(0, 0, NO_BUTTONS, -74),
            ]
        );
    }

    #[test]
    fn invalid_and_excessive_input_is_skipped_without_poisoning_reports() {
        assert_eq!(
            run_inputs(&[
                relative(1.0, 2.0),
                absolute(0.0, f64::NAN),
                absolute(0.5, 0.5),
                relative(f64::INFINITY, 2.0),
                relative(32768.0, 0.0),
                relative(3.0, 4.0),
            ]),
            [
                rel_report(1, 2, NO_BUTTONS, 0),
                abs_report(2048, 2048, NO_BUTTONS, 0),
                rel_report(3, 4, NO_BUTTONS, 0),
            ]
        );
    }

    #[test]
    fn long_motion_burst_is_sent_in_bounded_batches() {
        let events = (1..=65)
            .map(|index| absolute(f64::from(index) / 65.0, 0.0))
            .collect::<Vec<_>>();
        assert_eq!(
            run_inputs(&events),
            [
                abs_report(4032, 0, NO_BUTTONS, 0),
                abs_report(4095, 0, NO_BUTTONS, 0)
            ]
        );
    }

    #[test]
    fn backend_failure_discards_pending_reports_without_retries_or_worker_replacement() {
        let (mut queue, observed, unblock) = blocked_queue(2, Some(1));
        let first = key(HidKey::A, ButtonState::Pressed);
        queue.submit_output(first).unwrap();
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Report(keyboard(Some(HidKey::A)))
        );
        queue
            .submit_output(key(HidKey::B, ButtonState::Pressed))
            .unwrap();
        queue
            .submit_output(key(HidKey::A, ButtonState::Released))
            .unwrap();
        unblock.send(()).unwrap();
        let ManagerNotification::InputFailed { error } = notice(&mut queue) else {
            panic!("Expected report failure");
        };
        assert!(matches!(
            error,
            HidError::ConnectionFailed(HidConnectionError::Disconnected)
        ));
        queue.submit_output(first).unwrap();
        assert_eq!(lock_status(&queue.status).state, ManagerState::Failed);
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Closed
        );
        // The same backend/worker remains owned until explicit shutdown.
        assert!(observed.try_recv().is_err());
        queue.request_shutdown();
        assert_stopped(&mut queue);
        assert_eq!(observed.try_iter().collect::<Vec<_>>(), [Observed::Dropped]);
    }

    #[test]
    fn failure_during_split_flush_never_replays_uncertain_movement_or_later_input() {
        let (mut queue, observed, unblock) = blocked_queue(4, Some(3));
        queue.submit_output(absolute(0.0, 0.0)).unwrap();
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Report(abs_report(0, 0, NO_BUTTONS, 0))
        );
        for event in [
            relative(100.0, 0.0),
            relative(50.0, 0.0),
            relative(100.0, 0.0),
            key(HidKey::A, ButtonState::Pressed),
        ] {
            queue.submit_output(event).unwrap();
        }
        queue.request_shutdown();
        unblock.send(()).unwrap();
        assert!(matches!(
            notice(&mut queue),
            ManagerNotification::InputFailed {
                error: HidError::ConnectionFailed(HidConnectionError::Disconnected)
            }
        ));
        assert_stopped(&mut queue);
        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [
                Observed::Report(rel_report(127, 0, NO_BUTTONS, 0)),
                // This send failed after its effect became uncertain. No retry,
                // remaining movement, or queued keyboard press may follow it.
                Observed::Report(rel_report(123, 0, NO_BUTTONS, 0)),
                Observed::Closed,
                Observed::Dropped,
            ]
        );
    }

    #[test]
    fn output_wakeups_cover_initial_state_rejection_failure_and_stopped() {
        let (mut queue, observed) = unopened_queue(FakeConfig {
            fail_on_send: Some(4),
            ..FakeConfig::default()
        });
        let (wakeup, changed) = crossbeam_channel::bounded(1);
        queue.set_notification_wakeup(wakeup);
        changed.recv_timeout(TEST_TIMEOUT).unwrap();
        assert_eq!(lock_status(&queue.status).state, ManagerState::Closed);
        open(&mut queue, "/test/tty");
        assert_eq!(lock_status(&queue.status).state, ManagerState::Ready);
        observed.try_iter().for_each(drop);
        changed.try_iter().for_each(drop);
        let invalid = absolute(0.0, 1.5);
        queue.submit_output(invalid).unwrap();
        changed.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(
            matches!(queue.poll_notification(), Some(ManagerNotification::InputRejected { event, .. }) if event == invalid)
        );
        queue
            .submit_output(key(HidKey::A, ButtonState::Pressed))
            .unwrap();
        changed.recv_timeout(TEST_TIMEOUT).unwrap();
        assert!(matches!(
            notice(&mut queue),
            ManagerNotification::InputFailed { .. }
        ));
        assert_eq!(lock_status(&queue.status).state, ManagerState::Failed);
        changed.try_iter().for_each(drop);
        queue.request_shutdown();
        // Earlier wakeups may coalesce, but cleanup must publish a fresh token.
        changed.recv_timeout(TEST_TIMEOUT).unwrap();
        assert_stopped(&mut queue);
    }

    #[test]
    fn backend_panic_publishes_stop_and_wakes_waiting_consumer() {
        let (mut queue, observed) = unopened_queue(FakeConfig {
            panic_on_send: Some(4),
            ..FakeConfig::default()
        });
        open(&mut queue, "/test/tty");
        let (wakeup, changed) = crossbeam_channel::bounded(1);
        queue.set_notification_wakeup(wakeup);
        changed.recv_timeout(TEST_TIMEOUT).unwrap();
        queue
            .submit_output(key(HidKey::A, ButtonState::Pressed))
            .unwrap();
        changed.recv_timeout(TEST_TIMEOUT).unwrap();
        assert_stopped(&mut queue);
        drop(queue); // Joining must not wait for a notification poll to drive cleanup.
        assert_eq!(observed.try_iter().last(), Some(Observed::Dropped));
    }

    #[test]
    fn full_queue_panics_without_waiting_for_hardware() {
        let (mut queue, observed, unblock) = blocked_queue(1, None);
        let report = key(HidKey::A, ButtonState::Pressed);
        queue.submit_output(report).unwrap();
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Report(keyboard(Some(HidKey::A)))
        );
        queue.submit_output(report).unwrap();
        let panic = catch_unwind(AssertUnwindSafe(|| queue.submit_output(report)));
        // Unblock before assertions/drop, including if the overflow behavior regresses.
        unblock.send(()).unwrap();
        assert!(panic.is_err());
        queue.request_shutdown();
        assert_stopped(&mut queue);
    }

    #[test]
    fn queued_close_and_open_preserve_state_transitions_and_resulting_state() {
        for (reopen_target, expected_state) in [
            (Ok(TargetStatus::Enumerated), ManagerState::Ready),
            (
                Ok(TargetStatus::NotEnumerated),
                ManagerState::WaitingForTarget,
            ),
            (
                Err(HidError::ConnectionFailed(HidConnectionError::Timeout)),
                ManagerState::Failed,
            ),
        ] {
            let (observations, _observed) = mpsc::channel();
            let backend = FakeTransport::new(
                observations,
                FakeConfig {
                    targets: [Ok(TargetStatus::Enumerated), reopen_target].into(),
                    ..FakeConfig::default()
                },
            );
            let (sender, commands) = mpsc::sync_channel(4);
            let (notifications, results) = mpsc::sync_channel(NOTIFICATION_CAPACITY);
            let status = Arc::new(Mutex::new(WorkerStatus::closed()));
            let generation = Arc::new(AtomicU64::new(0));
            let mut worker = OutputWorker::new(
                backend,
                Arc::clone(&status),
                notifications,
                Arc::clone(&generation),
            );
            let mut queue = ThreadedOutputQueue {
                sender: Some(sender),
                notifications: results,
                status,
                generation,
                next_device_command: 1,
                worker: None,
            };
            let initial = queue
                .submit_device_command(DeviceCommand::Open(device("/test/initial")))
                .unwrap();
            dispatch_batch(
                commands.recv_timeout(TEST_TIMEOUT).unwrap(),
                &commands,
                &mut worker,
            )
            .unwrap();
            assert!(matches!(
                completion(&mut queue, initial),
                Ok(DeviceCommandResult::Opened)
            ));

            let close = queue.submit_device_command(DeviceCommand::Close).unwrap();
            let reopen = queue
                .submit_device_command(DeviceCommand::Open(device("/test/reopened")))
                .unwrap();
            // Process both commands without any notification polling between them.
            dispatch_batch(
                commands.recv_timeout(TEST_TIMEOUT).unwrap(),
                &commands,
                &mut worker,
            )
            .unwrap();
            let mut states = Vec::new();
            let mut results = Vec::new();
            while let Some(notification) = queue.poll_notification() {
                match notification {
                    ManagerNotification::StateChanged(state) => states.push(state),
                    ManagerNotification::DeviceCommandCompleted { command, result } => {
                        // State is authoritative before the completion is exposed.
                        assert_eq!(
                            states.last(),
                            Some(&if command == close {
                                ManagerState::Closed
                            } else {
                                expected_state
                            })
                        );
                        results.push((command, result));
                    }
                    other => panic!("Unexpected notification: {other:?}"),
                }
            }
            assert_eq!(
                states,
                [
                    ManagerState::Closing,
                    ManagerState::Closed,
                    ManagerState::Closed,
                    ManagerState::Opening,
                    expected_state,
                    expected_state
                ]
            );
            let mut results = results.into_iter();
            assert!(
                matches!(results.next(), Some((command, Ok(DeviceCommandResult::Closed))) if command == close)
            );
            let Some((command, result)) = results.next() else {
                panic!("Missing reopen result");
            };
            assert_eq!(command, reopen);
            if expected_state == ManagerState::Failed {
                assert!(matches!(result, Err(DeviceCommandFailure::Backend(_))));
            } else {
                assert!(matches!(result, Ok(DeviceCommandResult::Opened)));
            }
            assert!(results.next().is_none());
            if expected_state == ManagerState::Ready {
                // An invalid second Open makes no transition, but must still
                // restore Ready after the manager optimistically reports Opening.
                let invalid = queue
                    .submit_device_command(DeviceCommand::Open(device("/test/invalid")))
                    .unwrap();
                dispatch_batch(
                    commands.recv_timeout(TEST_TIMEOUT).unwrap(),
                    &commands,
                    &mut worker,
                )
                .unwrap();
                assert!(matches!(
                    queue.poll_notification(),
                    Some(ManagerNotification::StateChanged(ManagerState::Ready))
                ));
                assert!(
                    matches!(queue.poll_notification(), Some(ManagerNotification::DeviceCommandCompleted {
                    command, result: Err(DeviceCommandFailure::Cancelled),
                }) if command == invalid)
                );
                assert!(queue.poll_notification().is_none());
            }
            worker.finish();
        }
    }

    #[test]
    fn rejected_duplicate_open_keeps_healthy_connection_accepting_input() {
        let (mut queue, observed) = unopened_queue(FakeConfig::default());
        open(&mut queue, "/test/healthy");
        observed.try_iter().for_each(drop);
        let duplicate = queue
            .submit_device_command(DeviceCommand::Open(device("/test/duplicate")))
            .unwrap();
        assert!(matches!(
            completion(&mut queue, duplicate),
            Err(DeviceCommandFailure::Cancelled)
        ));
        queue
            .submit_output(key(HidKey::A, ButtonState::Pressed))
            .unwrap();
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Report(keyboard(Some(HidKey::A)))
        );
        queue.request_shutdown();
        assert_stopped(&mut queue);
        assert!(
            !observed
                .try_iter()
                .any(|event| matches!(event, Observed::Opened(_)))
        );
    }

    #[test]
    fn queued_commands_wait_for_open_and_validate_against_execution_state() {
        let (sender, observed) = mpsc::channel();
        let (unblock, gate) = mpsc::channel();
        let mut backend = FakeTransport::new(sender, FakeConfig::default());
        backend.first_send_gate = Some(gate);
        backend.gate_on_send = 3;
        let mut queue = ThreadedOutputQueue::spawn(backend).unwrap();
        queue
            .submit_output(key(HidKey::A, ButtonState::Pressed))
            .unwrap();
        let reboot = queue.submit_device_command(DeviceCommand::Reboot).unwrap();
        let first_open = queue
            .submit_device_command(DeviceCommand::Open(device("/test/initial")))
            .unwrap();
        for expected in [
            Observed::Opened("/test/initial".into()),
            Observed::Queried,
            Observed::Report(keyboard(None)),
            Observed::Report(abs_report(0, 0, NO_BUTTONS, 0)),
            Observed::Report(rel_report(0, 0, NO_BUTTONS, 0)),
        ] {
            assert_eq!(observed.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
        }
        // Open is blocked in its final neutral report. Later commands still queue,
        // even though their prerequisites are not yet true at submission time.
        queue.submit_output(absolute(0.5, 0.5)).unwrap();
        queue.release_all().unwrap();
        let close = queue.submit_device_command(DeviceCommand::Close).unwrap();
        let second_open = queue
            .submit_device_command(DeviceCommand::Open(device("/test/second")))
            .unwrap();
        let query = queue
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        let invalid_open = queue
            .submit_device_command(DeviceCommand::Open(device("/test/invalid")))
            .unwrap();
        unblock.send(()).unwrap();
        // No result collection was needed to enqueue any of the above commands.
        assert!(matches!(
            completion(&mut queue, reboot),
            Err(DeviceCommandFailure::Cancelled)
        ));
        for (id, expected) in [
            (first_open, DeviceCommandResult::Opened),
            (close, DeviceCommandResult::Closed),
            (second_open, DeviceCommandResult::Opened),
            (
                query,
                DeviceCommandResult::Status(HidStatus {
                    target: TargetStatus::Enumerated,
                    keyboard_leds: None,
                }),
            ),
        ] {
            assert_eq!(completion(&mut queue, id).unwrap(), expected);
        }
        assert!(matches!(
            completion(&mut queue, invalid_open),
            Err(DeviceCommandFailure::Cancelled)
        ));
        queue
            .submit_output(key(HidKey::A, ButtonState::Pressed))
            .unwrap();
        queue.request_shutdown();
        assert_eq!(
            queue.submit_device_command(DeviceCommand::Close),
            Err(DeviceCommandSubmitError::Stopping)
        );
        assert_stopped(&mut queue);
        let events = observed.try_iter().collect::<Vec<_>>();
        assert!(events.contains(&Observed::Opened("/test/second".into())));
        assert!(!events.contains(&Observed::Opened("/test/invalid".into())));
        assert!(events.contains(&Observed::Report(keyboard(Some(HidKey::A)))));
        assert!(!events.contains(&Observed::Report(abs_report(2048, 2048, NO_BUTTONS, 0))));
        // Close, the second Open, and shutdown each neutralize once. The old
        // release_all queued during the first Open must not add another report.
        assert_eq!(
            events
                .iter()
                .filter(|event| **event == Observed::Report(keyboard(None)))
                .count(),
            3
        );
        assert_eq!(events.last(), Some(&Observed::Dropped));
    }

    #[test]
    fn close_and_reboot_preserve_fifo_and_discard_later_input_when_closed() {
        for (command, expected) in [
            (DeviceCommand::Close, Observed::Closed),
            (DeviceCommand::Reboot, Observed::Rebooted),
        ] {
            let (mut queue, observed, unblock) = blocked_queue(4, None);
            queue
                .submit_output(key(HidKey::A, ButtonState::Pressed))
                .unwrap();
            assert_eq!(
                observed.recv_timeout(TEST_TIMEOUT).unwrap(),
                Observed::Report(keyboard(Some(HidKey::A)))
            );
            queue.submit_output(absolute(0.25, 0.5)).unwrap();
            let id = queue.submit_device_command(command).unwrap();
            queue
                .submit_output(key(HidKey::B, ButtonState::Pressed))
                .unwrap();
            unblock.send(()).unwrap();
            assert!(matches!(
                completion(&mut queue, id).unwrap(),
                DeviceCommandResult::Closed | DeviceCommandResult::RebootAcknowledged
            ));
            assert_eq!(
                observed.try_iter().collect::<Vec<_>>(),
                [
                    Observed::Report(abs_report(1024, 2048, NO_BUTTONS, 0)),
                    Observed::Report(keyboard(None)),
                    Observed::Report(abs_report(1024, 2048, NO_BUTTONS, 0)),
                    Observed::Report(rel_report(0, 0, NO_BUTTONS, 0)),
                    expected,
                ]
            );
            assert_eq!(lock_status(&queue.status).state, ManagerState::Closed);
            queue.request_shutdown();
            assert_stopped(&mut queue);
            assert_eq!(observed.try_iter().collect::<Vec<_>>(), [Observed::Dropped]);
        }
    }

    #[test]
    fn failed_motion_flush_before_commands_preserves_every_command_completion() {
        let (mut queue, observed, unblock) = blocked_queue(4, Some(2));
        queue.submit_output(absolute(0.0, 0.0)).unwrap();
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Report(abs_report(0, 0, NO_BUTTONS, 0))
        );
        queue.submit_output(absolute(0.5, 0.25)).unwrap();
        let first = queue
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        let second = queue
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        queue.request_shutdown();
        unblock.send(()).unwrap();
        assert!(matches!(
            notice(&mut queue),
            ManagerNotification::InputFailed { .. }
        ));
        for id in [first, second] {
            assert!(matches!(
                completion(&mut queue, id),
                Err(DeviceCommandFailure::Cancelled)
            ));
        }
        assert_stopped(&mut queue);
        // Both queries were cancelled after the preceding send failed.
        assert!(!observed.try_iter().any(|event| event == Observed::Queried));
    }

    #[test]
    fn status_query_is_a_motion_boundary_in_the_same_fifo() {
        let (mut queue, observed, unblock) = motion_fixture(4);
        queue.submit_output(absolute(0.25, 0.0)).unwrap();
        let id = queue
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        queue.submit_output(absolute(0.75, 0.0)).unwrap();
        queue.request_shutdown();
        unblock.send(()).unwrap();
        assert!(matches!(
            completion(&mut queue, id),
            Ok(DeviceCommandResult::Status(HidStatus {
                target: TargetStatus::Enumerated,
                keyboard_leds: None
            }))
        ));
        assert_stopped(&mut queue);
        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [
                Observed::Report(abs_report(1024, 0, NO_BUTTONS, 0)),
                Observed::Queried,
                Observed::Report(abs_report(3071, 0, NO_BUTTONS, 0)),
                Observed::Report(keyboard(None)),
                Observed::Report(abs_report(3071, 0, NO_BUTTONS, 0)),
                Observed::Report(rel_report(0, 0, NO_BUTTONS, 0)),
                Observed::Closed,
                Observed::Dropped,
            ]
        );
    }

    #[test]
    fn absent_target_waits_and_unsupported_status_still_requires_neutral_initialization() {
        for initial in [TargetStatus::NotEnumerated, TargetStatus::Unsupported] {
            let (mut queue, observed) = unopened_queue(FakeConfig {
                targets: [Ok(initial), Ok(TargetStatus::Enumerated)].into(),
                ..FakeConfig::default()
            });
            assert!(matches!(
                open(&mut queue, "/test/host"),
                DeviceCommandResult::Opened
            ));
            let mut expected = vec![Observed::Opened("/test/host".into()), Observed::Queried];
            if initial == TargetStatus::Unsupported {
                expected.extend([
                    Observed::Report(keyboard(None)),
                    Observed::Report(abs_report(0, 0, NO_BUTTONS, 0)),
                    Observed::Report(rel_report(0, 0, NO_BUTTONS, 0)),
                ]);
            } else {
                queue.submit_output(absolute(0.5, 0.5)).unwrap();
            }
            assert_eq!(observed.try_iter().collect::<Vec<_>>(), expected);
            let expected_state = if initial == TargetStatus::NotEnumerated {
                ManagerState::WaitingForTarget
            } else {
                ManagerState::Ready
            };
            assert_eq!(lock_status(&queue.status).state, expected_state);
            let id = queue
                .submit_device_command(DeviceCommand::QueryStatus)
                .unwrap();
            assert!(matches!(
                completion(&mut queue, id),
                Ok(DeviceCommandResult::Status(HidStatus {
                    target: TargetStatus::Enumerated,
                    keyboard_leds: None
                }))
            ));
            let mut expected = vec![Observed::Queried];
            if initial == TargetStatus::NotEnumerated {
                expected.extend([
                    Observed::Report(keyboard(None)),
                    Observed::Report(abs_report(0, 0, NO_BUTTONS, 0)),
                    Observed::Report(rel_report(0, 0, NO_BUTTONS, 0)),
                ]);
            }
            assert_eq!(observed.try_iter().collect::<Vec<_>>(), expected);
            queue
                .submit_output(key(HidKey::A, ButtonState::Pressed))
                .unwrap();
            assert_eq!(
                observed.recv_timeout(TEST_TIMEOUT).unwrap(),
                Observed::Report(keyboard(Some(HidKey::A)))
            );
            queue.request_shutdown();
            assert_stopped(&mut queue);
        }
    }

    #[test]
    fn failed_open_or_initialization_closes_and_can_retry_with_a_fresh_device() {
        for (config, neutralization) in [
            (
                FakeConfig {
                    open_error: Some(HidError::ConnectionFailed(HidConnectionError::Io(
                        io::ErrorKind::PermissionDenied.into(),
                    ))),
                    ..FakeConfig::default()
                },
                false,
            ),
            (
                FakeConfig {
                    targets: [Err(HidError::ConnectionFailed(HidConnectionError::Timeout))].into(),
                    ..FakeConfig::default()
                },
                false,
            ),
            (
                FakeConfig {
                    fail_on_send: Some(2),
                    ..FakeConfig::default()
                },
                true,
            ),
        ] {
            let (mut queue, observed) = unopened_queue(config);
            let id = queue
                .submit_device_command(DeviceCommand::Open(device("/test/old")))
                .unwrap();
            match completion(&mut queue, id) {
                Err(DeviceCommandFailure::Neutralization(_)) => assert!(neutralization),
                Err(DeviceCommandFailure::Backend(_)) => assert!(!neutralization),
                other => panic!("Expected setup failure: {other:?}"),
            }
            queue
                .submit_output(key(HidKey::A, ButtonState::Pressed))
                .unwrap();
            assert_eq!(lock_status(&queue.status).state, ManagerState::Failed);
            let first = observed.try_iter().collect::<Vec<_>>();
            assert_eq!(first.first(), Some(&Observed::Opened("/test/old".into())));
            if first.len() > 1 {
                assert_eq!(first.last(), Some(&Observed::Closed));
            }
            assert!(matches!(
                open(&mut queue, "/test/fresh"),
                DeviceCommandResult::Opened
            ));
            assert_eq!(
                observed.try_iter().collect::<Vec<_>>(),
                [
                    Observed::Opened("/test/fresh".into()),
                    Observed::Queried,
                    Observed::Report(keyboard(None)),
                    Observed::Report(abs_report(0, 0, NO_BUTTONS, 0)),
                    Observed::Report(rel_report(0, 0, NO_BUTTONS, 0))
                ]
            );
            queue.request_shutdown();
            assert_stopped(&mut queue);
        }
    }

    #[test]
    fn failed_input_cancels_queued_query_and_reopen_neutralizes_without_replaying_old_input() {
        let (mut queue, observed, unblock) = blocked_queue(8, Some(3));
        queue.submit_output(absolute(0.0, 0.0)).unwrap();
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Report(abs_report(0, 0, NO_BUTTONS, 0))
        );
        for event in [
            absolute(0.5, 0.25),
            key(HidKey::A, ButtonState::Pressed),
            key(HidKey::B, ButtonState::Pressed),
        ] {
            queue.submit_output(event).unwrap();
        }
        let query = queue
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        queue
            .submit_output(key(HidKey::A, ButtonState::Released))
            .unwrap();
        unblock.send(()).unwrap();
        assert!(matches!(
            notice(&mut queue),
            ManagerNotification::InputFailed { .. }
        ));
        assert!(matches!(
            completion(&mut queue, query),
            Err(DeviceCommandFailure::Cancelled)
        ));
        assert!(matches!(
            open(&mut queue, "/test/replugged"),
            DeviceCommandResult::Opened
        ));
        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [
                Observed::Report(abs_report(2048, 1024, NO_BUTTONS, 0)),
                Observed::Report(keyboard(Some(HidKey::A))),
                Observed::Closed,
                Observed::Opened("/test/replugged".into()),
                Observed::Queried,
                Observed::Report(keyboard(None)),
                Observed::Report(abs_report(2048, 1024, NO_BUTTONS, 0)),
                Observed::Report(rel_report(0, 0, NO_BUTTONS, 0))
            ]
        );
        queue
            .submit_output(key(HidKey::B, ButtonState::Pressed))
            .unwrap();
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Report(keyboard(Some(HidKey::B)))
        );
        queue.request_shutdown();
        assert_stopped(&mut queue);
    }

    #[test]
    fn reboot_discards_recovery_input_and_releases_but_keeps_device_commands() {
        for reboot_error in [
            None,
            Some(HidError::ConnectionFailed(HidConnectionError::Timeout)),
        ] {
            let fails = reboot_error.is_some();
            let (unblock, gate) = mpsc::channel();
            let (mut queue, observed) = unopened_queue(FakeConfig {
                reboot_error,
                reboot_gate: Some(gate),
                ..FakeConfig::default()
            });
            open(&mut queue, "/test/host");
            observed.try_iter().for_each(drop);
            let reboot = queue.submit_device_command(DeviceCommand::Reboot).unwrap();
            for expected in [
                Observed::Report(keyboard(None)),
                Observed::Report(abs_report(0, 0, NO_BUTTONS, 0)),
                Observed::Report(rel_report(0, 0, NO_BUTTONS, 0)),
                Observed::Rebooted,
            ] {
                assert_eq!(observed.recv_timeout(TEST_TIMEOUT).unwrap(), expected);
            }
            // The backend is now blocked inside reboot, after disconnect rotated
            // the generation. All of this input has the intermediate generation.
            queue
                .submit_output(key(HidKey::B, ButtonState::Pressed))
                .unwrap();
            let reopen = queue
                .submit_device_command(DeviceCommand::Open(device("/test/returned")))
                .unwrap();
            queue
                .submit_output(key(HidKey::C, ButtonState::Pressed))
                .unwrap();
            queue.release_all().unwrap();
            let query = queue
                .submit_device_command(DeviceCommand::QueryStatus)
                .unwrap();
            unblock.send(()).unwrap();
            let result = completion(&mut queue, reboot);
            if fails {
                assert!(matches!(result, Err(DeviceCommandFailure::Backend(_))));
            } else {
                assert!(matches!(
                    result,
                    Ok(DeviceCommandResult::RebootAcknowledged)
                ));
            }
            assert!(matches!(
                completion(&mut queue, reopen),
                Ok(DeviceCommandResult::Opened)
            ));
            assert!(matches!(
                completion(&mut queue, query),
                Ok(DeviceCommandResult::Status(HidStatus {
                    target: TargetStatus::Enumerated,
                    keyboard_leds: None
                }))
            ));
            // B reached a closed connection before Open; C and release_all were
            // queued behind Open and must be discarded after Ready rotates again.
            assert!(matches!(
                queue.poll_notification(),
                Some(ManagerNotification::InputRejected {
                    event: InputEvent::Key {
                        key: HidKey::B,
                        state: ButtonState::Pressed
                    },
                    reason: crate::hid_input::InputRejection::NotReady,
                })
            ));
            queue
                .submit_output(key(HidKey::D, ButtonState::Pressed))
                .unwrap();
            queue.request_shutdown();
            assert_stopped(&mut queue);
            let output = observed.try_iter().collect::<Vec<_>>();
            assert!(output.contains(&Observed::Opened("/test/returned".into())));
            assert!(output.contains(&Observed::Report(keyboard(Some(HidKey::D)))));
            for stale in [HidKey::B, HidKey::C] {
                assert!(!output.contains(&Observed::Report(keyboard(Some(stale)))));
            }
            // Reopen and shutdown neutralize once each. The stale release is skipped.
            assert_eq!(
                output
                    .iter()
                    .filter(|event| **event == Observed::Report(keyboard(None)))
                    .count(),
                2
            );
        }
    }

    #[test]
    fn healthy_command_rejections_preserve_already_queued_input_and_releases() {
        let (mut queue, observed, unblock) = blocked_ready_queue(
            8,
            FakeConfig {
                targets: [
                    Ok(TargetStatus::Enumerated),
                    Err(HidError::Rejected { status: 0xe5 }),
                ]
                .into(),
                ..FakeConfig::default()
            },
        );
        queue.submit_output(absolute(0.0, 0.0)).unwrap();
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Report(abs_report(0, 0, NO_BUTTONS, 0))
        );
        let duplicate = queue
            .submit_device_command(DeviceCommand::Open(device("/test/duplicate")))
            .unwrap();
        let query = queue
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        queue
            .submit_output(key(HidKey::A, ButtonState::Pressed))
            .unwrap();
        queue.release_all().unwrap();
        queue.request_shutdown();
        unblock.send(()).unwrap();
        assert!(matches!(
            completion(&mut queue, duplicate),
            Err(DeviceCommandFailure::Cancelled)
        ));
        assert!(matches!(
            completion(&mut queue, query),
            Err(DeviceCommandFailure::Backend(HidError::Rejected { .. }))
        ));
        assert_stopped(&mut queue);
        let output = observed.try_iter().collect::<Vec<_>>();
        assert!(output.contains(&Observed::Report(keyboard(Some(HidKey::A)))));
        // Explicit release_all and shutdown both execute on the healthy connection.
        assert_eq!(
            output
                .iter()
                .filter(|event| **event == Observed::Report(keyboard(None)))
                .count(),
            2
        );
    }

    #[test]
    fn uncertain_reboot_is_not_retried_and_requires_a_fresh_open() {
        let (mut queue, observed) = unopened_queue(FakeConfig {
            reboot_error: Some(HidError::ConnectionFailed(HidConnectionError::Timeout)),
            ..FakeConfig::default()
        });
        open(&mut queue, "/test/host");
        observed.try_iter().for_each(drop);
        let id = queue.submit_device_command(DeviceCommand::Reboot).unwrap();
        assert!(matches!(
            completion(&mut queue, id),
            Err(DeviceCommandFailure::Backend(HidError::ConnectionFailed(
                HidConnectionError::Timeout
            )))
        ));
        queue.submit_output(absolute(0.5, 0.5)).unwrap();
        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [
                Observed::Report(keyboard(None)),
                Observed::Report(abs_report(0, 0, NO_BUTTONS, 0)),
                Observed::Report(rel_report(0, 0, NO_BUTTONS, 0)),
                Observed::Rebooted
            ]
        );
        open(&mut queue, "/test/returned");
        queue.request_shutdown();
        assert_stopped(&mut queue);
    }

    #[test]
    fn target_queries_preserve_healthy_connection_and_discard_input_when_target_is_absent() {
        let (mut queue, observed, unblock) = blocked_ready_queue(
            8,
            FakeConfig {
                targets: [
                    Ok(TargetStatus::Enumerated),
                    Err(HidError::Rejected { status: 0xe5 }),
                    Ok(TargetStatus::NotEnumerated),
                    Ok(TargetStatus::Enumerated),
                    Err(HidError::ConnectionFailed(HidConnectionError::Timeout)),
                ]
                .into(),
                ..FakeConfig::default()
            },
        );
        let id = queue
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        assert!(matches!(
            completion(&mut queue, id),
            Err(DeviceCommandFailure::Backend(HidError::Rejected {
                status: 0xe5
            }))
        ));
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Queried
        );
        queue
            .submit_output(key(HidKey::A, ButtonState::Pressed))
            .unwrap();
        assert_eq!(
            observed.recv_timeout(TEST_TIMEOUT).unwrap(),
            Observed::Report(keyboard(Some(HidKey::A)))
        );
        let id = queue
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        // These are accepted before the query runs, but must be discarded once
        // it reports TARGET absent. They cannot cross the next ready transition.
        queue
            .submit_output(key(HidKey::B, ButtonState::Pressed))
            .unwrap();
        queue.submit_output(absolute(1.0, 1.0)).unwrap();
        unblock.send(()).unwrap();
        assert!(matches!(
            completion(&mut queue, id),
            Ok(DeviceCommandResult::Status(HidStatus {
                target: TargetStatus::NotEnumerated,
                keyboard_leds: None
            }))
        ));
        queue
            .submit_output(key(HidKey::B, ButtonState::Pressed))
            .unwrap();
        let id = queue
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        assert!(matches!(
            completion(&mut queue, id),
            Ok(DeviceCommandResult::Status(HidStatus {
                target: TargetStatus::Enumerated,
                keyboard_leds: None
            }))
        ));
        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [
                Observed::Queried,
                Observed::Queried,
                Observed::Report(keyboard(None)),
                Observed::Report(abs_report(0, 0, NO_BUTTONS, 0)),
                Observed::Report(rel_report(0, 0, NO_BUTTONS, 0))
            ]
        );
        let id = queue
            .submit_device_command(DeviceCommand::QueryStatus)
            .unwrap();
        assert!(matches!(
            completion(&mut queue, id),
            Err(DeviceCommandFailure::Backend(HidError::ConnectionFailed(
                HidConnectionError::Timeout
            )))
        ));
        assert_eq!(
            observed.try_iter().collect::<Vec<_>>(),
            [Observed::Queried, Observed::Closed]
        );
        queue.submit_output(absolute(0.5, 0.5)).unwrap();
        queue.request_shutdown();
        assert_stopped(&mut queue);
    }

    #[test]
    fn failed_neutralization_still_closes_and_prevents_reboot_on_unusable_connection() {
        for command in [DeviceCommand::Close, DeviceCommand::Reboot] {
            let (mut queue, observed) = unopened_queue(FakeConfig {
                fail_on_send: Some(4),
                ..FakeConfig::default()
            });
            open(&mut queue, "/test/host");
            observed.try_iter().for_each(drop);
            let id = queue.submit_device_command(command).unwrap();
            assert!(matches!(
                completion(&mut queue, id),
                Err(DeviceCommandFailure::Neutralization(
                    HidError::ConnectionFailed(HidConnectionError::Disconnected)
                ))
            ));
            assert_eq!(
                observed.try_iter().collect::<Vec<_>>(),
                [Observed::Report(keyboard(None)), Observed::Closed]
            );
            queue.request_shutdown();
            assert_stopped(&mut queue);
            assert_eq!(observed.try_iter().collect::<Vec<_>>(), [Observed::Dropped]);
        }
    }

    #[test]
    fn dropping_owner_joins_worker_and_releases_transport() {
        let (sender, observed) = mpsc::channel();
        let queue =
            ThreadedOutputQueue::spawn(FakeTransport::new(sender, FakeConfig::default())).unwrap();
        drop(queue);
        assert_eq!(observed.try_iter().collect::<Vec<_>>(), [Observed::Dropped]);
    }
}
