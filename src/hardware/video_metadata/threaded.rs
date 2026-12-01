//! One owner for metadata I/O and polling, with bounded nonblocking publication.

use super::schedule::PollSchedule;
use super::{
    VideoMetadata, VideoMetadataBackend, VideoMetadataError, VideoMetadataMonitor,
    VideoMetadataNotification, VideoMetadataState, VideoMetadataStatus, VideoMetadataSubmitError,
};
use crate::device::Device;
use crossbeam_channel::{
    Receiver, Sender, TryRecvError, TrySendError, at, bounded, never, select_biased,
};
use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Instant;

const COMMAND_CAPACITY: usize = 16;
const NOTIFICATION_CAPACITY: usize = 64;
// Open can publish Opening, Failed, and Failure. Reserve these slots before
// accepting each command. Five further slots cover a coalesced metadata update,
// an idle query failure, and panic/shutdown reporting without consumer progress.
const EVENTS_PER_COMMAND: usize = 3;
const RESERVED_NOTIFICATIONS: usize = 5;

enum Command {
    Open(Device),
    Close,
}

struct BurstHint {
    generation: u64,
    deadline: Instant,
}

struct Shared {
    status: VideoMetadataStatus,
    notifications: VecDeque<VideoMetadataNotification>,
    pending_commands: usize,
    stopping: bool,
    generation: u64,
    burst: Option<BurstHint>,
    wakeup: Option<Box<dyn Fn() + Send>>,
}

impl Shared {
    fn new() -> Self {
        Self {
            status: VideoMetadataStatus::default(),
            notifications: VecDeque::from([VideoMetadataNotification::StateChanged(
                VideoMetadataState::Closed,
            )]),
            pending_commands: 0,
            stopping: false,
            generation: 0,
            burst: None,
            wakeup: None,
        }
    }

    fn wake(&self) {
        if let Some(wakeup) = &self.wakeup {
            wakeup();
        }
    }

    fn publish(&mut self, notification: VideoMetadataNotification) {
        // Internal invariant: admission reserves every command's maximum event
        // count and autonomous events have dedicated space. Metadata coalesces.
        assert!(
            self.notifications.len() < NOTIFICATION_CAPACITY,
            "Metadata notification reservation exceeded"
        );
        self.notifications.push_back(notification);
        self.wake();
    }

    fn transition(&mut self, state: VideoMetadataState) {
        if self.stopping && state != VideoMetadataState::Stopped {
            return;
        }
        if matches!(
            state,
            VideoMetadataState::Opening
                | VideoMetadataState::Closed
                | VideoMetadataState::Failed
                | VideoMetadataState::Stopped
        ) {
            // The sole worker serializes connections. Generations invalidate
            // pending burst hints; old metadata is removed before a new Opening.
            self.generation = self.generation.wrapping_add(1);
            self.burst = None;
        }
        if state == VideoMetadataState::Opening {
            self.notifications.retain(|notification| {
                !matches!(notification, VideoMetadataNotification::MetadataUpdated(_))
            });
        }
        self.status.state = state;
        self.publish(VideoMetadataNotification::StateChanged(state));
    }

    fn metadata(&mut self, metadata: VideoMetadata) {
        if self.stopping {
            return;
        }
        self.status.latest = Some(metadata);
        self.notifications.retain(|notification| {
            !matches!(notification, VideoMetadataNotification::MetadataUpdated(_))
        });
        self.publish(VideoMetadataNotification::MetadataUpdated(metadata));
    }

    fn command_space(&self) -> bool {
        self.notifications.len()
            + EVENTS_PER_COMMAND * (self.pending_commands + 1)
            + RESERVED_NOTIFICATIONS
            <= NOTIFICATION_CAPACITY
    }
}

fn lock(shared: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Application handle for one owned metadata worker. Starts closed; supply a
/// selected endpoint to open. The worker polls immediately after open, then every
/// second. Burst requests use 150 ms polling until their longest requested
/// deadline, capped by a maximum continuous window. Polling waits from query
/// completion and never builds a query backlog.
///
/// Status and notification locks protect only small memory updates, never device
/// I/O. Results are published as returned; callers own merging/fallback policy.
/// Shutdown is nonblocking. Drop joins the worker and may wait for an in-flight
/// backend operation; keep Drop off the input thread until Stopped is reported.
pub struct ThreadedVideoMetadataMonitor {
    commands: Option<Sender<Command>>,
    bursts: Sender<()>,
    shutdown: Option<Sender<()>>,
    shared: Arc<Mutex<Shared>>,
    worker: Option<JoinHandle<()>>,
}

impl ThreadedVideoMetadataMonitor {
    pub fn spawn<B: VideoMetadataBackend + Send + 'static>(backend: B) -> io::Result<Self> {
        let (commands, command_receiver) = bounded(COMMAND_CAPACITY);
        let (bursts, burst_receiver) = bounded(1);
        let (shutdown, shutdown_receiver) = bounded(1);
        let shared = Arc::new(Mutex::new(Shared::new()));
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("video-metadata".into())
            .spawn(move || {
                // This guard outlives the backend, including on unwind. Stopped means
                // the worker has released its connection and owned backend resources.
                let _completion = Completion(Arc::clone(&worker_shared));
                Worker {
                    backend,
                    state: VideoMetadataState::Closed,
                    schedule: PollSchedule::default(),
                    shared: worker_shared,
                }
                .run(command_receiver, burst_receiver, shutdown_receiver);
            })?;
        Ok(Self {
            commands: Some(commands),
            bursts,
            shutdown: Some(shutdown),
            shared,
            worker: Some(worker),
        })
    }

    /// Register an event-loop wakeup, including for already-pending notifications.
    /// Replaces any previous wakeup. The callback runs under the snapshot lock:
    /// it must only signal, return immediately, and never panic or reenter the monitor.
    pub fn set_wakeup_callback(&mut self, wakeup: impl Fn() + Send + 'static) {
        let mut shared = lock(&self.shared);
        shared.wakeup = Some(Box::new(wakeup));
        if !shared.notifications.is_empty() {
            shared.wake();
        }
    }

    fn submit(&self, command: Command) -> Result<(), VideoMetadataSubmitError> {
        let sender = self
            .commands
            .as_ref()
            .ok_or(VideoMetadataSubmitError::Stopping)?;
        let mut shared = lock(&self.shared);
        if shared.stopping {
            return Err(if shared.status.state == VideoMetadataState::Stopped {
                VideoMetadataSubmitError::WorkerUnavailable
            } else {
                VideoMetadataSubmitError::Stopping
            });
        }
        if !shared.command_space() {
            return Err(VideoMetadataSubmitError::QueueFull);
        }
        match sender.try_send(command) {
            Ok(()) => {
                shared.pending_commands += 1;
                Ok(())
            }
            Err(TrySendError::Full(_)) => Err(VideoMetadataSubmitError::QueueFull),
            Err(TrySendError::Disconnected(_)) => Err(VideoMetadataSubmitError::WorkerUnavailable),
        }
    }
}

impl VideoMetadataMonitor for ThreadedVideoMetadataMonitor {
    fn open(&mut self, device: Device) -> Result<(), VideoMetadataSubmitError> {
        self.submit(Command::Open(device))
    }

    fn close(&mut self) -> Result<(), VideoMetadataSubmitError> {
        self.submit(Command::Close)
    }

    fn request_burst_until(&mut self, deadline: Instant) {
        if deadline <= Instant::now() {
            return;
        }
        let mut shared = lock(&self.shared);
        if shared.stopping || shared.status.state != VideoMetadataState::Ready {
            return;
        }
        let hint = BurstHint {
            generation: shared.generation,
            deadline,
        };
        let updated = shared.burst.as_ref().is_none_or(|current| {
            current.generation != hint.generation || deadline > current.deadline
        });
        if !updated {
            return;
        }
        shared.burst = Some(hint);
        let _ = self.bursts.try_send(());
    }

    fn current_status(&self) -> VideoMetadataStatus {
        lock(&self.shared).status.clone()
    }

    fn poll_notification(&mut self) -> Option<VideoMetadataNotification> {
        lock(&self.shared).notifications.pop_front()
    }

    fn set_wakeup(&mut self, wakeup: Sender<()>) {
        self.set_wakeup_callback(move || {
            let _ = wakeup.try_send(());
        });
    }

    fn request_shutdown(&mut self) {
        lock(&self.shared).stopping = true;
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.try_send(());
        }
        self.commands.take();
    }
}

impl Drop for ThreadedVideoMetadataMonitor {
    fn drop(&mut self) {
        self.request_shutdown();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            log::error!("Video metadata worker panicked");
        }
    }
}

struct Completion(Arc<Mutex<Shared>>);

impl Drop for Completion {
    fn drop(&mut self) {
        let mut shared = lock(&self.0);
        shared.stopping = true;
        shared.pending_commands = 0;
        if thread::panicking() {
            shared.publish(VideoMetadataNotification::Failure(VideoMetadataError::Io(
                "Video metadata worker panicked".into(),
            )));
        }
        shared.transition(VideoMetadataState::Stopped);
    }
}

struct Worker<B> {
    backend: B,
    state: VideoMetadataState,
    schedule: PollSchedule,
    shared: Arc<Mutex<Shared>>,
}

impl<B: VideoMetadataBackend> Worker<B> {
    fn stopping(&self) -> bool {
        lock(&self.shared).stopping
    }

    fn transition(&mut self, state: VideoMetadataState) {
        self.state = state;
        lock(&self.shared).transition(state);
    }

    fn handle(&mut self, command: Command) {
        if self.stopping() {
            lock(&self.shared).pending_commands -= 1;
            return;
        }
        match command {
            Command::Open(device)
                if matches!(
                    self.state,
                    VideoMetadataState::Closed | VideoMetadataState::Failed
                ) =>
            {
                self.schedule.stop();
                self.transition(VideoMetadataState::Opening);
                let result = self.backend.open(&device);
                if !self.stopping() {
                    match result {
                        Ok(()) => {
                            self.transition(VideoMetadataState::Ready);
                            self.schedule.opened(Instant::now());
                        }
                        Err(error) => self.failed(error),
                    }
                }
            }
            Command::Open(_) => {
                let mut shared = lock(&self.shared);
                if !shared.stopping {
                    shared.publish(VideoMetadataNotification::Failure(
                        VideoMetadataError::InvalidRequest(
                            "Metadata connection is already open".into(),
                        ),
                    ));
                }
            }
            Command::Close => {
                self.schedule.stop();
                self.backend.close();
                if !self.stopping() {
                    self.transition(VideoMetadataState::Closed);
                }
            }
        }
        lock(&self.shared).pending_commands -= 1;
    }

    fn failed(&mut self, error: VideoMetadataError) {
        self.schedule.stop();
        self.backend.close();
        self.state = VideoMetadataState::Failed;
        let mut shared = lock(&self.shared);
        if !shared.stopping {
            shared.transition(VideoMetadataState::Failed);
            shared.publish(VideoMetadataNotification::Failure(error));
        }
    }

    fn burst(&mut self) {
        let Some(hint) = lock(&self.shared).burst.take() else {
            return;
        };
        let shared = lock(&self.shared);
        if !shared.stopping
            && self.state == VideoMetadataState::Ready
            && hint.generation == shared.generation
        {
            self.schedule
                .request_burst_until(hint.deadline, Instant::now());
        }
    }

    fn query(&mut self) {
        let result = self.backend.query();
        if self.stopping() {
            return;
        }
        match result {
            Ok(metadata) => {
                self.schedule.queried(Instant::now());
                lock(&self.shared).metadata(metadata);
            }
            Err(error) => self.failed(error),
        }
    }

    fn run(mut self, commands: Receiver<Command>, bursts: Receiver<()>, shutdown: Receiver<()>) {
        // Backend state is worker-owned, even if the supplied backend was open.
        self.backend.close();
        loop {
            if self.stopping() {
                break;
            }
            let handled = match commands.try_recv() {
                Ok(command) => {
                    self.handle(command);
                    true
                }
                Err(TryRecvError::Empty) => false,
                Err(TryRecvError::Disconnected) => break,
            };
            if bursts.try_recv().is_ok() {
                self.burst();
            }
            if self.stopping() {
                break;
            }
            // Check timers between commands so a busy command queue cannot starve
            // polling. A query is synchronous, so only one can be in flight.
            if self.schedule.query_due(Instant::now()) {
                self.query();
            }
            if handled {
                continue;
            }
            let timer = self.schedule.next_deadline().map(at).unwrap_or_else(never);
            select_biased! {
                recv(shutdown) -> _ => break,
                recv(commands) -> command => match command {
                    Ok(command) => self.handle(command),
                    Err(_) => break,
                },
                recv(timer) -> _ => {},
                recv(bursts) -> _ => self.burst(),
            }
        }
        self.backend.close();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BurstHint, COMMAND_CAPACITY, Command, Completion, NOTIFICATION_CAPACITY, Shared,
        ThreadedVideoMetadataMonitor, Worker, lock,
    };
    use crate::device::{Device, Subsystem, UsbId, UsbIdentity};
    use crate::hardware::video_metadata::schedule::PollSchedule;
    use crate::hardware::video_metadata::{
        SignalState, VideoMetadata, VideoMetadataBackend, VideoMetadataError, VideoMetadataMonitor,
        VideoMetadataNotification, VideoMetadataState, VideoMetadataSubmitError,
    };
    use crossbeam_channel::{Receiver, Sender, bounded};
    use std::collections::VecDeque;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(5);

    fn sample(width: u16) -> VideoMetadata {
        VideoMetadata {
            signal: SignalState::Present,
            width,
            height: 1080,
            fps: 60.0,
            pixel_clock_mhz: 148.5,
            last_updated: Instant::now(),
        }
    }

    fn device(path: &str) -> Device {
        Device {
            subsystem: Subsystem::Hidraw,
            devnode: path.into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                },
                syspath: "/sys/test-capture".into(),
                link_speed_kbps: None,
            }),
            name: None,
        }
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Open(PathBuf),
        Query,
        Close,
        Dropped,
    }

    enum Reply<T> {
        Immediate(Result<T, VideoMetadataError>),
        Blocked {
            entered: Sender<()>,
            release: Receiver<()>,
            result: Result<T, VideoMetadataError>,
        },
        Panic,
    }

    impl<T> Reply<T> {
        fn finish(self) -> Result<T, VideoMetadataError> {
            match self {
                Self::Immediate(result) => result,
                Self::Blocked {
                    entered,
                    release,
                    result,
                } => {
                    entered.try_send(()).unwrap();
                    release
                        .recv_timeout(WAIT)
                        .expect("Test did not release blocked backend call");
                    result
                }
                Self::Panic => panic!("Simulated metadata backend panic"),
            }
        }
    }

    struct Script {
        opens: VecDeque<Reply<()>>,
        queries: VecDeque<Reply<VideoMetadata>>,
        calls: Vec<Call>,
    }

    #[derive(Clone)]
    struct Control(Arc<Mutex<Script>>);

    struct Backend(Control);

    impl VideoMetadataBackend for Backend {
        fn open(&mut self, device: &Device) -> Result<(), VideoMetadataError> {
            let reply = {
                let mut script = self.0.0.lock().unwrap();
                script.calls.push(Call::Open(device.devnode.clone()));
                script.opens.pop_front().unwrap_or(Reply::Immediate(Ok(())))
            };
            reply.finish()
        }

        fn close(&mut self) {
            self.0.0.lock().unwrap().calls.push(Call::Close);
        }

        fn query(&mut self) -> Result<VideoMetadata, VideoMetadataError> {
            let reply = {
                let mut script = self.0.0.lock().unwrap();
                script.calls.push(Call::Query);
                script
                    .queries
                    .pop_front()
                    .unwrap_or_else(|| Reply::Immediate(Ok(sample(1920))))
            };
            reply.finish()
        }
    }

    impl Drop for Backend {
        fn drop(&mut self) {
            self.0.0.lock().unwrap().calls.push(Call::Dropped);
        }
    }

    fn backend() -> (Backend, Control) {
        let control = Control(Arc::new(Mutex::new(Script {
            opens: VecDeque::new(),
            queries: VecDeque::new(),
            calls: Vec::new(),
        })));
        (Backend(control.clone()), control)
    }

    fn worker() -> (Worker<Backend>, Control) {
        let (backend, control) = backend();
        (
            Worker {
                backend,
                state: VideoMetadataState::Closed,
                schedule: PollSchedule::default(),
                shared: Arc::new(Mutex::new(Shared::new())),
            },
            control,
        )
    }

    fn command(worker: &mut Worker<Backend>, command: Command) {
        let mut shared = lock(&worker.shared);
        assert!(shared.command_space());
        shared.pending_commands += 1;
        drop(shared);
        worker.handle(command);
    }

    fn notifications(worker: &Worker<Backend>) -> Vec<VideoMetadataNotification> {
        lock(&worker.shared).notifications.drain(..).collect()
    }

    fn wakeup(monitor: &mut ThreadedVideoMetadataMonitor) -> Receiver<()> {
        let (sender, receiver) = bounded(1);
        monitor.set_wakeup(sender);
        receiver
    }

    fn wait_stopped(monitor: &ThreadedVideoMetadataMonitor, wakeup: &Receiver<()>) {
        let deadline = Instant::now() + WAIT;
        while monitor.current_status().state != VideoMetadataState::Stopped {
            wakeup
                .recv_deadline(deadline)
                .expect("Metadata worker did not finish cleanup");
        }
    }

    #[test]
    fn open_reports_readiness_then_publishes_raw_backend_results_without_merging() {
        let (mut worker, control) = worker();
        let first = sample(1920);
        let absent = VideoMetadata {
            signal: SignalState::Absent,
            width: 0,
            height: 0,
            fps: 0.0,
            pixel_clock_mhz: 0.0,
            last_updated: first.last_updated + Duration::from_secs(1),
        };
        control
            .0
            .lock()
            .unwrap()
            .queries
            .extend([Reply::Immediate(Ok(first)), Reply::Immediate(Ok(absent))]);
        command(&mut worker, Command::Open(device("first")));
        assert_eq!(worker.state, VideoMetadataState::Ready);
        assert_eq!(lock(&worker.shared).status.latest, None);
        assert!(worker.schedule.query_due(Instant::now()));
        worker.query();
        assert_eq!(lock(&worker.shared).status.latest, Some(first));
        worker.query();
        assert_eq!(lock(&worker.shared).status.latest, Some(absent));
        assert_eq!(
            notifications(&worker),
            vec![
                VideoMetadataNotification::StateChanged(VideoMetadataState::Closed),
                VideoMetadataNotification::StateChanged(VideoMetadataState::Opening),
                VideoMetadataNotification::StateChanged(VideoMetadataState::Ready),
                VideoMetadataNotification::MetadataUpdated(absent),
            ]
        );
    }

    #[test]
    fn failure_stops_polling_retains_latest_and_reopen_removes_old_metadata_events() {
        let (mut worker, control) = worker();
        command(&mut worker, Command::Open(device("first")));
        let first = sample(1920);
        control.0.lock().unwrap().queries.extend([
            Reply::Immediate(Ok(first)),
            Reply::Immediate(Err(VideoMetadataError::Timeout)),
        ]);
        worker.query();
        let generation = lock(&worker.shared).generation;
        worker.query();
        assert_eq!(worker.state, VideoMetadataState::Failed);
        assert!(matches!(worker.schedule, PollSchedule::Idle));
        assert_eq!(lock(&worker.shared).status.latest, Some(first));
        assert_ne!(lock(&worker.shared).generation, generation);
        assert_eq!(control.0.lock().unwrap().calls.last(), Some(&Call::Close));
        command(&mut worker, Command::Open(device("reconnected")));
        assert_eq!(lock(&worker.shared).status.latest, Some(first));
        let pending = notifications(&worker);
        assert!(
            !pending
                .iter()
                .any(|event| matches!(event, VideoMetadataNotification::MetadataUpdated(_)))
        );
        assert!(pending.windows(2).any(|pair| pair
            == [
                VideoMetadataNotification::StateChanged(VideoMetadataState::Failed),
                VideoMetadataNotification::Failure(VideoMetadataError::Timeout),
            ]));
        worker.query();
        assert_eq!(worker.state, VideoMetadataState::Ready);
    }

    #[test]
    fn failed_open_closes_and_duplicate_open_preserves_a_healthy_connection() {
        let (mut worker, control) = worker();
        control
            .0
            .lock()
            .unwrap()
            .opens
            .push_back(Reply::Immediate(Err(VideoMetadataError::Disconnected)));
        command(&mut worker, Command::Open(device("missing")));
        assert_eq!(worker.state, VideoMetadataState::Failed);
        assert_eq!(control.0.lock().unwrap().calls.last(), Some(&Call::Close));
        command(&mut worker, Command::Open(device("working")));
        let before = control.0.lock().unwrap().calls.len();
        command(&mut worker, Command::Open(device("duplicate")));
        assert_eq!(control.0.lock().unwrap().calls.len(), before);
        assert_eq!(worker.state, VideoMetadataState::Ready);
        assert!(matches!(
            notifications(&worker).last(),
            Some(VideoMetadataNotification::Failure(
                VideoMetadataError::InvalidRequest(_)
            ))
        ));
    }

    #[test]
    fn close_retains_metadata_cancels_bursts_and_old_hints_cannot_affect_reopen() {
        let (mut worker, _) = worker();
        command(&mut worker, Command::Open(device("first")));
        worker.query();
        let latest = lock(&worker.shared).status.latest;
        let old_generation = lock(&worker.shared).generation;
        lock(&worker.shared).burst = Some(BurstHint {
            generation: old_generation,
            deadline: Instant::now() + Duration::from_secs(5),
        });
        worker.burst();
        assert!(matches!(worker.schedule, PollSchedule::Burst { .. }));
        command(&mut worker, Command::Close);
        command(&mut worker, Command::Close);
        assert!(matches!(worker.schedule, PollSchedule::Idle));
        assert_eq!(lock(&worker.shared).status.latest, latest);
        command(&mut worker, Command::Open(device("second")));
        lock(&worker.shared).burst = Some(BurstHint {
            generation: old_generation,
            deadline: Instant::now() + Duration::from_secs(5),
        });
        worker.burst();
        assert!(matches!(worker.schedule, PollSchedule::Slow { .. }));
    }

    #[test]
    fn lifecycle_admission_reserves_notifications_and_keeps_cleanup_space() {
        let (mut worker, _) = worker();
        let mut accepted = 0;
        while lock(&worker.shared).command_space() {
            command(&mut worker, Command::Close);
            accepted += 1;
            assert!(accepted < NOTIFICATION_CAPACITY);
        }
        assert!(accepted > 0);
        {
            let mut shared = lock(&worker.shared);
            shared.metadata(sample(1920));
            shared.transition(VideoMetadataState::Failed);
            shared.publish(VideoMetadataNotification::Failure(
                VideoMetadataError::Timeout,
            ));
            shared.publish(VideoMetadataNotification::Failure(VideoMetadataError::Io(
                "panic".into(),
            )));
        }
        drop(Completion(Arc::clone(&worker.shared)));
        let mut shared = lock(&worker.shared);
        assert!(shared.notifications.len() <= NOTIFICATION_CAPACITY);
        assert_eq!(shared.status.state, VideoMetadataState::Stopped);
        assert_eq!(
            shared.notifications.back(),
            Some(&VideoMetadataNotification::StateChanged(
                VideoMetadataState::Stopped
            ))
        );
        shared.notifications.clear();
        assert!(shared.command_space());
    }

    #[test]
    fn cached_status_and_full_queues_do_not_wait_for_io_or_block_shutdown() {
        let (backend, control) = backend();
        let (entered, started) = bounded(1);
        let (release, proceed) = bounded(1);
        control.0.lock().unwrap().queries.push_back(Reply::Blocked {
            entered,
            release: proceed,
            result: Ok(sample(1920)),
        });
        let mut monitor = ThreadedVideoMetadataMonitor::spawn(backend).unwrap();
        let wakeup = wakeup(&mut monitor);
        monitor.open(device("first")).unwrap();
        started.recv_timeout(WAIT).unwrap();
        assert_eq!(monitor.current_status().state, VideoMetadataState::Ready);
        assert_eq!(monitor.current_status().latest, None);
        for _ in 0..COMMAND_CAPACITY {
            monitor.close().unwrap();
        }
        assert_eq!(monitor.close(), Err(VideoMetadataSubmitError::QueueFull));
        monitor.request_burst_until(Instant::now() + Duration::from_secs(5));
        monitor.request_burst_until(Instant::now() + Duration::from_secs(5));
        monitor.request_shutdown();
        assert_eq!(monitor.close(), Err(VideoMetadataSubmitError::Stopping));
        release.try_send(()).unwrap();
        wait_stopped(&monitor, &wakeup);
        assert_eq!(monitor.current_status().latest, None);
        let script = control.0.lock().unwrap();
        assert_eq!(
            script.calls,
            vec![
                Call::Close,
                Call::Open("first".into()),
                Call::Query,
                Call::Close,
                Call::Dropped
            ]
        );
        assert_eq!(
            lock(&monitor.shared).notifications.back(),
            Some(&VideoMetadataNotification::StateChanged(
                VideoMetadataState::Stopped
            ))
        );
    }

    #[test]
    fn slow_polling_advances_without_application_polling() {
        let (backend, control) = backend();
        let first = sample(1920);
        let (entered, started) = bounded(1);
        let (release, proceed) = bounded(1);
        control.0.lock().unwrap().queries.extend([
            Reply::Immediate(Ok(first)),
            Reply::Blocked {
                entered,
                release: proceed,
                result: Ok(sample(1280)),
            },
        ]);
        let mut monitor = ThreadedVideoMetadataMonitor::spawn(backend).unwrap();
        let wakeup = wakeup(&mut monitor);
        monitor.open(device("first")).unwrap();
        // This waits for the real slow-poll timer, without sleeps or application
        // notification collection. Only the second query has an entry signal.
        started
            .recv_timeout(WAIT)
            .expect("Slow polling did not dispatch the second query");
        assert_eq!(monitor.current_status().latest, Some(first));
        monitor.request_shutdown();
        release.try_send(()).unwrap();
        wait_stopped(&monitor, &wakeup);
        assert_eq!(monitor.current_status().latest, Some(first));
    }

    #[test]
    fn publication_rechecks_shutdown_under_the_snapshot_lock() {
        let mut shared = Shared::new();
        let retained = sample(1920);
        shared.metadata(retained);
        shared.stopping = true;
        shared.metadata(sample(1280));
        shared.transition(VideoMetadataState::Ready);
        assert_eq!(shared.status.latest, Some(retained));
        assert_eq!(shared.status.state, VideoMetadataState::Closed);
        shared.transition(VideoMetadataState::Stopped);
        assert_eq!(
            shared.notifications.back(),
            Some(&VideoMetadataNotification::StateChanged(
                VideoMetadataState::Stopped
            ))
        );
    }

    #[test]
    fn shutdown_during_open_suppresses_readiness_and_cancels_queued_commands() {
        let (backend, control) = backend();
        let (entered, started) = bounded(1);
        let (release, proceed) = bounded(1);
        control.0.lock().unwrap().opens.push_back(Reply::Blocked {
            entered,
            release: proceed,
            result: Ok(()),
        });
        let mut monitor = ThreadedVideoMetadataMonitor::spawn(backend).unwrap();
        let wakeup = wakeup(&mut monitor);
        monitor.open(device("first")).unwrap();
        started.recv_timeout(WAIT).unwrap();
        assert_eq!(monitor.current_status().state, VideoMetadataState::Opening);
        monitor.open(device("cancelled")).unwrap();
        monitor.request_shutdown();
        release.try_send(()).unwrap();
        wait_stopped(&monitor, &wakeup);
        let events: Vec<_> = lock(&monitor.shared).notifications.drain(..).collect();
        assert!(!events.contains(&VideoMetadataNotification::StateChanged(
            VideoMetadataState::Ready
        )));
        assert!(!control.0.lock().unwrap().calls.contains(&Call::Query));
        assert_eq!(
            control
                .0
                .lock()
                .unwrap()
                .calls
                .iter()
                .filter(|call| matches!(call, Call::Open(_)))
                .count(),
            1
        );
    }

    #[test]
    fn wakeup_registration_covers_pending_work_and_never_waits_for_a_full_slot() {
        let (backend, _) = backend();
        let mut monitor = ThreadedVideoMetadataMonitor::spawn(backend).unwrap();
        let (sender, receiver) = bounded(1);
        sender.try_send(()).unwrap();
        monitor.set_wakeup(sender);
        receiver.recv_timeout(WAIT).unwrap();
        let wakeup = wakeup(&mut monitor);
        wakeup.recv_timeout(WAIT).unwrap();
        assert_eq!(
            monitor.poll_notification(),
            Some(VideoMetadataNotification::StateChanged(
                VideoMetadataState::Closed
            ))
        );
        monitor.request_shutdown();
        wait_stopped(&monitor, &wakeup);
    }

    #[test]
    fn event_loop_wakeup_covers_pending_metadata_failure_and_shutdown() {
        use smithay_client_toolkit::reexports::calloop::{EventLoop, ping::make_ping};

        let (backend, control) = backend();
        let first = sample(1280);
        control.0.lock().unwrap().queries.extend([
            Reply::Immediate(Ok(first)),
            Reply::Immediate(Err(VideoMetadataError::Disconnected)),
        ]);
        let mut monitor = ThreadedVideoMetadataMonitor::spawn(backend).unwrap();
        let channel = wakeup(&mut monitor);
        monitor.open(device("first")).unwrap();
        let deadline = Instant::now() + WAIT;
        while monitor.current_status().latest != Some(first) {
            channel
                .recv_deadline(deadline)
                .expect("No metadata publication");
        }

        // Attach after publication to exercise registration with pending work.
        let mut event_loop = EventLoop::<usize>::try_new().unwrap();
        let (ping, source) = make_ping().unwrap();
        event_loop
            .handle()
            .insert_source(source, |_, _, wakes| *wakes += 1)
            .unwrap();
        monitor.set_wakeup_callback(move || ping.ping());
        let mut wakes = 0;
        event_loop.dispatch(Duration::ZERO, &mut wakes).unwrap();
        assert_eq!(wakes, 1);
        assert!(
            std::iter::from_fn(|| monitor.poll_notification())
                .any(|event| { event == VideoMetadataNotification::MetadataUpdated(first) })
        );
        monitor.dispatch_notifications(|_| {});
        event_loop.dispatch(Duration::ZERO, &mut wakes).unwrap();
        assert_eq!(wakes, 1);

        monitor.request_burst_until(Instant::now() + Duration::from_secs(5));
        for expected in [VideoMetadataState::Failed, VideoMetadataState::Stopped] {
            let deadline = Instant::now() + WAIT;
            let previous_wakes = wakes;
            while monitor.current_status().state != expected || wakes == previous_wakes {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(
                    !remaining.is_zero(),
                    "No event-loop wakeup for {expected:?}"
                );
                event_loop.dispatch(remaining, &mut wakes).unwrap();
            }
            assert!(wakes > 1);
            assert_eq!(monitor.current_status().latest, Some(first));
            if expected == VideoMetadataState::Failed {
                assert!(
                    std::iter::from_fn(|| monitor.poll_notification()).any(|event| {
                        event
                            == VideoMetadataNotification::Failure(VideoMetadataError::Disconnected)
                    })
                );
                monitor.request_shutdown();
            }
        }
        assert_eq!(control.0.lock().unwrap().calls.last(), Some(&Call::Dropped));
    }

    #[test]
    fn backend_panic_releases_resources_and_reports_stop_without_polling() {
        let (backend, control) = backend();
        control.0.lock().unwrap().queries.push_back(Reply::Panic);
        let mut monitor = ThreadedVideoMetadataMonitor::spawn(backend).unwrap();
        let wakeup = wakeup(&mut monitor);
        monitor.open(device("first")).unwrap();
        wait_stopped(&monitor, &wakeup);
        assert_eq!(control.0.lock().unwrap().calls.last(), Some(&Call::Dropped));
        {
            let shared = lock(&monitor.shared);
            assert!(shared.notifications.iter().any(|event| matches!(
                event,
                VideoMetadataNotification::Failure(VideoMetadataError::Io(_))
            )));
            assert_eq!(
                shared.notifications.back(),
                Some(&VideoMetadataNotification::StateChanged(
                    VideoMetadataState::Stopped
                ))
            );
        }
        assert_eq!(
            monitor.open(device("second")),
            Err(VideoMetadataSubmitError::WorkerUnavailable)
        );
    }

    #[test]
    fn dropping_handle_joins_worker_and_releases_backend_without_notification_polling() {
        let (backend, control) = backend();
        let monitor = ThreadedVideoMetadataMonitor::spawn(backend).unwrap();
        drop(monitor);
        assert_eq!(control.0.lock().unwrap().calls.last(), Some(&Call::Dropped));
    }
}
