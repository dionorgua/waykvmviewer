use crate::{
    LOG_TARGET, format_caps,
    output::Output,
    target::{Target, TargetEvents},
};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use gstreamer::{self as gst, prelude::*};
use std::{
    fmt, io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, EventQueue, globals::GlobalList, protocol::wl_surface::WlSurface,
};

const FRAME_CHECK_INTERVAL: Duration = Duration::from_millis(100);
const FRAME_TIMEOUT: Duration = Duration::from_secs(1);
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(3);

/// Display area in Wayland logical coordinates relative to the video host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rectangle {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

impl Rectangle {
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> io::Result<Self> {
        if x < 0
            || y < 0
            || width <= 0
            || height <= 0
            || x.checked_add(width).is_none()
            || y.checked_add(height).is_none()
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid video rectangle",
            ));
        }
        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackState {
    Starting,
    Playing,
    Stopping,
    Stopped,
}

/// Buffer arrival at the video sink, independent of HDMI signal detection and
/// compositor presentation. The playback worker checks this outside callbacks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameState {
    /// No frame yet; allow three seconds after requesting playback.
    Awaiting,
    /// A buffer arrived less than one second ago.
    Recent,
    /// No first frame within the grace period, or no buffer for one second.
    Stalled,
}

/// A coalesced snapshot, not a transition history. Playing is GStreamer's
/// pipeline state, not evidence of a displayed frame. Failure survives shutdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackStatus {
    pub state: PlaybackState,
    /// Classified while Playing; lifecycle/failure state takes precedence.
    pub frames: FrameState,
    /// Prepared capture dimensions, independent of HDMI source dimensions.
    /// None until capture preparation succeeds; caps validation follows later.
    pub capture_dimensions: Option<(u32, u32)>,
    pub failure: Option<PlaybackFailure>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaybackFailure {
    /// The capture connection is unusable; USB presence is observed separately.
    Disconnected(String),
    Other(String),
    /// Native resources could not be safely released; do not start a replacement.
    CleanupFailed(String),
}

impl PlaybackFailure {
    pub fn message(&self) -> &str {
        match self {
            Self::Disconnected(message) | Self::Other(message) | Self::CleanupFailed(message) => {
                message
            }
        }
    }

    fn append_cleanup_error(&mut self, error: &io::Error) {
        *self = Self::CleanupFailed(format!("{}; cleanup failed: {error}", self.message()));
    }
}

impl fmt::Display for PlaybackFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl From<String> for PlaybackFailure {
    fn from(message: String) -> Self {
        Self::Other(message)
    }
}

impl From<&str> for PlaybackFailure {
    fn from(message: &str) -> Self {
        Self::Other(message.into())
    }
}

/// Requested capture settings, not an opened device or negotiated stream.
#[derive(Debug)]
pub struct CaptureConfig {
    pub device: PathBuf,
    pub caps: gst::Caps,
}

/// One capture stream, with no retries. All GStreamer operations run on its
/// worker; commands and status access only lock small memory updates.
///
/// Call poll() on the UI thread after Wayland dispatch/wakeups. On close, request
/// shutdown and keep dispatching until Stopped. Drop requests shutdown and joins;
/// dropping earlier can block if native teardown still needs Wayland progress.
pub struct Playback {
    shared: Arc<Shared>,
    worker: Option<JoinHandle<()>>,
    wake: Receiver<()>,
    events: EventQueue<TargetEvents>,
    target: Arc<Target>,
}

impl Playback {
    /// Create the host on the UI thread. Call start() once to launch its worker.
    pub fn new(
        connection: &Connection,
        globals: &GlobalList,
        parent: &WlSurface,
        rectangle: Rectangle,
    ) -> io::Result<Self> {
        let (target, events) = Target::new(connection, globals, parent)?;
        let (shared, wake) = Shared::new(rectangle);
        Ok(Self {
            shared,
            worker: None,
            wake,
            events,
            target: Arc::new(target),
        })
    }

    /// Prepare capture and start its DMA-BUF pipeline on the worker.
    /// wake_ui must be nonblocking; it may run on the worker thread.
    ///
    /// # Panics
    /// Panics if a worker was already started, including after it has stopped.
    pub fn start(
        &mut self,
        prepare_capture: impl FnOnce() -> io::Result<CaptureConfig> + Send + 'static,
        wake_ui: impl Fn() + Send + 'static,
    ) -> io::Result<()> {
        let worker_shared = Arc::clone(&self.shared);
        let worker_target = Arc::clone(&self.target);
        let wake = self.wake.clone();
        start_worker(&mut self.worker, move || {
            run(&worker_shared, wake, wake_ui, prepare_capture, |capture| {
                let mut output = Output::new(worker_target)?;
                watch_bus(output.pipeline(), Arc::clone(&worker_shared))?;
                let source = output.capture(&capture)?;
                watch_caps(&source, capture, Arc::clone(&worker_shared))?;
                watch_frames(&output.sink_pad()?, Arc::clone(&worker_shared))?;
                Ok(output)
            });
        })
    }

    pub fn current_status(&self) -> PlaybackStatus {
        self.shared.lock().status.clone()
    }

    /// Latest buffer arrival at the video sink, not compositor presentation.
    /// Reading it does not cause I/O or wake the UI for each frame.
    pub fn last_frame_at(&self) -> Option<Instant> {
        *self
            .shared
            .frame_time
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn set_rectangle(&self, rectangle: Rectangle) {
        self.shared.change(|control| {
            if !control.stopping() {
                control.rectangle = Some(rectangle);
            }
        });
    }

    pub fn request_shutdown(&self) {
        self.shared.change(Control::stop);
    }

    /// Place video below an application-owned sibling with the same parent.
    /// Call on the UI thread; the parent commit applies the stacking change.
    pub fn place_below(&self, sibling: &WlSurface) -> io::Result<()> {
        self.target.place_below(sibling)
    }

    /// Dispatch host events and apply pending host commits. Returns whether the
    /// caller should commit the parent together with its matching window layout.
    pub fn poll(&mut self) -> io::Result<bool> {
        self.events
            .dispatch_pending(&mut TargetEvents)
            .map_err(io::Error::other)?;
        let commit = std::mem::take(&mut self.shared.lock().commit);
        if commit {
            self.target.surface.commit();
        }
        Ok(commit)
    }
}

fn start_worker(
    worker: &mut Option<JoinHandle<()>>,
    task: impl FnOnce() + Send + 'static,
) -> io::Result<()> {
    assert!(worker.is_none(), "Playback worker has already been started");
    *worker = Some(
        thread::Builder::new()
            .name("video-playback".into())
            .spawn(task)?,
    );
    Ok(())
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.request_shutdown();
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            log::error!(target: LOG_TARGET, "Playback worker panicked");
        }
    }
}

struct Control {
    status: PlaybackStatus,
    rectangle: Option<Rectangle>,
    commit: bool,
    dirty: bool,
}

impl Control {
    fn stopping(&self) -> bool {
        matches!(
            self.status.state,
            PlaybackState::Stopping | PlaybackState::Stopped
        )
    }

    fn stop(&mut self) {
        if !self.stopping() {
            self.status.state = PlaybackState::Stopping;
            self.rectangle = None;
            self.dirty = true;
        }
    }

    fn playing(&mut self) {
        if self.status.state == PlaybackState::Starting {
            self.status.state = PlaybackState::Playing;
            self.dirty = true;
        }
    }

    fn fail(&mut self, error: impl Into<PlaybackFailure>) {
        if self.status.state != PlaybackState::Stopped && self.status.failure.is_none() {
            self.status.failure = Some(error.into());
            self.stop();
            self.dirty = true;
        }
    }
}

struct Shared {
    control: Mutex<Control>,
    frame_time: Mutex<Option<Instant>>,
    wake: Sender<()>,
}

impl Shared {
    fn new(rectangle: Rectangle) -> (Arc<Self>, Receiver<()>) {
        let (wake, receiver) = bounded(1);
        (
            Arc::new(Self {
                control: Mutex::new(Control {
                    status: PlaybackStatus {
                        state: PlaybackState::Starting,
                        frames: FrameState::Awaiting,
                        capture_dimensions: None,
                        failure: None,
                    },
                    rectangle: Some(rectangle),
                    commit: false,
                    dirty: true,
                }),
                frame_time: Mutex::new(None),
                wake,
            }),
            receiver,
        )
    }

    fn lock(&self) -> MutexGuard<'_, Control> {
        self.control
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn change(&self, update: impl FnOnce(&mut Control)) {
        update(&mut self.lock());
        let _ = self.wake.try_send(());
    }

    fn check_frames(&self, started: Instant, now: Instant) {
        let last_frame = *self
            .frame_time
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut control = self.lock();
        if control.status.state == PlaybackState::Playing {
            let frames = frame_state(started, last_frame, now);
            if control.status.frames != frames {
                control.status.frames = frames;
                control.dirty = true;
            }
        }
    }
}

fn frame_state(started: Instant, last_frame: Option<Instant>, now: Instant) -> FrameState {
    match last_frame {
        Some(last) if now.saturating_duration_since(last) < FRAME_TIMEOUT => FrameState::Recent,
        Some(_) => FrameState::Stalled,
        None if now.saturating_duration_since(started) < FIRST_FRAME_TIMEOUT => {
            FrameState::Awaiting
        }
        None => FrameState::Stalled,
    }
}

// This private seam exercises blocking/failing native operations without a
// compositor. Neither native objects nor the trait escape the package.
pub(crate) trait Backend {
    fn configure(&mut self, rectangle: Rectangle) -> io::Result<()>;
    fn play(&mut self) -> io::Result<()>;
    fn close(self) -> io::Result<()>;
}

fn run<B: Backend>(
    shared: &Shared,
    wake: Receiver<()>,
    wake_ui: impl Fn(),
    prepare_capture: impl FnOnce() -> io::Result<CaptureConfig>,
    create: impl FnOnce(CaptureConfig) -> io::Result<B>,
) {
    let result = catch_unwind(AssertUnwindSafe(|| -> io::Result<()> {
        if shared.lock().stopping() {
            return Ok(());
        }
        let capture = prepare_capture()?;
        if shared.lock().stopping() {
            return Ok(());
        }
        if capture.device.as_os_str().is_empty() || !capture.caps.is_fixed() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Capture configuration requires a device path and fixed caps",
            ));
        }
        let dimensions = capture
            .caps
            .structure(0)
            .and_then(|mode| {
                let width = mode.get::<i32>("width").ok()?;
                let height = mode.get::<i32>("height").ok()?;
                (width > 0 && height > 0).then_some((width as u32, height as u32))
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Capture configuration requires positive width and height",
                )
            })?;
        shared.change(|control| {
            if !control.stopping() {
                control.status.capture_dimensions = Some(dimensions);
                control.dirty = true;
            }
        });
        let mut output = create(capture)?;
        if let Err(error) = drive(&mut output, shared, wake, &wake_ui) {
            shared.change(|control| control.fail(error.to_string()));
        }
        if let Err(error) = output.close() {
            let mut control = shared.lock();
            match control.status.failure.as_mut() {
                Some(first) => first.append_cleanup_error(&error),
                None => {
                    control.status.failure = Some(PlaybackFailure::CleanupFailed(error.to_string()))
                }
            }
        }
        Ok(())
    }));
    match result {
        Ok(Err(error)) => shared.change(|control| control.fail(error.to_string())),
        Err(_) => shared.change(|control| control.fail("Playback worker panicked")),
        Ok(Ok(())) => {}
    }
    shared.lock().status.state = PlaybackState::Stopped;
    // The native resource owner has already been dropped, including on unwind.
    if catch_unwind(AssertUnwindSafe(wake_ui)).is_err() {
        log::error!(target: LOG_TARGET, "Playback wake callback panicked");
    }
}

fn drive(
    output: &mut impl Backend,
    shared: &Shared,
    wake: Receiver<()>,
    wake_ui: &impl Fn(),
) -> io::Result<()> {
    let mut started = None;
    let mut applied = None;
    loop {
        if let Some(started) = started {
            shared.check_frames(started, Instant::now());
        }
        let (dirty, stopping, rectangle) = {
            let mut control = shared.lock();
            (
                std::mem::take(&mut control.dirty),
                control.stopping(),
                control.rectangle.take(),
            )
        };
        if dirty {
            wake_ui();
        }
        if stopping {
            return Ok(());
        }
        if let Some(rectangle) = rectangle {
            if applied != Some(rectangle) {
                output.configure(rectangle)?;
                applied = Some(rectangle);
                shared.lock().commit = true;
                wake_ui();
            }
            if started.is_none() && !shared.lock().stopping() {
                output.play()?;
                started = Some(Instant::now());
            }
            continue;
        }
        match wake.recv_timeout(FRAME_CHECK_INTERVAL) {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

// Observe the first source CAPS event before the filter. Extra negotiated fields
// are allowed; every requested constraint, including memory features, must hold.
fn watch_caps(pad: &gst::Pad, requested: CaptureConfig, shared: Arc<Shared>) -> io::Result<()> {
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let Some(gst::EventView::Caps(event)) = info.event().map(|event| event.view()) else {
            return gst::PadProbeReturn::Ok;
        };
        let stopping = shared.lock().stopping();
        if !stopping {
            let actual = event.caps();
            if actual.is_fixed() && actual.is_subset(&requested.caps) {
                log::info!(
                    target: LOG_TARGET,
                    "Negotiated capture configuration for {}: {}",
                    requested.device.display(),
                    format_caps(actual)
                );
                log::info!(
                    target: LOG_TARGET,
                    "Capture configuration for {} verified against requested caps",
                    requested.device.display()
                );
            } else {
                shared.change(|control| {
                    control.fail(format!(
                        "Capture mode mismatch for {}: requested {}; negotiated {}",
                        requested.device.display(),
                        format_caps(&requested.caps),
                        format_caps(actual)
                    ))
                });
            }
        }
        gst::PadProbeReturn::Remove
    })
    .ok_or_else(|| io::Error::other("Cannot install capture caps check"))?;
    Ok(())
}

fn watch_frames(pad: &gst::Pad, shared: Arc<Shared>) -> io::Result<()> {
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
        *shared
            .frame_time
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
        gst::PadProbeReturn::Ok
    })
    .ok_or_else(|| io::Error::other("Cannot install video frame monitor"))?;
    Ok(())
}

fn watch_bus(pipeline: &gst::Pipeline, shared: Arc<Shared>) -> io::Result<()> {
    let bus = pipeline
        .bus()
        .ok_or_else(|| io::Error::other("Pipeline has no bus"))?;
    let pipeline = pipeline.downgrade();
    bus.set_sync_handler(move |_, message| {
        match message.view() {
            gst::MessageView::Error(error) => shared.change(|control| {
                let detail = format!("{} ({:?})", error.error(), error.debug());
                let capture_error = message
                    .src()
                    .is_some_and(|source| source.name() == "capture-source")
                    && error.error().domain() == gst::ResourceError::domain();
                control.fail(if capture_error {
                    PlaybackFailure::Disconnected(detail)
                } else {
                    PlaybackFailure::Other(detail)
                });
            }),
            gst::MessageView::Eos(_) => shared.change(|control| {
                control.fail(PlaybackFailure::Disconnected(
                    "Unexpected end of video stream".into(),
                ));
            }),
            gst::MessageView::StateChanged(change)
                if change.current() == gst::State::Playing
                    && pipeline
                        .upgrade()
                        .as_ref()
                        .is_some_and(|pipeline| message.src() == Some(pipeline.upcast_ref())) =>
            {
                shared.change(Control::playing)
            }
            _ => {}
        }
        // No GLib loop or accumulating bus queue. UI callbacks run on our worker,
        // never inside this synchronous GStreamer callback.
        gst::BusSyncReply::Drop
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(3);

    #[derive(Debug, PartialEq, Eq)]
    enum Call {
        Configure(Rectangle),
        Play,
        Close,
        Dropped,
    }

    #[derive(Default)]
    enum PlayResult {
        #[default]
        Ok,
        Fail,
        Panic,
    }

    struct Fake {
        calls: Sender<Call>,
        configure_gate: Option<Receiver<()>>,
        close_gate: Option<Receiver<()>>,
        play: PlayResult,
        fail_close: bool,
    }

    impl Fake {
        fn new() -> (Self, Receiver<Call>) {
            let (calls, receiver) = bounded(16);
            (
                Self {
                    calls,
                    configure_gate: None,
                    close_gate: None,
                    play: PlayResult::Ok,
                    fail_close: false,
                },
                receiver,
            )
        }
    }

    impl Backend for Fake {
        fn configure(&mut self, rectangle: Rectangle) -> io::Result<()> {
            self.calls.try_send(Call::Configure(rectangle)).unwrap();
            if let Some(gate) = self.configure_gate.take() {
                gate.recv_timeout(WAIT).unwrap();
            }
            Ok(())
        }
        fn play(&mut self) -> io::Result<()> {
            self.calls.try_send(Call::Play).unwrap();
            match self.play {
                PlayResult::Ok => Ok(()),
                PlayResult::Fail => Err(io::Error::other("play failed")),
                PlayResult::Panic => panic!("play panicked"),
            }
        }
        fn close(self) -> io::Result<()> {
            self.calls.try_send(Call::Close).unwrap();
            if let Some(gate) = &self.close_gate {
                gate.recv_timeout(WAIT).unwrap();
            }
            if self.fail_close {
                Err(io::Error::other("close failed"))
            } else {
                Ok(())
            }
        }
    }

    impl Drop for Fake {
        fn drop(&mut self) {
            self.calls.try_send(Call::Dropped).unwrap();
        }
    }

    fn rectangle(width: i32) -> Rectangle {
        Rectangle::new(0, 0, width, 240).unwrap()
    }

    fn capture_config() -> CaptureConfig {
        gst::init().unwrap();
        CaptureConfig {
            device: "/dev/video-test".into(),
            caps: gst::Caps::builder("video/x-raw")
                .features(["memory:DMABuf"])
                .field("format", "DMA_DRM")
                .field("drm-format", "NV12")
                .field("width", 1920)
                .field("height", 1080)
                .field("framerate", gst::Fraction::new(60000, 1001))
                .build(),
        }
    }

    fn caps_pad(requested: CaptureConfig, shared: Arc<Shared>) -> (gst::Pad, gst::Pad) {
        let source = gst::Pad::builder(gst::PadDirection::Src).build();
        let sink = gst::Pad::builder(gst::PadDirection::Sink)
            .event_function(|_, _, _| true)
            .chain_function(|_, _, _| Ok(gst::FlowSuccess::Ok))
            .build();
        source.link(&sink).unwrap();
        source.set_active(true).unwrap();
        sink.set_active(true).unwrap();
        watch_caps(&source, requested, shared).unwrap();
        assert!(source.push_event(gst::event::StreamStart::new("caps-test")));
        (source, sink)
    }

    #[test]
    fn frame_monitor_records_sink_arrivals_without_waking_ui_or_sharing_stream_state() {
        let requested = capture_config();
        let caps = requested.caps.clone();
        let (shared, wake) = Shared::new(rectangle(320));
        let (source, sink) = caps_pad(requested, Arc::clone(&shared));
        watch_frames(&sink, Arc::clone(&shared)).unwrap();
        assert!(shared.frame_time.lock().unwrap().is_none());
        assert!(source.push_event(gst::event::Caps::new(&caps)));
        assert!(
            source.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
                gst::ClockTime,
            >::new()))
        );
        let started = Instant::now();
        source.push(gst::Buffer::new()).unwrap();
        let first = shared.frame_time.lock().unwrap().unwrap();
        assert!(first >= started && first <= Instant::now());
        let (next_stream, _) = Shared::new(rectangle(320));
        assert!(next_stream.lock().status.capture_dimensions.is_none());
        source.push(gst::Buffer::new()).unwrap();
        let last = shared.frame_time.lock().unwrap().unwrap();
        assert!(last >= first && last <= Instant::now());
        assert!(next_stream.frame_time.lock().unwrap().is_none());
        assert!(wake.is_empty());
        assert_eq!(shared.lock().status.state, PlaybackState::Starting);
    }

    #[test]
    fn frame_deadlines_allow_startup_grace_and_detect_stall_and_restore() {
        let start = Instant::now();
        assert_eq!(frame_state(start, None, start), FrameState::Awaiting);
        assert_eq!(
            frame_state(
                start,
                None,
                start + FIRST_FRAME_TIMEOUT - Duration::from_nanos(1)
            ),
            FrameState::Awaiting
        );
        assert_eq!(
            frame_state(start, None, start + FIRST_FRAME_TIMEOUT),
            FrameState::Stalled
        );

        let first = start + Duration::from_millis(500);
        assert_eq!(frame_state(start, Some(first), first), FrameState::Recent);
        assert_eq!(
            frame_state(
                start,
                Some(first),
                first + FRAME_TIMEOUT - Duration::from_nanos(1)
            ),
            FrameState::Recent
        );
        assert_eq!(
            frame_state(start, Some(first), first + FRAME_TIMEOUT),
            FrameState::Stalled
        );
        let restored = first + Duration::from_secs(10);
        assert_eq!(
            frame_state(start, Some(restored), restored),
            FrameState::Recent
        );
    }

    #[test]
    fn frame_checks_publish_changes_only_during_active_playback() {
        let (shared, _) = Shared::new(rectangle(320));
        let start = Instant::now();
        let now = start + FIRST_FRAME_TIMEOUT;
        shared.lock().dirty = false;
        shared.check_frames(start, now);
        assert_eq!(shared.lock().status.frames, FrameState::Awaiting);
        assert!(!shared.lock().dirty);

        shared.lock().playing();
        shared.lock().dirty = false;
        shared.check_frames(start, now);
        assert_eq!(shared.lock().status.frames, FrameState::Stalled);
        assert!(std::mem::take(&mut shared.lock().dirty));
        shared.check_frames(start, now);
        assert!(!shared.lock().dirty);

        *shared.frame_time.lock().unwrap() = Some(now);
        shared.check_frames(start, now);
        assert_eq!(shared.lock().status.frames, FrameState::Recent);
        assert!(std::mem::take(&mut shared.lock().dirty));
        shared.check_frames(start, now + Duration::from_millis(20));
        assert!(!shared.lock().dirty);

        shared.lock().stop();
        shared.lock().dirty = false;
        shared.check_frames(start, now + FRAME_TIMEOUT);
        assert!(!shared.lock().dirty);
        assert_eq!(shared.lock().status.frames, FrameState::Recent);
        let (replacement, _) = Shared::new(rectangle(320));
        assert_eq!(replacement.lock().status.frames, FrameState::Awaiting);
        assert!(replacement.frame_time.lock().unwrap().is_none());
    }

    #[test]
    fn worker_detects_frame_changes_without_frame_callbacks_waking_it() {
        let (fake, calls) = Fake::new();
        let (shared, notifications, worker) = spawn(|| Ok(fake));
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(320))
        );
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Play);
        shared.change(Control::playing);
        for expected in [FrameState::Stalled, FrameState::Recent] {
            let now = Instant::now();
            *shared.frame_time.lock().unwrap() = Some(match expected {
                FrameState::Stalled => now - FRAME_TIMEOUT,
                _ => now,
            });
            let deadline = Instant::now() + WAIT;
            while shared.lock().status.frames != expected {
                notifications
                    .recv_deadline(deadline)
                    .expect("Frame state did not reach UI");
            }
        }
        shared.change(Control::stop);
        finish(&shared, notifications, worker);
    }

    #[test]
    fn capture_resource_failure_is_disconnected_but_sink_failure_is_not() {
        gst::init().unwrap();
        for (name, disconnected) in [("capture-source", true), ("video-sink", false)] {
            let pipeline = gst::Pipeline::new();
            let origin = gst::Bin::builder().name(name).build();
            let (shared, wake) = Shared::new(rectangle(320));
            watch_bus(&pipeline, Arc::clone(&shared)).unwrap();
            pipeline
                .post_message(
                    gst::message::Error::builder(gst::ResourceError::Read, "Device removed")
                        .src(&origin)
                        .build(),
                )
                .unwrap();
            let status = shared.lock().status.clone();
            assert_eq!(
                matches!(status.failure, Some(PlaybackFailure::Disconnected(_))),
                disconnected
            );
            assert_eq!(status.state, PlaybackState::Stopping);
            assert_eq!(wake.len(), 1);
            shared.change(|control| control.fail("later error"));
            assert_eq!(shared.lock().status, status);
        }
    }

    #[test]
    fn cleanup_failure_retains_the_original_message_and_blocks_recovery() {
        let (mut fake, calls) = Fake::new();
        fake.fail_close = true;
        let (shared, notifications, worker) = spawn(|| Ok(fake));
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(320))
        );
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Play);
        shared.change(|control| {
            control.fail(PlaybackFailure::Disconnected("capture removed".into()))
        });
        finish(&shared, notifications, worker);
        assert_eq!(
            shared.lock().status.failure,
            Some(PlaybackFailure::CleanupFailed(
                "capture removed; cleanup failed: close failed".into()
            ))
        );
    }

    #[test]
    fn first_negotiated_caps_allow_extra_fields_and_do_not_claim_playing() {
        let requested = capture_config();
        let mut actual = requested.caps.clone();
        let mode = actual.make_mut().structure_mut(0).unwrap();
        mode.set("colorimetry", "bt709");
        mode.set("interlace-mode", "progressive");
        let (shared, wake) = Shared::new(rectangle(320));
        let (source, _sink) = caps_pad(requested, Arc::clone(&shared));
        assert!(source.push_event(gst::event::Caps::new(&actual)));
        assert_eq!(source.current_caps().as_ref(), Some(&actual));
        assert_eq!(shared.lock().status.state, PlaybackState::Starting);
        assert!(shared.lock().status.failure.is_none());
        assert!(wake.is_empty());

        // The startup check removes itself; the caps filter continues enforcing
        // the requested mode during any subsequent negotiation.
        actual
            .make_mut()
            .structure_mut(0)
            .unwrap()
            .set("width", 1280);
        assert!(source.push_event(gst::event::Caps::new(&actual)));
        assert!(shared.lock().status.failure.is_none());
    }

    #[test]
    fn negotiated_mode_mismatches_request_shutdown_with_a_useful_error() {
        for field in [
            "width",
            "height",
            "framerate",
            "drm-format",
            "format",
            "memory",
        ] {
            let requested = capture_config();
            let mut actual = requested.caps.clone();
            if field == "memory" {
                actual.make_mut().set_features(0, None);
            } else {
                let mode = actual.make_mut().structure_mut(0).unwrap();
                match field {
                    "width" => mode.set(field, 1280),
                    "height" => mode.set(field, 720),
                    "framerate" => mode.set(field, gst::Fraction::new(60, 1)),
                    "drm-format" => mode.set(field, "RG24"),
                    "format" => mode.set(field, "NV12"),
                    _ => unreachable!(),
                }
            }
            let (shared, wake) = Shared::new(rectangle(320));
            let (source, _sink) = caps_pad(requested, Arc::clone(&shared));
            assert!(source.push_event(gst::event::Caps::new(&actual)));
            assert_eq!(
                shared.lock().status.state,
                PlaybackState::Stopping,
                "{field}"
            );
            let error = shared.lock().status.failure.clone().unwrap().to_string();
            assert!(
                error.contains("Capture mode mismatch for /dev/video-test"),
                "{error}"
            );
            assert!(
                error.contains("requested") && error.contains("negotiated"),
                "{error}"
            );
            assert!(!error.contains("(string)"), "{error}");
            assert_eq!(wake.len(), 1);
        }
    }

    #[test]
    fn negotiated_caps_after_shutdown_do_not_add_a_failure() {
        let requested = capture_config();
        let mut actual = requested.caps.clone();
        actual
            .make_mut()
            .structure_mut(0)
            .unwrap()
            .set("width", 1280);
        let (shared, _) = Shared::new(rectangle(320));
        let (source, _sink) = caps_pad(requested, Arc::clone(&shared));
        shared.change(Control::stop);
        assert!(source.push_event(gst::event::Caps::new(&actual)));
        assert_eq!(shared.lock().status.state, PlaybackState::Stopping);
        assert!(shared.lock().status.failure.is_none());
    }

    fn spawn(
        create: impl FnOnce() -> io::Result<Fake> + Send + 'static,
    ) -> (Arc<Shared>, Receiver<()>, JoinHandle<()>) {
        spawn_with_capture(|| Ok(capture_config()), |_| create())
    }

    fn spawn_with_capture(
        prepare: impl FnOnce() -> io::Result<CaptureConfig> + Send + 'static,
        create: impl FnOnce(CaptureConfig) -> io::Result<Fake> + Send + 'static,
    ) -> (Arc<Shared>, Receiver<()>, JoinHandle<()>) {
        let (shared, wake) = Shared::new(rectangle(320));
        let worker_shared = Arc::clone(&shared);
        let (notify, notifications) = bounded(1);
        let worker = thread::spawn(move || {
            run(
                &worker_shared,
                wake,
                || {
                    let _ = notify.try_send(());
                },
                prepare,
                create,
            );
        });
        (shared, notifications, worker)
    }

    fn finish(shared: &Shared, notifications: Receiver<()>, worker: JoinHandle<()>) {
        let deadline = Instant::now() + WAIT;
        while shared.lock().status.state != PlaybackState::Stopped {
            notifications
                .recv_deadline(deadline)
                .expect("Worker did not stop");
        }
        worker.join().unwrap();
    }

    #[test]
    fn second_start_panics_without_replacing_the_existing_worker() {
        let (release, gate) = bounded(1);
        let mut worker = None;
        start_worker(&mut worker, move || {
            gate.recv_timeout(WAIT).unwrap();
        })
        .unwrap();
        let first_id = worker.as_ref().unwrap().thread().id();

        let duplicate = catch_unwind(AssertUnwindSafe(|| {
            start_worker(&mut worker, || {}).unwrap();
        }));
        assert!(duplicate.is_err());
        assert_eq!(worker.as_ref().unwrap().thread().id(), first_id);

        release.send(()).unwrap();
        worker.take().unwrap().join().unwrap();
    }

    #[test]
    fn capture_preparation_runs_on_worker_and_preserves_device_caps_and_features() {
        let capture = capture_config();
        let expected_device = capture.device.clone();
        let expected_caps = capture.caps.clone();
        let caller = thread::current().id();
        let (received, configuration) = bounded(1);
        let (fake, calls) = Fake::new();
        let (shared, notifications, worker) = spawn_with_capture(
            move || {
                assert_ne!(thread::current().id(), caller);
                Ok(capture)
            },
            move |capture| {
                assert_ne!(thread::current().id(), caller);
                received.send(capture).unwrap();
                Ok(fake)
            },
        );
        let capture = configuration.recv_timeout(WAIT).unwrap();
        assert_eq!(capture.device, expected_device);
        assert_eq!(capture.caps, expected_caps);
        assert_eq!(shared.lock().status.capture_dimensions, Some((1920, 1080)));
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(320))
        );
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Play);
        shared.change(Control::stop);
        finish(&shared, notifications, worker);
        assert!(shared.lock().status.failure.is_none());
    }

    #[test]
    fn capture_errors_and_invalid_configuration_stop_before_creating_output() {
        let mut missing_device = capture_config();
        missing_device.device.clear();
        let mut unfixed_caps = capture_config();
        unfixed_caps.caps = gst::Caps::new_any();
        for (capture, expected) in [
            (
                Err(io::Error::other("capture query failed")),
                "capture query failed",
            ),
            (
                Ok(missing_device),
                "Capture configuration requires a device path and fixed caps",
            ),
            (
                Ok(unfixed_caps),
                "Capture configuration requires a device path and fixed caps",
            ),
        ] {
            let (shared, notifications, worker) = spawn_with_capture(
                move || capture,
                |_| panic!("Output must not be created without valid capture settings"),
            );
            finish(&shared, notifications, worker);
            assert_eq!(
                shared
                    .lock()
                    .status
                    .failure
                    .as_ref()
                    .map(PlaybackFailure::message),
                Some(expected)
            );
        }
        for caps in [
            "video/x-raw",
            "video/x-raw,width=0,height=1080",
            "video/x-raw,width=1920,height=-1",
            "video/x-raw,width=(string)1920,height=1080",
        ] {
            let mut capture = capture_config();
            capture.caps = caps.parse().unwrap();
            let (shared, notifications, worker) = spawn_with_capture(
                move || Ok(capture),
                |_| panic!("Output must not be created with invalid dimensions"),
            );
            finish(&shared, notifications, worker);
            assert!(shared.lock().status.capture_dimensions.is_none());
            assert_eq!(
                shared
                    .lock()
                    .status
                    .failure
                    .as_ref()
                    .map(PlaybackFailure::message),
                Some("Capture configuration requires positive width and height")
            );
        }
    }

    #[test]
    fn shutdown_during_capture_preparation_prevents_output_creation() {
        let (entered, ready) = bounded(1);
        let (release, gate) = bounded(1);
        let (shared, notifications, worker) = spawn_with_capture(
            move || {
                entered.send(()).unwrap();
                gate.recv_timeout(WAIT).unwrap();
                Ok(capture_config())
            },
            |_| panic!("Output must not be created after cancellation"),
        );
        ready.recv_timeout(WAIT).unwrap();
        shared.change(Control::stop);
        assert_eq!(shared.lock().status.state, PlaybackState::Stopping);
        release.send(()).unwrap();
        finish(&shared, notifications, worker);
        assert!(shared.lock().status.failure.is_none());
        assert!(shared.lock().status.capture_dimensions.is_none());
    }

    #[test]
    fn source_aspect_changes_apply_offsets_without_restarting_playback() {
        let (fake, calls) = Fake::new();
        let (shared, notifications, worker) = spawn(|| Ok(fake));
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(320))
        );
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Play);
        for rectangle in [
            Rectangle::new(120, 0, 720, 540).unwrap(),
            Rectangle::new(0, 67, 960, 405).unwrap(),
        ] {
            shared.change(|control| control.rectangle = Some(rectangle));
            assert_eq!(
                calls.recv_timeout(WAIT).unwrap(),
                Call::Configure(rectangle)
            );
        }
        shared.change(Control::stop);
        finish(&shared, notifications, worker);
        assert_eq!(
            calls.try_iter().collect::<Vec<_>>(),
            [Call::Close, Call::Dropped]
        );
    }

    #[test]
    fn rectangles_coalesce_while_io_is_blocked_and_play_starts_only_once() {
        let (mut fake, calls) = Fake::new();
        let (release, gate) = bounded(1);
        fake.configure_gate = Some(gate);
        let (shared, notifications, worker) = spawn(|| Ok(fake));
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(320))
        );
        for width in 400..=500 {
            shared.change(|control| control.rectangle = Some(rectangle(width)));
        }
        assert_eq!(shared.wake.len(), 1);
        assert_eq!(shared.lock().status.state, PlaybackState::Starting);
        release.send(()).unwrap();
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Play);
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(500))
        );
        shared.change(Control::stop);
        finish(&shared, notifications, worker);
        assert_eq!(
            calls.try_iter().collect::<Vec<_>>(),
            [Call::Close, Call::Dropped]
        );
        assert!(shared.lock().status.failure.is_none());
    }

    #[test]
    fn shutdown_during_startup_prevents_play_and_discards_pending_geometry() {
        let (fake, calls) = Fake::new();
        let (entered, ready) = bounded(1);
        let (release, gate) = bounded(1);
        let (shared, notifications, worker) = spawn(move || {
            entered.send(()).unwrap();
            gate.recv_timeout(WAIT).unwrap();
            Ok(fake)
        });
        ready.recv_timeout(WAIT).unwrap();
        shared.change(Control::stop);
        shared.change(Control::playing);
        assert_eq!(shared.lock().status.state, PlaybackState::Stopping);
        assert_eq!(shared.lock().rectangle, None);
        release.send(()).unwrap();
        finish(&shared, notifications, worker);
        assert_eq!(
            calls.try_iter().collect::<Vec<_>>(),
            [Call::Close, Call::Dropped]
        );
        shared.change(|control| {
            control.playing();
            control.fail("late error");
        });
        assert_eq!(shared.lock().status.state, PlaybackState::Stopped);
        assert!(shared.lock().status.failure.is_none());
    }

    #[test]
    fn stopped_is_published_only_after_cleanup_and_status_never_waits_for_io() {
        let (mut fake, calls) = Fake::new();
        let (release, gate) = bounded(1);
        fake.close_gate = Some(gate);
        let (shared, notifications, worker) = spawn(|| Ok(fake));
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(320))
        );
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Play);
        shared.change(Control::playing);
        assert_eq!(shared.lock().status.state, PlaybackState::Playing);
        shared.change(Control::stop);
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Close);
        assert_eq!(shared.lock().status.state, PlaybackState::Stopping);
        assert!(calls.is_empty());
        release.send(()).unwrap();
        finish(&shared, notifications, worker);
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Dropped);
    }

    #[test]
    fn startup_failure_play_failure_cleanup_failure_and_panic_remain_reported() {
        let (shared, notifications, worker) = spawn(|| Err(io::Error::other("create failed")));
        finish(&shared, notifications, worker);
        assert_eq!(
            shared
                .lock()
                .status
                .failure
                .as_ref()
                .map(PlaybackFailure::message),
            Some("create failed")
        );

        for play in [PlayResult::Fail, PlayResult::Panic] {
            let (mut fake, calls) = Fake::new();
            let panics = matches!(play, PlayResult::Panic);
            fake.play = play;
            fake.fail_close = true;
            let (shared, notifications, worker) = spawn(|| Ok(fake));
            finish(&shared, notifications, worker);
            assert_eq!(calls.try_iter().last(), Some(Call::Dropped));
            let status = &shared.lock().status;
            if panics {
                assert_eq!(
                    status.failure.as_ref().map(PlaybackFailure::message),
                    Some("Playback worker panicked")
                );
            } else {
                assert_eq!(
                    status.failure.as_ref().map(PlaybackFailure::message),
                    Some("play failed; cleanup failed: close failed")
                );
            }
        }
    }

    #[test]
    fn bus_reports_only_pipeline_playing_preserves_first_failure_and_never_queues() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let child = gst::Bin::new();
        let (shared, wake) = Shared::new(rectangle(320));
        watch_bus(&pipeline, Arc::clone(&shared)).unwrap();
        let playing = || {
            gst::message::StateChanged::builder(
                gst::State::Paused,
                gst::State::Playing,
                gst::State::VoidPending,
            )
        };
        pipeline
            .post_message(playing().src(&child).build())
            .unwrap();
        assert_eq!(shared.lock().status.state, PlaybackState::Starting);
        pipeline
            .post_message(playing().src(&pipeline).build())
            .unwrap();
        assert_eq!(shared.lock().status.state, PlaybackState::Playing);
        pipeline
            .post_message(
                gst::message::Error::builder(gst::CoreError::Failed, "first error")
                    .src(&pipeline)
                    .build(),
            )
            .unwrap();
        pipeline
            .post_message(gst::message::Eos::builder().src(&pipeline).build())
            .unwrap();
        pipeline
            .post_message(playing().src(&pipeline).build())
            .unwrap();
        assert_eq!(shared.lock().status.state, PlaybackState::Stopping);
        assert!(
            shared
                .lock()
                .status
                .failure
                .as_ref()
                .unwrap()
                .message()
                .starts_with("first error")
        );
        assert_eq!(wake.len(), 1);
        assert!(pipeline.bus().unwrap().pop().is_none());

        let eos_pipeline = gst::Pipeline::new();
        let (eos_shared, _) = Shared::new(rectangle(320));
        watch_bus(&eos_pipeline, Arc::clone(&eos_shared)).unwrap();
        eos_pipeline
            .post_message(gst::message::Eos::builder().src(&eos_pipeline).build())
            .unwrap();
        assert_eq!(
            eos_shared
                .lock()
                .status
                .failure
                .as_ref()
                .map(PlaybackFailure::message),
            Some("Unexpected end of video stream")
        );
    }

    #[test]
    fn invalid_rectangles_are_rejected_before_native_calls() {
        for (x, y, w, h) in [
            (0, 0, 0, 1),
            (0, 0, 1, -1),
            (-1, 0, 1, 1),
            (0, -1, 1, 1),
            (i32::MAX, 0, 1, 1),
            (0, i32::MAX, 1, 1),
        ] {
            assert_eq!(
                Rectangle::new(x, y, w, h).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}
