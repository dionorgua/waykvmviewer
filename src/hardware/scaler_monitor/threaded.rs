use super::schedule::{IDLE_SLICE, Operation, Refresh, Schedule};
use super::{
    ScalerMonitorState as State, ScalerMonitorStatus, ScalerMonitorSubmitError as SubmitError,
};
use crate::{
    device::Device,
    hardware::{ScalerBackend, scaler::ScalerError},
};
use crossbeam_channel::{Receiver, Sender, TryRecvError, TrySendError, bounded, select_biased};
use std::{
    io,
    sync::{Arc, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::Instant,
};

const COMMAND_CAPACITY: usize = 16;

enum Command {
    Open(Device),
    Close,
}

struct Shared {
    status: ScalerMonitorStatus,
    notification_pending: bool,
    pending_refresh: Option<u64>,
    wakeup: Option<Box<dyn Fn() + Send>>,
}

impl Shared {
    fn new() -> Self {
        Self {
            status: ScalerMonitorStatus::default(),
            notification_pending: true,
            pending_refresh: None,
            wakeup: None,
        }
    }

    fn stopping(&self) -> bool {
        matches!(self.status.state, State::Stopping | State::Stopped)
    }

    fn changed(&mut self) {
        self.notification_pending = true;
        if let Some(wakeup) = &self.wakeup {
            wakeup();
        }
    }

    /// Recheck shutdown under the same lock that guards sample publication.
    fn publish(&mut self, update: impl FnOnce(&mut ScalerMonitorStatus)) {
        if !self.stopping() {
            update(&mut self.status);
            self.changed();
        }
    }
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Nonblocking handle to one owned scaler worker. Starts closed.
///
/// Lifecycle commands are FIFO and bounded to 16 entries. Refresh hints use a
/// separate coalescing slot. Notifications coalesce to the latest entire snapshot
/// (including health/error), not an ordered event history. A slow consumer never
/// blocks the worker or builds an update backlog; intermediate states may be
/// skipped. Retained samples carry their connection generation and sample time.
///
/// Validated opening schedules an immediate query. Change hints refresh status
/// after a fixed 250 ms coalescing window. Idle health uses one signal check ten
/// seconds after the last command response; there is no periodic source poll.
/// Idle receives wait at most 100 ms before checking commands/shutdown. Backend
/// open/query durations are configured on the supplied backend. No overlapping
/// device operations, automatic discovery, reconnect, or transaction replay.
///
/// Drop joins the worker. Keep Drop off the input thread until Stopped is reported;
/// an in-flight backend call cannot be forcibly cancelled. Cached-status locks
/// protect only short memory operations, never hardware I/O.
pub struct ThreadedScalerMonitor {
    commands: Option<Sender<Command>>,
    refresh: Sender<()>,
    shutdown: Option<Sender<()>>,
    shared: Arc<Mutex<Shared>>,
    worker: Option<JoinHandle<()>>,
}

impl ThreadedScalerMonitor {
    pub fn spawn<B: ScalerBackend + Send + 'static>(backend: B) -> io::Result<Self> {
        let (commands, receive_commands) = bounded(COMMAND_CAPACITY);
        let (refresh, receive_refresh) = bounded(1);
        let (shutdown, receive_shutdown) = bounded(1);
        let shared = Arc::new(Mutex::new(Shared::new()));
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("scaler".into())
            .spawn(move || {
                // Declared first so backend resources drop before Stopped, even on panic.
                let _completion = Completion(Arc::clone(&worker_shared));
                Worker {
                    backend,
                    schedule: Schedule::default(),
                    shared: worker_shared,
                }
                .run(receive_commands, receive_refresh, receive_shutdown);
            })?;
        Ok(Self {
            commands: Some(commands),
            refresh,
            shutdown: Some(shutdown),
            shared,
            worker: Some(worker),
        })
    }

    fn submit(&self, command: Command) -> Result<(), SubmitError> {
        let shared = lock(&self.shared);
        match shared.status.state {
            State::Stopped => return Err(SubmitError::WorkerUnavailable),
            State::Stopping => return Err(SubmitError::Stopping),
            _ => {}
        }
        let sender = self.commands.as_ref().ok_or(SubmitError::Stopping)?;
        sender.try_send(command).map_err(|error| match error {
            TrySendError::Full(_) => SubmitError::QueueFull,
            TrySendError::Disconnected(_) => SubmitError::WorkerUnavailable,
        })
    }

    /// Enqueue a selected endpoint. Valid while Closed/Failed; an execution-time
    /// duplicate-open rejection preserves the active connection and cached sample.
    pub fn open(&mut self, device: Device) -> Result<(), SubmitError> {
        self.submit(Command::Open(device))
    }

    /// Enqueue closure after earlier lifecycle commands. Retains identity/sample.
    pub fn close(&mut self) -> Result<(), SubmitError> {
        self.submit(Command::Close)
    }

    /// Best-effort, coalesced refresh for the currently ready connection only.
    pub fn request_refresh(&self) {
        let mut shared = lock(&self.shared);
        if shared.status.state == State::Ready {
            // Replace a stale hint even if its wake slot is still full.
            shared.pending_refresh = Some(shared.status.generation);
            let _ = self.refresh.try_send(());
        }
    }

    /// Read cached state without performing device I/O or consuming notifications.
    pub fn current_status(&self) -> ScalerMonitorStatus {
        lock(&self.shared).status.clone()
    }

    /// Take the latest changed snapshot. Health transitions and data may coalesce;
    /// use current_status() for authoritative state, not counts of notifications.
    pub fn poll_notification(&mut self) -> Option<ScalerMonitorStatus> {
        let mut shared = lock(&self.shared);
        if !shared.notification_pending {
            return None;
        }
        shared.notification_pending = false;
        Some(shared.status.clone())
    }

    /// The callback runs under a short cache lock. It must only signal, return
    /// immediately, and never panic or reenter this monitor. Wakes on registration
    /// when a notification is already pending, including terminal states.
    pub fn set_wakeup_callback(&mut self, wakeup: impl Fn() + Send + 'static) {
        let mut shared = lock(&self.shared);
        shared.wakeup = Some(Box::new(wakeup));
        if shared.notification_pending {
            shared.changed();
        }
    }

    /// Register an application wake channel; sending never blocks, even if full.
    pub fn set_wakeup(&mut self, wakeup: Sender<()>) {
        self.set_wakeup_callback(move || {
            let _ = wakeup.try_send(());
        });
    }

    /// Immediately suppress further operation results and reject submissions.
    /// Queued commands are cancelled. Stopped follows backend/resource cleanup,
    /// without requiring the application to consume any notification.
    pub fn request_shutdown(&mut self) {
        {
            let mut shared = lock(&self.shared);
            if !shared.stopping() {
                shared.status.state = State::Stopping;
                shared.changed();
            }
        }
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.try_send(());
        }
        self.commands.take();
    }
}

impl Drop for ThreadedScalerMonitor {
    fn drop(&mut self) {
        self.request_shutdown();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            log::error!("Scaler worker panicked");
        }
    }
}

struct Completion(Arc<Mutex<Shared>>);

impl Drop for Completion {
    fn drop(&mut self) {
        let mut shared = lock(&self.0);
        if thread::panicking() {
            shared.status.last_error = Some(Arc::new(ScalerError::Io(io::Error::other(
                "Scaler worker panicked",
            ))));
        }
        shared.status.state = State::Stopped;
        shared.changed();
    }
}

struct Worker<B> {
    backend: B,
    schedule: Schedule,
    shared: Arc<Mutex<Shared>>,
}

impl<B: ScalerBackend> Worker<B> {
    fn stopping(&self) -> bool {
        lock(&self.shared).stopping()
    }

    fn handle(&mut self, command: Command, now: Instant) {
        if self.stopping() {
            return;
        }
        match command {
            Command::Open(device) => {
                {
                    let mut shared = lock(&self.shared);
                    if shared.stopping() {
                        return;
                    }
                    if !matches!(shared.status.state, State::Closed | State::Failed) {
                        shared.publish(|status| {
                            status.last_error = Some(Arc::new(ScalerError::InvalidRequest(
                                "Scaler connection is already open".into(),
                            )))
                        });
                        return;
                    }
                    shared.pending_refresh = None;
                    shared.publish(|status| {
                        status.generation = status.generation.wrapping_add(1);
                        status.state = State::Opening;
                        status.last_error = None;
                    });
                }
                self.schedule.stop();
                match self.backend.open(&device) {
                    Ok(()) => {
                        let Some(identity) = self.backend.identity().cloned() else {
                            self.failed(ScalerError::Protocol(
                                "Open succeeded without identity".into(),
                            ));
                            return;
                        };
                        lock(&self.shared).publish(|status| {
                            status.identity = Some(identity);
                            status.state = State::Ready;
                            status.last_error = None;
                        });
                        self.schedule.opened(now);
                    }
                    Err(error) => self.failed(error),
                }
            }
            Command::Close => {
                self.schedule.stop();
                self.backend.close();
                lock(&self.shared).publish(|status| {
                    status.state = State::Closed;
                    status.last_error = None;
                });
            }
        }
    }

    fn failed(&mut self, error: ScalerError) {
        self.schedule.stop();
        self.backend.close();
        lock(&self.shared).publish(|status| {
            status.state = State::Failed;
            status.last_error = Some(Arc::new(error));
        });
    }

    fn refresh(&mut self, generation: u64) {
        let shared = lock(&self.shared);
        if shared.status.state == State::Ready && generation == shared.status.generation {
            self.schedule.request(Instant::now(), Refresh::Source);
        }
    }

    fn take_refresh(&mut self) {
        let generation = lock(&self.shared).pending_refresh.take();
        if let Some(generation) = generation {
            self.refresh(generation);
        }
    }

    fn publish_cached(&self) {
        if let Some(sample) = self.backend.status().cloned() {
            lock(&self.shared).publish(|status| status.set_sample(sample));
        }
    }

    fn query(&mut self, kind: Refresh) {
        let result = match kind {
            Refresh::Source => self.backend.refresh().map(|()| true),
            Refresh::Pending => self.backend.refresh_pending(),
        }
        .and_then(|responded| {
            self.backend
                .status()
                .cloned()
                .map(|sample| (sample, responded))
                .ok_or_else(|| {
                    ScalerError::Protocol("Refresh succeeded without scaler status".into())
                })
        });
        let completed = Instant::now();
        if self.stopping() {
            return;
        }
        let changed = matches!(&result, Err(ScalerError::ChangedDuringQuery));
        let responded = matches!(
            &result,
            Ok((_, true)) | Err(ScalerError::ChangedDuringQuery | ScalerError::Rejected(_))
        );
        self.schedule.queried(completed, changed, responded);
        match result {
            Ok((sample, responded)) => lock(&self.shared).publish(|status| {
                status.set_sample(sample);
                if responded {
                    status.last_error = None;
                }
            }),
            Err(error @ (ScalerError::ChangedDuringQuery | ScalerError::Rejected(_))) => {
                self.publish_cached();
                lock(&self.shared).publish(|status| status.last_error = Some(Arc::new(error)));
            }
            Err(error) => self.failed(error),
        }
    }

    fn heartbeat(&mut self) {
        let result = self.backend.check_signal();
        let completed = Instant::now();
        if self.stopping() {
            return;
        }
        match result {
            Ok(_) => {
                self.schedule.responded(completed);
                self.publish_cached();
                lock(&self.shared).publish(|status| status.last_error = None);
                // Usually a no-op. A changed signal or earlier rejected refresh
                // leaves targeted work in the backend, without another 0LS read.
                self.schedule.changed(completed);
            }
            Err(error @ ScalerError::Rejected(_)) => {
                self.schedule.responded(completed);
                self.publish_cached();
                lock(&self.shared).publish(|status| status.last_error = Some(Arc::new(error)));
            }
            Err(error) => self.failed(error),
        }
    }

    fn receive_change(&mut self, now: Instant) {
        let Some(deadline) = self.schedule.deadline() else {
            return;
        };
        let timeout = deadline.saturating_duration_since(now).min(IDLE_SLICE);
        if timeout.is_zero() {
            return;
        }
        let result = self.backend.wait_for_change(timeout);
        if self.stopping() {
            return;
        }
        match result {
            Ok(Some(_)) => {
                // Notifications never postpone the command-response heartbeat.
                self.publish_cached();
                self.schedule.changed(Instant::now());
            }
            Ok(None) => {}
            Err(error) => self.failed(error),
        }
    }

    fn run(mut self, commands: Receiver<Command>, refresh: Receiver<()>, shutdown: Receiver<()>) {
        // The worker owns even a backend supplied in an already-open state.
        self.backend.close();
        loop {
            if self.stopping() {
                break;
            }
            let handled = match commands.try_recv() {
                Ok(command) => {
                    self.handle(command, Instant::now());
                    true
                }
                Err(TryRecvError::Disconnected) => break,
                Err(TryRecvError::Empty) => false,
            };
            if refresh.try_recv().is_ok() {
                self.take_refresh();
            }
            if self.stopping() {
                break;
            }
            let now = Instant::now();
            if let Some(operation) = self.schedule.due(now) {
                match operation {
                    Operation::Refresh(kind) => self.query(kind),
                    Operation::CheckSignal => self.heartbeat(),
                }
                continue;
            }
            if handled {
                continue;
            }
            if self.schedule.deadline().is_some() {
                self.receive_change(now);
                continue;
            }
            // Closed/failed workers sleep on control requests.
            let timer = self
                .schedule
                .deadline()
                .map(crossbeam_channel::at)
                .unwrap_or_else(crossbeam_channel::never);
            select_biased! {
                recv(shutdown) -> _ => break,
                recv(commands) -> command => match command {
                    Ok(command) => self.handle(command, Instant::now()),
                    Err(_) => break,
                },
                recv(refresh) -> hint => if hint.is_ok() { self.take_refresh(); },
                recv(timer) -> _ => {},
            }
        }
        self.backend.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        device::{Subsystem, UsbId, UsbIdentity},
        hardware::scaler::{
            ScalerChange, ScalerDimensions, ScalerIdentity, ScalerInput, ScalerInputDescriptor,
            ScalerInputSignal, ScalerSignalCheck, ScalerSignalObservation, ScalerStatus,
        },
    };
    use std::{collections::VecDeque, path::PathBuf, time::Duration};

    const WAIT: Duration = Duration::from_secs(5);
    const INPUTS: &[ScalerInputDescriptor] = &[ScalerInputDescriptor {
        id: ScalerInput(3),
        name: "HDMI",
    }];

    fn sample(width: u16) -> ScalerStatus {
        ScalerStatus {
            selected_input: ScalerInput(3),
            signal: Some(ScalerSignalObservation {
                present: true,
                sampled_at: Instant::now(),
            }),
            input_dimensions: Some(ScalerDimensions {
                width,
                height: 1080,
            }),
            vertical_hz: Some(60.0),
            output_timing: None,
            geometry: None,
            sampled_at: Instant::now(),
        }
    }

    fn device(path: &str) -> Device {
        Device {
            subsystem: Subsystem::Tty,
            devnode: path.into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x1ce2,
                    product_id: 2,
                },
                syspath: "/sys/test-extron".into(),
                link_speed_kbps: None,
            }),
            name: None,
        }
    }

    #[derive(Debug, PartialEq, Eq, Clone)]
    enum Call {
        Open(PathBuf),
        Query,
        CheckSignal,
        RefreshPending,
        Wait(Duration),
        Close,
        Dropped,
    }

    enum Reply<T> {
        Value(Result<T, ScalerError>),
        Gate {
            entered: Sender<()>,
            release: Receiver<Result<T, ScalerError>>,
        },
        Panic,
    }

    impl<T> Reply<T> {
        fn finish(self) -> Result<T, ScalerError> {
            match self {
                Self::Value(value) => value,
                Self::Gate { entered, release } => {
                    entered.try_send(()).unwrap();
                    release
                        .recv_timeout(WAIT)
                        .expect("Test did not release backend operation")
                }
                Self::Panic => panic!("Simulated scaler backend panic"),
            }
        }
    }

    #[derive(Default)]
    struct Script {
        opens: VecDeque<Reply<()>>,
        queries: VecDeque<Reply<ScalerStatus>>,
        checks: VecDeque<Reply<ScalerSignalCheck>>,
        pending: VecDeque<Reply<bool>>,
        calls: Vec<Call>,
    }

    #[derive(Clone)]
    struct Control {
        script: Arc<Mutex<Script>>,
        changes: Sender<Result<Option<ScalerChange>, ScalerError>>,
    }

    impl Control {
        fn record(&self, call: Call) {
            self.script.lock().unwrap().calls.push(call);
        }
        fn queries(&self, replies: impl IntoIterator<Item = Reply<ScalerStatus>>) {
            self.script.lock().unwrap().queries.extend(replies);
        }
    }

    struct Backend {
        control: Control,
        changes: Receiver<Result<Option<ScalerChange>, ScalerError>>,
        identity: Option<ScalerIdentity>,
        status: Option<ScalerStatus>,
    }

    impl Drop for Backend {
        fn drop(&mut self) {
            self.control.record(Call::Dropped);
        }
    }

    impl ScalerBackend for Backend {
        fn open(&mut self, device: &Device) -> Result<(), ScalerError> {
            self.control.record(Call::Open(device.devnode.clone()));
            let reply = self.control.script.lock().unwrap().opens.pop_front();
            if let Some(reply) = reply {
                reply.finish()?;
            }
            self.identity = Some(ScalerIdentity {
                model: "Test scaler".into(),
                part_number: "test-part".into(),
                firmware: "1.0".into(),
                inputs: INPUTS,
            });
            Ok(())
        }
        fn identity(&self) -> Option<&ScalerIdentity> {
            self.identity.as_ref()
        }
        fn status(&self) -> Option<&ScalerStatus> {
            self.status.as_ref()
        }
        fn refresh(&mut self) -> Result<(), ScalerError> {
            self.control.record(Call::Query);
            let reply = self.control.script.lock().unwrap().queries.pop_front();
            self.status = Some(
                reply
                    .unwrap_or_else(|| Reply::Value(Ok(sample(1920))))
                    .finish()?,
            );
            Ok(())
        }
        fn refresh_pending(&mut self) -> Result<bool, ScalerError> {
            self.control.record(Call::RefreshPending);
            let reply = self.control.script.lock().unwrap().pending.pop_front();
            if let Some(reply) = reply {
                reply.finish()
            } else {
                self.refresh().map(|()| true)
            }
        }
        fn check_signal(&mut self) -> Result<ScalerSignalCheck, ScalerError> {
            self.control.record(Call::CheckSignal);
            let reply = self.control.script.lock().unwrap().checks.pop_front();
            let result = if let Some(reply) = reply {
                reply.finish()?
            } else {
                ScalerSignalCheck {
                    signal: self.status.as_ref().and_then(|status| {
                        status.signal.map(|signal| ScalerInputSignal {
                            input: status.selected_input,
                            present: signal.present,
                        })
                    }),
                    sampled_at: Instant::now(),
                }
            };
            if let Some(status) = &mut self.status
                && let Some(signal) = result.signal
            {
                status.signal = Some(ScalerSignalObservation {
                    present: signal.present,
                    sampled_at: result.sampled_at,
                });
            }
            Ok(result)
        }
        fn wait_for_change(
            &mut self,
            timeout: Duration,
        ) -> Result<Option<ScalerChange>, ScalerError> {
            self.control.record(Call::Wait(timeout));
            self.changes.recv_timeout(timeout).unwrap_or(Ok(None))
        }
        fn close(&mut self) {
            self.control.record(Call::Close);
            self.identity = None;
            self.status = None;
        }
    }

    fn backend() -> (Backend, Control) {
        let (send, receive) = bounded(4);
        let control = Control {
            script: Arc::new(Mutex::new(Script::default())),
            changes: send,
        };
        (
            Backend {
                control: control.clone(),
                changes: receive,
                identity: None,
                status: None,
            },
            control,
        )
    }

    fn worker() -> (Worker<Backend>, Control) {
        let (backend, control) = backend();
        (
            Worker {
                backend,
                schedule: Schedule::default(),
                shared: Arc::new(Mutex::new(Shared::new())),
            },
            control,
        )
    }

    fn snapshot(worker: &Worker<Backend>) -> ScalerMonitorStatus {
        lock(&worker.shared).status.clone()
    }

    fn wakeup(monitor: &mut ThreadedScalerMonitor) -> Receiver<()> {
        let (sender, receiver) = bounded(1);
        monitor.set_wakeup(sender);
        receiver
    }

    fn await_status(
        monitor: &ThreadedScalerMonitor,
        wakeup: &Receiver<()>,
        predicate: impl Fn(&ScalerMonitorStatus) -> bool,
    ) {
        let deadline = Instant::now() + WAIT;
        while !predicate(&monitor.current_status()) {
            wakeup
                .recv_deadline(deadline)
                .expect("No scaler worker progress before deadline");
        }
    }

    #[test]
    fn open_query_failure_and_reopen_retain_tagged_sample_without_merging() {
        let (mut worker, control) = worker();
        worker.handle(Command::Open(device("first")), Instant::now());
        assert_eq!(snapshot(&worker).state, State::Ready);
        assert!(snapshot(&worker).latest.is_none());
        assert!(worker.schedule.due(Instant::now()).is_some());
        let first = sample(1920);
        control.queries([
            Reply::Value(Ok(first.clone())),
            Reply::Value(Err(ScalerError::Timeout)),
        ]);
        worker.query(Refresh::Source);
        let retained = snapshot(&worker).latest.unwrap();
        assert_eq!(retained.status, first);
        worker.query(Refresh::Source);
        let failed = snapshot(&worker);
        assert_eq!(failed.state, State::Failed);
        assert_eq!(failed.latest, Some(retained.clone()));
        assert!(failed.identity.is_some());
        assert!(matches!(
            failed.last_error.as_deref(),
            Some(ScalerError::Timeout)
        ));
        assert_eq!(worker.schedule.deadline(), None);
        assert_eq!(
            control.script.lock().unwrap().calls.last(),
            Some(&Call::Close)
        );
        worker.handle(Command::Open(device("renumbered")), Instant::now());
        let reopened = snapshot(&worker);
        assert_ne!(reopened.generation, retained.generation);
        assert_eq!(reopened.latest, Some(retained));
        assert!(reopened.last_error.is_none());
        let mut absent = sample(0);
        absent.input_dimensions = None;
        absent.signal.as_mut().unwrap().present = false;
        absent.vertical_hz = None;
        control.queries([Reply::Value(Ok(absent.clone()))]);
        worker.query(Refresh::Source);
        let latest = snapshot(&worker).latest.unwrap();
        assert_eq!(latest.generation, reopened.generation);
        assert_eq!(latest.status, absent);
    }

    #[test]
    fn valid_rejections_and_changing_snapshots_do_not_retire_usable_connection() {
        let (mut worker, control) = worker();
        worker.handle(Command::Open(device("first")), Instant::now());
        worker.query(Refresh::Source);
        let latest = snapshot(&worker).latest;
        control.queries([
            Reply::Value(Err(ScalerError::ChangedDuringQuery)),
            Reply::Value(Err(ScalerError::Rejected(22))),
        ]);
        for _ in 0..2 {
            worker.query(Refresh::Source);
            assert_eq!(snapshot(&worker).state, State::Ready);
            assert_eq!(snapshot(&worker).latest, latest);
            assert!(snapshot(&worker).last_error.is_some());
            assert!(worker.schedule.deadline().unwrap() > Instant::now());
        }
        assert!(!control.script.lock().unwrap().calls.contains(&Call::Close));
        worker.query(Refresh::Source);
        assert!(snapshot(&worker).last_error.is_none());
    }

    #[test]
    fn heartbeat_publishes_signal_freshness_without_a_source_query() {
        let (mut worker, control) = worker();
        worker.handle(Command::Open(device("first")), Instant::now());
        worker.query(Refresh::Source);
        let mut before = snapshot(&worker).latest.unwrap().status;
        control.script.lock().unwrap().calls.clear();
        control
            .script
            .lock()
            .unwrap()
            .pending
            .push_back(Reply::Value(Ok(false)));
        worker.heartbeat();
        let after = snapshot(&worker).latest.unwrap().status;
        assert!(after.signal.unwrap().sampled_at >= before.signal.unwrap().sampled_at);
        before.signal = after.signal;
        assert_eq!(after, before);
        worker.query(Refresh::Pending);
        let script = control.script.lock().unwrap();
        assert_eq!(script.calls, vec![Call::CheckSignal, Call::RefreshPending]);
        assert_eq!(snapshot(&worker).latest.unwrap().status, after);
        assert!(!worker.schedule.refresh_pending());
    }

    #[test]
    fn no_op_pending_refresh_preserves_error_and_heartbeat_deadline() {
        let (mut worker, control) = worker();
        worker.handle(Command::Open(device("first")), Instant::now());
        worker.query(Refresh::Source);
        control.queries([Reply::Value(Err(ScalerError::Rejected(22)))]);
        worker.query(Refresh::Source);
        let deadline = worker.schedule.deadline();
        control
            .script
            .lock()
            .unwrap()
            .pending
            .push_back(Reply::Value(Ok(false)));
        worker.query(Refresh::Pending);
        assert_eq!(worker.schedule.deadline(), deadline);
        assert!(matches!(
            snapshot(&worker).last_error.as_deref(),
            Some(ScalerError::Rejected(22))
        ));
    }

    #[test]
    fn heartbeat_rejection_keeps_connection_and_failure_retires_it() {
        let (mut worker, control) = worker();
        worker.handle(Command::Open(device("first")), Instant::now());
        worker.query(Refresh::Source);
        let retained = snapshot(&worker).latest;
        control.script.lock().unwrap().checks.extend([
            Reply::Value(Err(ScalerError::Rejected(22))),
            Reply::Value(Err(ScalerError::Timeout)),
        ]);
        worker.heartbeat();
        assert_eq!(snapshot(&worker).state, State::Ready);
        assert_eq!(snapshot(&worker).latest, retained);
        assert!(matches!(
            snapshot(&worker).last_error.as_deref(),
            Some(ScalerError::Rejected(22))
        ));
        worker.heartbeat();
        assert_eq!(snapshot(&worker).state, State::Failed);
        assert_eq!(snapshot(&worker).latest, retained);
        assert!(matches!(
            snapshot(&worker).last_error.as_deref(),
            Some(ScalerError::Timeout)
        ));
        assert_eq!(worker.schedule.deadline(), None);
    }

    #[test]
    fn received_cache_updates_publish_without_reads_or_clearing_query_errors() {
        let (mut worker, control) = worker();
        worker.handle(Command::Open(device("first")), Instant::now());
        worker.query(Refresh::Source);
        let sampled_at = snapshot(&worker).latest.unwrap().status.sampled_at;
        control.queries([Reply::Value(Err(ScalerError::Rejected(22)))]);
        worker.query(Refresh::Source);
        worker.backend.status.as_mut().unwrap().signal = None;
        control
            .changes
            .try_send(Ok(Some(ScalerChange::Reconfigured)))
            .unwrap();
        let queries = control
            .script
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|call| **call == Call::Query)
            .count();
        worker.receive_change(Instant::now());
        let published = snapshot(&worker);
        let status = &published.latest.unwrap().status;
        assert!(status.signal.is_none());
        assert_eq!(status.sampled_at, sampled_at);
        assert!(matches!(
            published.last_error.as_deref(),
            Some(ScalerError::Rejected(22))
        ));
        assert_eq!(
            control
                .script
                .lock()
                .unwrap()
                .calls
                .iter()
                .filter(|call| **call == Call::Query)
                .count(),
            queries
        );
    }

    #[test]
    fn idle_errors_fail_connection_and_stale_refresh_cannot_affect_replacement() {
        let (mut worker, control) = worker();
        worker.handle(Command::Open(device("first")), Instant::now());
        worker.query(Refresh::Source);
        let old_generation = snapshot(&worker).generation;
        control
            .changes
            .try_send(Err(ScalerError::Disconnected))
            .unwrap();
        worker.receive_change(Instant::now());
        assert_eq!(snapshot(&worker).state, State::Failed);
        assert_eq!(worker.schedule.deadline(), None);
        worker.refresh(old_generation);
        assert!(!worker.schedule.refresh_pending());
        worker.handle(Command::Open(device("second")), Instant::now());
        worker.query(Refresh::Source);
        worker.refresh(old_generation);
        assert!(!worker.schedule.refresh_pending());
        worker.refresh(snapshot(&worker).generation);
        assert!(worker.schedule.refresh_pending());
        worker.handle(Command::Close, Instant::now());
        assert_eq!(snapshot(&worker).state, State::Closed);
        assert!(snapshot(&worker).latest.is_some());
        assert_eq!(worker.schedule.deadline(), None);
    }

    #[test]
    fn failed_open_closes_and_duplicate_open_performs_no_device_io() {
        let (mut worker, control) = worker();
        control
            .script
            .lock()
            .unwrap()
            .opens
            .push_back(Reply::Value(Err(ScalerError::IncompatibleDevice(
                "wrong part".into(),
            ))));
        worker.handle(Command::Open(device("wrong")), Instant::now());
        assert_eq!(snapshot(&worker).state, State::Failed);
        assert!(snapshot(&worker).identity.is_none());
        assert_eq!(
            control.script.lock().unwrap().calls.last(),
            Some(&Call::Close)
        );
        worker.handle(Command::Open(device("working")), Instant::now());
        let calls = control.script.lock().unwrap().calls.len();
        worker.handle(Command::Open(device("duplicate")), Instant::now());
        assert_eq!(control.script.lock().unwrap().calls.len(), calls);
        assert_eq!(snapshot(&worker).state, State::Ready);
        assert!(matches!(
            snapshot(&worker).last_error.as_deref(),
            Some(ScalerError::InvalidRequest(_))
        ));
    }

    #[test]
    fn slow_consumer_gets_latest_snapshot_without_unbounded_notification_history() {
        let (mut worker, _) = worker();
        worker.handle(Command::Open(device("first")), Instant::now());
        for _ in 0..1000 {
            worker.query(Refresh::Source);
        }
        let shared = lock(&worker.shared);
        assert!(shared.notification_pending);
        assert!(shared.status.latest.is_some());
        assert_eq!(shared.status.state, State::Ready);
    }

    #[test]
    fn full_command_queue_never_blocks_status_or_shutdown_and_late_result_is_discarded() {
        let (backend, control) = backend();
        let (entered, started) = bounded(1);
        let (release, proceed) = bounded(1);
        control.queries([Reply::Gate {
            entered,
            release: proceed,
        }]);
        let mut monitor = ThreadedScalerMonitor::spawn(backend).unwrap();
        let wakeup = wakeup(&mut monitor);
        monitor.open(device("first")).unwrap();
        started.recv_timeout(WAIT).unwrap();
        assert_eq!(monitor.current_status().state, State::Ready);
        assert!(monitor.current_status().latest.is_none());
        for _ in 0..COMMAND_CAPACITY {
            monitor.close().unwrap();
        }
        assert_eq!(monitor.close(), Err(SubmitError::QueueFull));
        monitor.request_refresh();
        monitor.request_shutdown();
        assert_eq!(monitor.current_status().state, State::Stopping);
        assert_eq!(monitor.close(), Err(SubmitError::Stopping));
        release.try_send(Ok(sample(1280))).unwrap();
        await_status(&monitor, &wakeup, |status| status.state == State::Stopped);
        assert!(monitor.current_status().latest.is_none());
        assert_eq!(monitor.close(), Err(SubmitError::WorkerUnavailable));
        let calls = &control.script.lock().unwrap().calls;
        assert_eq!(
            calls,
            &vec![
                Call::Close,
                Call::Open("first".into()),
                Call::Query,
                Call::Close,
                Call::Dropped
            ]
        );
    }

    #[test]
    fn event_refresh_runs_on_worker_and_does_not_wait_for_heartbeat() {
        let (backend, control) = backend();
        let first = sample(1920);
        let second = sample(1280);
        control.queries([
            Reply::Value(Ok(first.clone())),
            Reply::Value(Ok(second.clone())),
        ]);
        let mut monitor = ThreadedScalerMonitor::spawn(backend).unwrap();
        let wakeup = wakeup(&mut monitor);
        monitor.open(device("first")).unwrap();
        await_status(&monitor, &wakeup, |status| {
            status
                .latest
                .as_ref()
                .is_some_and(|sample| sample.status == first)
        });
        let changed_at = Instant::now();
        control
            .changes
            .try_send(Ok(Some(ScalerChange::Reconfigured)))
            .unwrap();
        await_status(&monitor, &wakeup, |status| {
            status
                .latest
                .as_ref()
                .is_some_and(|sample| sample.status == second)
        });
        assert!(changed_at.elapsed() < Duration::from_secs(2));
        monitor.request_shutdown();
        await_status(&monitor, &wakeup, |status| status.state == State::Stopped);
        assert_eq!(
            control.script.lock().unwrap().calls.last(),
            Some(&Call::Dropped)
        );
    }

    #[test]
    fn shutdown_during_open_suppresses_readiness_and_cancels_queued_open() {
        let (backend, control) = backend();
        let (entered, started) = bounded(1);
        let (release, proceed) = bounded(1);
        control.script.lock().unwrap().opens.push_back(Reply::Gate {
            entered,
            release: proceed,
        });
        let mut monitor = ThreadedScalerMonitor::spawn(backend).unwrap();
        let wakeup = wakeup(&mut monitor);
        monitor.open(device("first")).unwrap();
        started.recv_timeout(WAIT).unwrap();
        assert_eq!(monitor.current_status().state, State::Opening);
        monitor.open(device("cancelled")).unwrap();
        monitor.request_shutdown();
        release.try_send(Ok(())).unwrap();
        await_status(&monitor, &wakeup, |status| status.state == State::Stopped);
        assert!(monitor.current_status().identity.is_none());
        let script = control.script.lock().unwrap();
        assert!(!script.calls.contains(&Call::Query));
        assert!(!script.calls.contains(&Call::Open("cancelled".into())));
        assert_eq!(script.calls.last(), Some(&Call::Dropped));
    }

    #[test]
    fn notification_registration_and_shutdown_do_not_wait_for_consumer_progress() {
        let (backend, _) = backend();
        let mut monitor = ThreadedScalerMonitor::spawn(backend).unwrap();
        let (sender, wakeup) = bounded(1);
        sender.try_send(()).unwrap();
        monitor.set_wakeup(sender);
        wakeup.recv_timeout(WAIT).unwrap();
        assert_eq!(monitor.poll_notification().unwrap().state, State::Closed);
        assert!(monitor.poll_notification().is_none());
        monitor.request_shutdown();
        await_status(&monitor, &wakeup, |status| status.state == State::Stopped);
        assert_eq!(monitor.poll_notification().unwrap().state, State::Stopped);
    }

    #[test]
    fn stopping_snapshot_suppresses_every_late_operation_publication() {
        let mut shared = Shared::new();
        shared.status.state = State::Stopping;
        shared.publish(|status| {
            status.state = State::Ready;
            status.generation = 99;
        });
        assert_eq!(shared.status.state, State::Stopping);
        assert_eq!(shared.status.generation, 0);
    }

    #[test]
    fn backend_panic_releases_resources_before_terminal_snapshot() {
        let (backend, control) = backend();
        control.queries([Reply::Panic]);
        let mut monitor = ThreadedScalerMonitor::spawn(backend).unwrap();
        let wakeup = wakeup(&mut monitor);
        monitor.open(device("first")).unwrap();
        await_status(&monitor, &wakeup, |status| status.state == State::Stopped);
        assert!(matches!(
            monitor.current_status().last_error.as_deref(),
            Some(ScalerError::Io(_))
        ));
        assert_eq!(
            control.script.lock().unwrap().calls.last(),
            Some(&Call::Dropped)
        );
    }

    #[test]
    fn dropping_handle_joins_and_releases_backend_without_consuming_notifications() {
        let (backend, control) = backend();
        let backend: Box<dyn ScalerBackend + Send> = Box::new(backend);
        let monitor = ThreadedScalerMonitor::spawn(backend).unwrap();
        drop(monitor);
        assert_eq!(
            control.script.lock().unwrap().calls.last(),
            Some(&Call::Dropped)
        );
    }
}
