use crate::{
    CaptureFormat, FrameState, HardwarePlayback, HardwarePlaybackConfig, LOG_TARGET,
    PipelineRecipe, PlaybackPath, format_caps,
    frame_tap::FrameTap,
    frames::{Arrivals, FrameEvent, FrameMonitor, frame_interval},
    output::Output,
    recipes,
    screenshot::{ImageCaptureRequest, ScreenshotConsumer, ScreenshotRequest},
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

/// Display area in Wayland logical coordinates relative to the video host.
/// Normalized source crop applied as presentation-only sink metadata.
/// Values are fractions of the complete video frame and stay inside `[0, 1]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewCrop {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl ViewCrop {
    pub const WHOLE_FRAME: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    pub fn new(x: f64, y: f64, width: f64, height: f64) -> io::Result<Self> {
        let right = x + width;
        let bottom = y + height;
        if ![x, y, width, height, right, bottom]
            .into_iter()
            .all(f64::is_finite)
            || x < 0.0
            || y < 0.0
            || width <= 0.0
            || height <= 0.0
            || right > 1.0 + 1e-9
            || bottom > 1.0 + 1e-9
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Invalid view crop",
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
pub struct Rectangle {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) width: i32,
    pub(crate) height: i32,
}

impl Rectangle {
    /// Position and size in logical coordinates, relative to the video host.
    pub fn bounds(self) -> (i32, i32, i32, i32) {
        (self.x, self.y, self.width, self.height)
    }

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
    /// Capture caps are verified and playback was requested, but the pipeline
    /// has not yet confirmed Playing. A source in standby can remain here.
    WaitingForFirstFrame,
    Playing,
    Stopping,
    Stopped,
}

/// A coalesced snapshot, not a transition history. Playing is GStreamer's
/// pipeline state, not evidence of a displayed frame. Failure survives shutdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaybackStatus {
    pub state: PlaybackState,
    /// Classified after requesting playback, including first-frame startup waits.
    /// Lifecycle/failure state takes precedence.
    pub frames: FrameState,
    /// Good buffers arriving at the sink per second, in hundredths. Sampled no
    /// more than every 250 ms; None until measured. Not compositor/display FPS.
    pub fps_hundredths: Option<u32>,
    /// Prepared capture dimensions, independent of HDMI source dimensions.
    /// None until capture preparation succeeds; caps validation follows later.
    pub capture_dimensions: Option<(u32, u32)>,
    /// Prepared capture encoding and nominal frame rate, independent of HDMI
    /// timing and measured sink FPS. Neither implies successful negotiation.
    pub capture_format: Option<CaptureFormat>,
    pub capture_frame_rate: Option<(i32, i32)>,
    /// Selected attempt, retained on failure; not proof of frame presentation.
    pub path: Option<PlaybackPath>,
    /// Selected Hardware path metadata, retained on failure.
    pub hardware: Option<HardwarePlayback>,
    /// Failed candidates in this start, in attempted order.
    pub attempt_failures: Vec<(PlaybackPath, PlaybackFailure)>,
    pub failure: Option<PlaybackFailure>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlaybackFailure {
    /// Preparation failed before playback; retain the kind for recovery policy.
    Startup {
        kind: io::ErrorKind,
        message: String,
    },
    /// An explicit path error permits the next recipe. The kind retains the
    /// actual reason; missing frames alone never produce this failure.
    PathUnavailable {
        kind: io::ErrorKind,
        message: String,
    },
    /// The capture connection is unusable; USB presence is observed separately.
    Disconnected(String),
    Other(String),
    /// Native resources could not be safely released; do not start a replacement.
    CleanupFailed(String),
}

impl PlaybackFailure {
    pub fn message(&self) -> &str {
        match self {
            Self::Startup { message, .. } | Self::PathUnavailable { message, .. } => message,
            Self::Disconnected(message) | Self::Other(message) | Self::CleanupFailed(message) => {
                message
            }
        }
    }

    pub(crate) fn append_cleanup_error(&mut self, error: &io::Error) {
        *self = Self::CleanupFailed(format!("{}; cleanup failed: {error}", self.message()));
    }
}

impl fmt::Display for PlaybackFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.message())
    }
}

impl From<io::Error> for PlaybackFailure {
    fn from(error: io::Error) -> Self {
        let kind = error.kind();
        let message = error.to_string();
        if kind == io::ErrorKind::Unsupported {
            Self::PathUnavailable { kind, message }
        } else {
            Self::Startup { kind, message }
        }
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

/// Application-selected advertised mode, not an opened device or negotiated stream.
/// The recipe supplies allocation/memory caps independently of this mode's features.
#[derive(Debug)]
pub struct CaptureConfig {
    pub device: PathBuf,
    pub caps: gst::Caps,
}

/// One capture mode, with bounded startup fallback. All GStreamer operations run on its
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
    frames: FrameTap,
    screenshots: Option<ScreenshotConsumer>,
}

impl Playback {
    /// Create the host on the UI thread. Call start() once to launch its worker.
    pub fn new(
        connection: &Connection,
        globals: &GlobalList,
        parent: &WlSurface,
        rectangle: Rectangle,
        crop: Option<ViewCrop>,
    ) -> io::Result<Self> {
        let (target, events) = Target::new(connection, globals, parent)?;
        let (shared, wake) = Shared::new_with_crop(rectangle, crop);
        let frames = FrameTap::new();
        Ok(Self {
            shared,
            worker: None,
            wake,
            events,
            target: Arc::new(target),
            frames,
            screenshots: None,
        })
    }

    /// Prepare capture and try matching recipes in the supplied order.
    /// wake_ui must be nonblocking; it may run on the worker thread.
    ///
    /// # Panics
    /// Panics if a worker was already started, including after it has stopped.
    pub fn start(
        &mut self,
        order: Vec<PlaybackPath>,
        hardware: HardwarePlaybackConfig,
        prepare_capture: impl FnOnce() -> io::Result<CaptureConfig> + Send + 'static,
        wake_ui: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<()> {
        let wake_ui: Arc<dyn Fn() + Send + Sync> = Arc::new(wake_ui);
        self.screenshots = Some(ScreenshotConsumer::start(
            self.frames.clone(),
            Arc::clone(&wake_ui),
        )?);
        let worker_shared = Arc::clone(&self.shared);
        let worker_target = Arc::clone(&self.target);
        let worker_frames = self.frames.clone();
        let stop_frames = self.frames.clone();
        let wake = self.wake.clone();
        start_worker(&mut self.worker, order, move |order| {
            let wake_ui = Arc::clone(&wake_ui);
            run(
                &worker_shared,
                wake,
                move || wake_ui(),
                prepare_capture,
                order,
                hardware,
                |capture, recipe| {
                    let mut output = Output::new(Arc::clone(&worker_target))?;
                    let prepared = (|| -> io::Result<()> {
                        watch_bus(output.pipeline(), Arc::clone(&worker_shared))?;
                        let (source, caps) = output.capture(capture, recipe, &worker_frames)?;
                        watch_corruption(
                            &source,
                            Arc::clone(&worker_shared),
                            recipe.format == CaptureFormat::Mjpeg,
                        )?;
                        watch_caps(
                            &source,
                            CaptureConfig {
                                device: capture.device.clone(),
                                caps,
                            },
                            Arc::clone(&worker_shared),
                        )?;
                        watch_frames(&output.sink_pad()?, Arc::clone(&worker_shared))?;
                        Ok(())
                    })();
                    if let Err(error) = prepared {
                        let mut failure = PlaybackFailure::from(error);
                        if let Err(error) = output.close() {
                            failure.append_cleanup_error(&error);
                        }
                        Err(failure)
                    } else {
                        Ok(output)
                    }
                },
            );
            stop_frames.advance_generation();
        })
    }

    pub fn current_status(&self) -> PlaybackStatus {
        self.shared.lock().status.clone()
    }

    /// Shared good-frame tap on `capture-integrity:src`.
    pub fn frame_tap(&self) -> FrameTap {
        self.frames.clone()
    }

    /// Queue a one-shot screenshot of the latest captured frame.
    pub fn request_screenshot(&self, request: ScreenshotRequest) -> io::Result<()> {
        let screenshots = self.screenshots.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "Screenshot capture is not ready",
            )
        })?;
        screenshots.request(request)
    }

    /// Completed screenshot path or error message, once.
    pub fn take_screenshot_result(&self) -> Option<Result<PathBuf, String>> {
        self.screenshots
            .as_ref()
            .and_then(ScreenshotConsumer::take_result)
    }

    /// Queue one PNG image encode for a consumer such as clipboard or OCR.
    pub fn request_image(&self, request: ImageCaptureRequest) -> io::Result<()> {
        let screenshots = self.screenshots.as_ref().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotConnected,
                "Screenshot capture is not ready",
            )
        })?;
        screenshots.request_image(request)
    }

    /// Completed encoded image bytes or error message, once.
    pub fn take_image_result(&self) -> Option<Result<Vec<u8>, String>> {
        self.screenshots
            .as_ref()
            .and_then(ScreenshotConsumer::take_image_result)
    }

    /// Latest unflagged buffer arrival at the video sink, not compositor presentation.
    /// Reading it does not cause I/O or wake the UI for each frame.
    pub fn last_frame_at(&self) -> Option<Instant> {
        self.shared
            .arrivals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .last
    }

    /// Consume a coalesced first-frame/gap/resume hint for application policy.
    /// It survives intervening status updates until consumed; each stream starts
    /// with no pending hint. A hint does not establish HDMI loss or a mode change.
    pub fn take_frame_hint(&self) -> bool {
        std::mem::take(&mut self.shared.lock().frame_hint)
    }

    pub fn set_rectangle(&self, rectangle: Rectangle) {
        self.shared.change(|control| {
            if !control.shutdown_requested && control.status.state != PlaybackState::Stopped {
                control.rectangle = Some(rectangle);
                control.requested_rectangle = rectangle;
            }
        });
    }

    pub fn set_view_crop(&self, crop: Option<ViewCrop>) {
        self.shared.change(|control| {
            if !control.shutdown_requested && control.status.state != PlaybackState::Stopped {
                control.crop = Some(crop);
                control.requested_crop = crop;
            }
        });
    }

    /// Apply one layout snapshot so rectangle and view crop update together.
    pub fn set_presentation(&self, rectangle: Rectangle, crop: Option<ViewCrop>) {
        self.shared.change(|control| {
            if !control.shutdown_requested && control.status.state != PlaybackState::Stopped {
                control.rectangle = Some(rectangle);
                control.requested_rectangle = rectangle;
                control.crop = Some(crop);
                control.requested_crop = crop;
            }
        });
    }

    pub fn request_shutdown(&self) {
        self.frames.advance_generation();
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
    order: Vec<PlaybackPath>,
    task: impl FnOnce(Vec<PlaybackPath>) + Send + 'static,
) -> io::Result<()> {
    assert!(worker.is_none(), "Playback worker has already been started");
    *worker = Some(
        thread::Builder::new()
            .name("video-playback".into())
            .spawn(move || task(order))?,
    );
    Ok(())
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.request_shutdown();
        self.screenshots.take();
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
    requested_rectangle: Rectangle,
    crop: Option<Option<ViewCrop>>,
    requested_crop: Option<ViewCrop>,
    shutdown_requested: bool,
    attempt: usize,
    commit: bool,
    dirty: bool,
    frame_hint: bool,
    // These callbacks can arrive in either order during an async state change.
    capture_verified: bool,
    play_requested: bool,
}

impl Control {
    fn stopping(&self) -> bool {
        matches!(
            self.status.state,
            PlaybackState::Stopping | PlaybackState::Stopped
        )
    }

    fn stop(&mut self) {
        self.shutdown_requested = true;
        self.begin_stop();
    }

    fn begin_stop(&mut self) {
        if !self.stopping() {
            self.status.state = PlaybackState::Stopping;
            self.status.fps_hundredths = None;
            self.rectangle = None;
            self.crop = None;
            self.frame_hint = false;
            self.dirty = true;
        }
    }

    fn playing(&mut self) {
        if matches!(
            self.status.state,
            PlaybackState::Starting | PlaybackState::WaitingForFirstFrame
        ) {
            self.status.state = PlaybackState::Playing;
            self.dirty = true;
        }
    }

    fn capture_verified(&mut self) {
        self.capture_verified = true;
        self.update_startup();
    }

    fn play_requested(&mut self) {
        // A live sink can wait asynchronously for input. Report the selected
        // recipe once the play request is accepted, without requiring frames.
        if !self.play_requested
            && !self.stopping()
            && let Some(path) = self.status.path
        {
            log::info!(target: LOG_TARGET,
                "Playback configured: using {path:?} pipeline; prior failures: {}",
                self.status.attempt_failures.len()
            );
        }
        self.play_requested = true;
        self.update_startup();
    }

    fn update_startup(&mut self) {
        if self.status.state == PlaybackState::Starting
            && self.capture_verified
            && self.play_requested
        {
            self.status.state = PlaybackState::WaitingForFirstFrame;
            self.dirty = true;
        }
    }

    fn fail(&mut self, error: impl Into<PlaybackFailure>) {
        let error = error.into();
        if self.status.state != PlaybackState::Stopped
            && (self.status.failure.is_none() || matches!(error, PlaybackFailure::CleanupFailed(_)))
        {
            self.status.failure = Some(error);
            self.begin_stop();
            self.dirty = true;
        }
    }
}

struct Shared {
    control: Mutex<Control>,
    arrivals: Mutex<Arrivals>,
    wake: Sender<()>,
}

impl Shared {
    #[cfg(test)]
    fn new(rectangle: Rectangle) -> (Arc<Self>, Receiver<()>) {
        Self::new_with_crop(rectangle, None)
    }

    fn new_with_crop(rectangle: Rectangle, crop: Option<ViewCrop>) -> (Arc<Self>, Receiver<()>) {
        let (wake, receiver) = bounded(1);
        (
            Arc::new(Self {
                control: Mutex::new(Control {
                    status: PlaybackStatus {
                        state: PlaybackState::Starting,
                        frames: FrameState::Awaiting,
                        fps_hundredths: None,
                        capture_dimensions: None,
                        capture_format: None,
                        capture_frame_rate: None,
                        path: None,
                        hardware: None,
                        attempt_failures: Vec::new(),
                        failure: None,
                    },
                    rectangle: Some(rectangle),
                    requested_rectangle: rectangle,
                    crop: Some(crop),
                    requested_crop: crop,
                    shutdown_requested: false,
                    attempt: 0,
                    commit: false,
                    dirty: true,
                    frame_hint: false,
                    capture_verified: false,
                    play_requested: false,
                }),
                arrivals: Mutex::new(Arrivals::default()),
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

    fn change_attempt(&self, attempt: usize, update: impl FnOnce(&mut Control)) {
        self.change(|control| {
            if control.attempt == attempt {
                update(control);
            }
        });
    }

    fn begin_attempt(&self, path: PlaybackPath, hardware: Option<HardwarePlayback>) -> bool {
        let mut control = self.lock();
        if control.shutdown_requested {
            return false;
        }
        control.attempt += 1;
        control.status.state = PlaybackState::Starting;
        control.status.frames = FrameState::Awaiting;
        control.status.fps_hundredths = None;
        control.status.path = Some(path);
        control.status.hardware = hardware;
        control.status.failure = None;
        control.capture_verified = false;
        control.play_requested = false;
        control.frame_hint = false;
        control.rectangle = Some(control.requested_rectangle);
        control.crop = Some(control.requested_crop);
        control.dirty = true;
        *self
            .arrivals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arrivals::default();
        true
    }

    fn record_frames(&self, attempt: usize, now: Instant, count: u64) {
        let control = self.lock();
        if control.attempt != attempt || control.stopping() {
            return;
        }
        let wake = self
            .arrivals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .record(now, count);
        if wake {
            let _ = self.wake.try_send(());
        }
    }

    fn check_frames(&self, monitor: &mut FrameMonitor, now: Instant) -> Option<Instant> {
        let (check, count, last) = {
            let mut arrivals = self
                .arrivals
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let check = monitor.check(&mut arrivals, now);
            (check, arrivals.count, arrivals.last)
        };
        if let Some((previous, current)) = check.corrupted_increase {
            log::debug!(target: LOG_TARGET, "Consecutive corrupted video frames: {previous} -> {current}");
        }
        let mut control = self.lock();
        if control.stopping() {
            return None;
        }
        if control.status.frames != FrameState::Corrupted
            && let Some((consecutive, maximum)) = check.corruption
        {
            log::warn!(target: LOG_TARGET,
                "Excessive consecutive corrupted video frames: {consecutive} (maximum {maximum}; maybe OK if no signal)"
            );
        }
        if control.status.frames == FrameState::Corrupted && check.state != FrameState::Corrupted {
            log::info!(target: LOG_TARGET,
                "Video frames restored after excessive corruption; frames={count}"
            );
        }
        if control.status.frames != check.state {
            control.status.frames = check.state;
            control.dirty = true;
        }
        if control.status.fps_hundredths != check.fps_hundredths {
            control.status.fps_hundredths = check.fps_hundredths;
            control.dirty = true;
        }
        if !check.events.is_empty() && !control.frame_hint {
            control.frame_hint = true;
            control.dirty = true;
        }
        drop(control);
        for event in check.events {
            match event {
                FrameEvent::Started => {
                    log::info!(target: LOG_TARGET, "Video frames started; frames={count}")
                }
                FrameEvent::Gap => {
                    log::debug!(target: LOG_TARGET, "Video frame gap detected; frames={count}")
                }
                FrameEvent::Stalled => {
                    log::info!(target: LOG_TARGET, "Video frames stalled; frames={count}, last arrival={last:?}")
                }
                FrameEvent::Resumed => {
                    log::info!(target: LOG_TARGET, "Video frames resumed; frames={count}")
                }
            }
        }
        check.deadline
    }
}

// This private seam exercises blocking/failing native operations without a
// compositor. Neither native objects nor the trait escape the package.
pub(crate) trait Backend {
    fn configure(&mut self, rectangle: Rectangle) -> io::Result<()>;
    fn configure_crop(&mut self, _crop: Option<ViewCrop>) -> io::Result<()> {
        Ok(())
    }
    fn play(&mut self) -> io::Result<()>;
    fn close(self) -> io::Result<()>;
}

fn run<B: Backend>(
    shared: &Shared,
    wake: Receiver<()>,
    wake_ui: impl Fn(),
    prepare_capture: impl FnOnce() -> io::Result<CaptureConfig>,
    order: Vec<PlaybackPath>,
    hardware: HardwarePlaybackConfig,
    mut create: impl FnMut(&CaptureConfig, &PipelineRecipe) -> Result<B, PlaybackFailure>,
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
        let (rate, interval) = capture
            .caps
            .structure(0)
            .and_then(|mode| mode.get::<gst::Fraction>("framerate").ok())
            .and_then(|rate| {
                frame_interval(rate.numer(), rate.denom()).map(|interval| (rate, interval))
            })
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Capture configuration requires a positive frame rate",
                )
            })?;
        let format = CaptureFormat::from_caps(&capture.caps)?;
        shared.change(|control| {
            if !control.stopping() {
                control.status.capture_dimensions = Some(dimensions);
                control.status.capture_format = Some(format);
                control.status.capture_frame_rate = Some((rate.numer(), rate.denom()));
                control.dirty = true;
            }
        });
        for recipe in recipes(format, &order, &hardware) {
            if !shared.begin_attempt(recipe.kind, recipe.hardware.clone()) {
                return Ok(());
            }
            let hardware = recipe
                .hardware
                .as_ref()
                .map(|hardware| {
                    format!(
                        " on {} [{}]",
                        hardware.device.display(),
                        hardware.output.label()
                    )
                })
                .unwrap_or_default();
            log::info!(
                target: LOG_TARGET,
                "Starting {:?} playback for {format}{hardware}: {}",
                recipe.kind,
                recipe.snippet
            );
            match create(&capture, &recipe) {
                Ok(mut output) => {
                    if let Err(error) = drive(&mut output, shared, wake.clone(), &wake_ui, interval)
                    {
                        shared.change(|control| control.fail(PlaybackFailure::from(error)));
                    }
                    if let Err(error) = output.close() {
                        shared.change(|control| match control.status.failure.as_mut() {
                            Some(first) => first.append_cleanup_error(&error),
                            None => {
                                control.status.failure =
                                    Some(PlaybackFailure::CleanupFailed(error.to_string()))
                            }
                        });
                    }
                }
                Err(failure) => shared.change(|control| control.fail(failure)),
            }
            let mut control = shared.lock();
            let Some(failure) = control.status.failure.clone() else {
                return Ok(());
            };
            control
                .status
                .attempt_failures
                .push((recipe.kind, failure.clone()));
            control.dirty = true;
            if control.shutdown_requested
                || !matches!(failure, PlaybackFailure::PathUnavailable { .. })
            {
                return Ok(());
            }
            let hardware = recipe
                .hardware
                .as_ref()
                .map(|hardware| {
                    format!(
                        " on {} [{}]",
                        hardware.device.display(),
                        hardware.output.label()
                    )
                })
                .unwrap_or_default();
            log::warn!(
                target: LOG_TARGET,
                "{:?} playback unavailable{hardware}: {failure}",
                recipe.kind
            );
        }
        shared.change(|control| {
            if control.shutdown_requested {
                return;
            }
            let kind = exhausted_kind(&control.status.attempt_failures);
            let attempts = control
                .status
                .attempt_failures
                .iter()
                .map(|(path, error)| format!("{path:?}: {error}"))
                .collect::<Vec<_>>()
                .join("; ");
            let message =
                format!("No usable playback recipe for {format} in {order:?}. {attempts}");
            log::warn!(target: LOG_TARGET, "{message}");
            control.status.failure = Some(PlaybackFailure::Startup { kind, message });
            control.begin_stop();
            control.dirty = true;
        });
        Ok(())
    }));
    match result {
        Ok(Err(error)) => shared.change(|control| {
            control.fail(PlaybackFailure::Startup {
                kind: error.kind(),
                message: error.to_string(),
            });
        }),
        Err(_) => shared.change(|control| control.fail("Playback worker panicked")),
        Ok(Ok(())) => {}
    }
    {
        let mut control = shared.lock();
        control.status.state = PlaybackState::Stopped;
        control.status.fps_hundredths = None;
    }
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
    interval: Duration,
) -> io::Result<()> {
    let mut monitor = None;
    let mut applied = None;
    let mut applied_crop = None;
    loop {
        let deadline = monitor
            .as_mut()
            .and_then(|monitor| shared.check_frames(monitor, Instant::now()));
        let (dirty, stopping, rectangle, crop) = {
            let mut control = shared.lock();
            (
                std::mem::take(&mut control.dirty),
                control.stopping(),
                control.rectangle.take(),
                control.crop.take(),
            )
        };
        if dirty {
            wake_ui();
        }
        if stopping {
            return Ok(());
        }
        let rectangle_pending = rectangle.is_some();
        let mut configured = false;
        if let Some(rectangle) = rectangle
            && applied != Some(rectangle)
        {
            output.configure(rectangle)?;
            applied = Some(rectangle);
            configured = true;
        }
        if let Some(crop) = crop
            && applied_crop != Some(crop)
        {
            output.configure_crop(crop)?;
            applied_crop = Some(crop);
            configured = true;
        }
        if configured {
            shared.lock().commit = true;
            wake_ui();
        }
        if rectangle_pending {
            if monitor.is_none() && !shared.lock().stopping() {
                output.play()?;
                shared.change(Control::play_requested);
                monitor = Some(FrameMonitor::new(Instant::now(), interval));
            }
            continue;
        }
        let result = match deadline {
            Some(deadline) => wake.recv_deadline(deadline),
            None => wake.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match result {
            Ok(()) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

// Observe the first source CAPS event before the filter. Extra negotiated fields
// are allowed; every requested constraint, including memory features, must hold.
fn watch_caps(pad: &gst::Pad, requested: CaptureConfig, shared: Arc<Shared>) -> io::Result<()> {
    let attempt = shared.lock().attempt;
    pad.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
        let Some(gst::EventView::Caps(event)) = info.event().map(|event| event.view()) else {
            return gst::PadProbeReturn::Ok;
        };
        let stopping = {
            let control = shared.lock();
            control.stopping() || control.attempt != attempt
        };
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
                shared.change_attempt(attempt, Control::capture_verified);
            } else {
                shared.change_attempt(attempt, |control| {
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
    let attempt = shared.lock().attempt;
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |_, info| {
            let now = Instant::now();
            let count = if let Some(list) = info.buffer_list() {
                list.len() as u64
            } else {
                u64::from(info.buffer().is_some())
            };
            shared.record_frames(attempt, now, count);
            gst::PadProbeReturn::Ok
        },
    )
    .ok_or_else(|| io::Error::other("Cannot install video frame monitor"))?;
    Ok(())
}

// Runs before identity drops flagged buffers. MJPEG frames are validated here
// and marked corrupted so identity drops structurally malformed frames before
// decoding; the callback reports flags and recovery decisions belong to the worker.
fn watch_corruption(pad: &gst::Pad, shared: Arc<Shared>, validate_jpeg: bool) -> io::Result<()> {
    let attempt = shared.lock().attempt;
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |_, info| {
            let active = {
                let control = shared.lock();
                control.attempt == attempt && !control.stopping()
            };
            if !active {
                return gst::PadProbeReturn::Ok;
            }
            if validate_jpeg {
                if let Some(buffer) = info.buffer_mut() {
                    validate_jpeg_buffer(buffer.make_mut());
                } else if let Some(list) = info.buffer_list_mut() {
                    let list = list.make_mut();
                    for index in 0..list.len() {
                        if let Some(buffer) = list.get_mut(index) {
                            validate_jpeg_buffer(buffer);
                        }
                    }
                }
            }
            let mut arrivals = shared
                .arrivals
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut wake = false;
            if let Some(list) = info.buffer_list() {
                for buffer in list.iter() {
                    wake |= arrivals
                        .record_corruption(buffer.flags().contains(gst::BufferFlags::CORRUPTED));
                }
            } else if let Some(buffer) = info.buffer() {
                wake = arrivals
                    .record_corruption(buffer.flags().contains(gst::BufferFlags::CORRUPTED));
            }
            drop(arrivals);
            if wake {
                let _ = shared.wake.try_send(());
            }
            gst::PadProbeReturn::Ok
        },
    )
    .ok_or_else(|| io::Error::other("Cannot install capture corruption counter"))?;
    Ok(())
}

fn validate_jpeg_buffer(buffer: &mut gst::BufferRef) {
    if buffer.flags().contains(gst::BufferFlags::CORRUPTED) {
        return;
    }
    let valid = buffer
        .map_readable()
        .map(|data| crate::jpeg::is_valid_mjpeg_frame(&data))
        .unwrap_or(false);
    if !valid {
        let flags = buffer.flags() | gst::BufferFlags::CORRUPTED;
        buffer.set_flags(flags);
    }
}

fn watch_bus(pipeline: &gst::Pipeline, shared: Arc<Shared>) -> io::Result<()> {
    let bus = pipeline
        .bus()
        .ok_or_else(|| io::Error::other("Pipeline has no bus"))?;
    let pipeline = pipeline.downgrade();
    let attempt = shared.lock().attempt;
    bus.set_sync_handler(move |_, message| {
        match message.view() {
            gst::MessageView::Error(error) => shared.change_attempt(attempt, |control| {
                control.fail(classify_error(error));
            }),
            gst::MessageView::Eos(_) => shared.change_attempt(attempt, |control| {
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
                shared.change_attempt(attempt, Control::playing)
            }
            _ => {}
        }
        // No GLib loop or accumulating bus queue. UI callbacks run on our worker,
        // never inside this synchronous GStreamer callback.
        gst::BusSyncReply::Drop
    });
    Ok(())
}

/// Normalizes a GStreamer resource failure for device access reporting.
pub fn gst_resource_error_kind(resource: gst::ResourceError) -> io::ErrorKind {
    match resource {
        gst::ResourceError::NotAuthorized => io::ErrorKind::PermissionDenied,
        gst::ResourceError::NotFound => io::ErrorKind::NotFound,
        gst::ResourceError::Busy => io::ErrorKind::WouldBlock,
        _ => io::ErrorKind::Other,
    }
}

/// Chooses the settled kind after every recipe failed. Access failures survive
/// fallback so the device status can still distinguish busy/permission from other
/// startup failures.
fn exhausted_kind(attempts: &[(PlaybackPath, PlaybackFailure)]) -> io::ErrorKind {
    let any = |kind| {
        attempts.iter().any(|(_, error)| {
            matches!(
                error,
                PlaybackFailure::PathUnavailable { kind: error_kind, .. } if *error_kind == kind
            )
        })
    };
    if attempts.iter().all(|(_, error)| {
        matches!(
            error,
            PlaybackFailure::PathUnavailable {
                kind: io::ErrorKind::Unsupported,
                ..
            }
        )
    }) {
        io::ErrorKind::Unsupported
    } else if any(io::ErrorKind::PermissionDenied) {
        io::ErrorKind::PermissionDenied
    } else if any(io::ErrorKind::WouldBlock) || any(io::ErrorKind::ResourceBusy) {
        io::ErrorKind::WouldBlock
    } else {
        io::ErrorKind::Other
    }
}

fn classify_error(error: &gst::message::Error) -> PlaybackFailure {
    let origin = error.src().map(|source| source.name());
    let origin = origin.as_deref().unwrap_or("pipeline");
    let value = error.error();
    let message = format!("{origin}: {value} ({:?})", error.debug());
    let resource = value.kind::<gst::ResourceError>();
    if origin == "capture-source"
        && let Some(resource) = resource.as_ref()
        && *resource != gst::ResourceError::Settings
    {
        return match resource {
            gst::ResourceError::NotAuthorized
            | gst::ResourceError::NotFound
            | gst::ResourceError::Busy => PlaybackFailure::PathUnavailable {
                kind: gst_resource_error_kind(*resource),
                message,
            },
            _ => PlaybackFailure::Disconnected(message),
        };
    }
    let flow = error
        .details()
        .and_then(|details| details.get::<i32>("flow-return").ok());
    let unsupported = matches!(
        value.kind::<gst::CoreError>(),
        Some(
            gst::CoreError::Negotiation
                | gst::CoreError::Caps
                | gst::CoreError::MissingPlugin
                | gst::CoreError::NotImplemented
        )
    ) || matches!(
        value.kind::<gst::StreamError>(),
        Some(
            gst::StreamError::CodecNotFound
                | gst::StreamError::NotImplemented
                | gst::StreamError::Format
                | gst::StreamError::WrongType
        )
    ) || flow.is_some_and(|flow| {
        flow == gst::FlowError::NotNegotiated as i32 || flow == gst::FlowError::NotSupported as i32
    }) || (origin == "capture-source"
        && resource == Some(gst::ResourceError::Settings));
    if unsupported {
        return PlaybackFailure::PathUnavailable {
            kind: io::ErrorKind::Unsupported,
            message,
        };
    }
    let processing = matches!(
        origin,
        "capture-decoder" | "capture-converter" | "capture-export" | "capture-parser"
    );
    let presentation = origin == "video-sink"
        && matches!(
            resource,
            Some(
                gst::ResourceError::Settings
                    | gst::ResourceError::Write
                    | gst::ResourceError::Failed
            )
        );
    if presentation
        || (processing
            && (resource.is_some()
                || matches!(
                    value.kind::<gst::LibraryError>(),
                    Some(
                        gst::LibraryError::Init
                            | gst::LibraryError::Settings
                            | gst::LibraryError::Failed
                    )
                )
                || value.matches(gst::StreamError::Decode)))
    {
        let kind = resource.map_or(io::ErrorKind::Other, gst_resource_error_kind);
        PlaybackFailure::PathUnavailable { kind, message }
    } else {
        PlaybackFailure::Other(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    const WAIT: Duration = Duration::from_secs(3);

    #[derive(Debug, PartialEq)]
    enum Call {
        Configure(Rectangle),
        Crop(ViewCrop),
        Play,
        Close,
        Dropped,
    }

    #[derive(Default)]
    enum PlayResult {
        #[default]
        Ok,
        Fail,
        Unavailable,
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
        fn configure_crop(&mut self, crop: Option<ViewCrop>) -> io::Result<()> {
            if let Some(crop) = crop {
                self.calls.try_send(Call::Crop(crop)).unwrap();
            }
            Ok(())
        }
        fn play(&mut self) -> io::Result<()> {
            self.calls.try_send(Call::Play).unwrap();
            match self.play {
                PlayResult::Ok => Ok(()),
                PlayResult::Fail => Err(io::Error::other("play failed")),
                PlayResult::Unavailable => Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "test negotiation failed",
                )),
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

    fn test_gpu_config() -> HardwarePlaybackConfig {
        HardwarePlaybackConfig {
            selected_device: None,
            compositor_formats: None,
            capabilities: vec![crate::HardwarePipelineCapabilities {
                device: "/dev/dri/renderD128".into(),
                label: Some("Test GPU".into()),
                backend: crate::HardwarePipelineBackend::VaApi {
                    device_numbers: Vec::new(),
                    decoders: std::collections::BTreeMap::from([(
                        "jpeg".into(),
                        "vajpegdec".into(),
                    )]),
                    encoders: std::collections::BTreeMap::new(),
                    postproc: Some(crate::PostprocPipelineCapabilities {
                        factory: "vapostproc".into(),
                        dmabuf_output: true,
                        dmabuf_formats: Vec::new(),
                        system_bgra_output: true,
                    }),
                },
            }],
        }
    }

    fn caps_pad(requested: CaptureConfig, shared: Arc<Shared>) -> (gst::Pad, gst::Pad) {
        let source = gst::Pad::builder(gst::PadDirection::Src).build();
        let sink = gst::Pad::builder(gst::PadDirection::Sink)
            .event_function(|_, _, _| true)
            .chain_function(|_, _, _| Ok(gst::FlowSuccess::Ok))
            .chain_list_function(|_, _, _| Ok(gst::FlowSuccess::Ok))
            .build();
        source.link(&sink).unwrap();
        source.set_active(true).unwrap();
        sink.set_active(true).unwrap();
        watch_caps(&source, requested, shared).unwrap();
        assert!(source.push_event(gst::event::StreamStart::new("caps-test")));
        (source, sink)
    }

    fn begin_buffers(source: &gst::Pad, caps: &gst::Caps) {
        assert!(source.push_event(gst::event::Caps::new(caps)));
        assert!(
            source.push_event(gst::event::Segment::new(&gst::FormattedSegment::<
                gst::ClockTime,
            >::new(),))
        );
    }

    fn corrupted_buffer(corrupted: bool) -> gst::Buffer {
        let mut buffer = gst::Buffer::new();
        if corrupted {
            buffer
                .get_mut()
                .unwrap()
                .set_flags(gst::BufferFlags::CORRUPTED);
        }
        buffer
    }

    #[test]
    fn identity_drops_corrupted_buffers_but_the_source_counter_includes_them_in_order() {
        let requested = capture_config();
        let caps = requested.caps.clone();
        let (shared, wake) = Shared::new(rectangle(320));
        let (source, sink) = caps_pad(requested, Arc::clone(&shared));
        source.unlink(&sink).unwrap();
        let gpu = HardwarePlaybackConfig::default();
        let section = gst::parse::bin_from_description(
            recipes(CaptureFormat::Nv12, &[PlaybackPath::Direct], &gpu)[0]
                .snippet
                .as_ref(),
            false,
        )
        .unwrap();
        let integrity = section.by_name("capture-integrity").unwrap();
        section.remove(&integrity).unwrap();
        source.link(&integrity.static_pad("sink").unwrap()).unwrap();
        integrity.static_pad("src").unwrap().link(&sink).unwrap();
        watch_corruption(&source, Arc::clone(&shared), false).unwrap();
        watch_frames(&sink, Arc::clone(&shared)).unwrap();
        integrity.set_state(gst::State::Playing).unwrap();
        assert!(source.push_event(gst::event::StreamStart::new("corruption-test")));
        begin_buffers(&source, &caps);

        source.push(corrupted_buffer(true)).unwrap();
        assert_eq!(wake.try_recv(), Ok(()));
        source.push(corrupted_buffer(true)).unwrap();
        assert!(wake.is_empty());
        {
            let arrivals = shared.arrivals.lock().unwrap();
            assert_eq!(arrivals.consecutive_corrupted, 2);
            assert_eq!(arrivals.count, 0);
            assert_eq!(arrivals.last, None);
        }
        source.push(corrupted_buffer(false)).unwrap();
        assert_eq!(wake.try_recv(), Ok(()));
        let last_good = shared.arrivals.lock().unwrap().last.unwrap();
        assert_eq!(shared.arrivals.lock().unwrap().consecutive_corrupted, 0);
        source.push(corrupted_buffer(true)).unwrap();
        assert_eq!(shared.arrivals.lock().unwrap().last, Some(last_good));

        let mut list = gst::BufferList::new();
        for corrupted in [true, true, false, true, true, true] {
            list.get_mut().unwrap().add(corrupted_buffer(corrupted));
        }
        source.push_list(list).unwrap();
        {
            let arrivals = shared.arrivals.lock().unwrap();
            assert_eq!(arrivals.count, 2);
            assert_eq!(arrivals.consecutive_corrupted, 3);
        }
        source.push(corrupted_buffer(false)).unwrap();
        assert_eq!(shared.arrivals.lock().unwrap().count, 3);
        assert_eq!(shared.arrivals.lock().unwrap().consecutive_corrupted, 0);
        integrity.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn shared_invalid_jpeg_buffers_and_lists_are_validated_and_dropped() {
        let requested = capture_config();
        let caps = requested.caps.clone();
        let (shared, _wake) = Shared::new(rectangle(320));
        let (source, sink) = caps_pad(requested, Arc::clone(&shared));
        source.unlink(&sink).unwrap();
        let gpu = HardwarePlaybackConfig::default();
        let section = gst::parse::bin_from_description(
            recipes(CaptureFormat::Nv12, &[PlaybackPath::Direct], &gpu)[0]
                .snippet
                .as_ref(),
            false,
        )
        .unwrap();
        let integrity = section.by_name("capture-integrity").unwrap();
        section.remove(&integrity).unwrap();
        source.link(&integrity.static_pad("sink").unwrap()).unwrap();
        integrity.static_pad("src").unwrap().link(&sink).unwrap();
        watch_corruption(&source, Arc::clone(&shared), true).unwrap();
        watch_frames(&sink, Arc::clone(&shared)).unwrap();
        integrity.set_state(gst::State::Playing).unwrap();
        assert!(source.push_event(gst::event::StreamStart::new("shared-jpeg-test")));
        begin_buffers(&source, &caps);

        let invalid = || gst::Buffer::from_slice(vec![0xFF, 0xD8, 0xFF, 0xD9]);
        let shared_buffer = invalid();
        let _keep_buffer = shared_buffer.clone();
        source.push(shared_buffer).unwrap();
        assert_eq!(shared.arrivals.lock().unwrap().count, 0);

        let mut list = gst::BufferList::new();
        list.get_mut().unwrap().add(invalid());
        list.get_mut()
            .unwrap()
            .add(gst::Buffer::from_slice(crate::jpeg::valid_test_jpeg()));
        let _keep_list = list.clone();
        source.push_list(list).unwrap();
        assert_eq!(shared.arrivals.lock().unwrap().count, 1);

        let valid = gst::Buffer::from_slice(crate::jpeg::valid_test_jpeg());
        let _keep_valid = valid.clone();
        source.push(valid).unwrap();
        assert_eq!(shared.arrivals.lock().unwrap().count, 2);
        integrity.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn excessive_corruption_is_nonfatal_and_only_explicit_stop_starts_cleanup() {
        let (mut fake, calls) = Fake::new();
        let (release_prepare, prepare_gate) = bounded(1);
        let (release_close, close_gate) = bounded(1);
        fake.configure_gate = Some(prepare_gate);
        fake.close_gate = Some(close_gate);
        let (shared, notifications, worker) = spawn(|| Ok(fake));
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(320))
        );
        let requested = capture_config();
        let caps = requested.caps.clone();
        let (source, _sink) = caps_pad(requested, Arc::clone(&shared));
        watch_corruption(&source, Arc::clone(&shared), false).unwrap();
        begin_buffers(&source, &caps);
        for _ in 0..181 {
            source.push(corrupted_buffer(true)).unwrap();
        }
        assert_eq!(shared.arrivals.lock().unwrap().consecutive_corrupted, 181);
        assert!(shared.lock().status.failure.is_none());
        release_prepare.send(()).unwrap();
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Play);
        shared.change(Control::playing);
        wait_for_frame_state(&shared, &notifications, FrameState::Corrupted);
        {
            let control = shared.lock();
            assert_eq!(control.status.state, PlaybackState::Playing);
            assert!(control.status.failure.is_none());
        }
        assert!(calls.is_empty());
        shared.change(Control::stop);
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Close);
        {
            let control = shared.lock();
            assert_eq!(control.status.state, PlaybackState::Stopping);
            assert!(control.status.failure.is_none());
        }
        release_close.send(()).unwrap();
        finish(&shared, notifications, worker);
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Dropped);
        let (replacement, _) = Shared::new(rectangle(320));
        assert_eq!(
            replacement.arrivals.lock().unwrap().consecutive_corrupted,
            0
        );
    }

    #[test]
    fn frame_probe_counts_buffers_and_lists_without_waking_for_each_frame() {
        let requested = capture_config();
        let caps = requested.caps.clone();
        let (shared, wake) = Shared::new(rectangle(320));
        let (source, sink) = caps_pad(requested, Arc::clone(&shared));
        watch_frames(&sink, Arc::clone(&shared)).unwrap();
        assert!(shared.arrivals.lock().unwrap().last.is_none());
        begin_buffers(&source, &caps);
        let started = Instant::now();
        source.push(gst::Buffer::new()).unwrap();
        let first = shared.arrivals.lock().unwrap().last.unwrap();
        assert!(first >= started && first <= Instant::now());
        assert_eq!(wake.try_recv(), Ok(()));
        source.push(gst::Buffer::new()).unwrap();
        let mut list = gst::BufferList::new();
        for _ in 0..3 {
            list.get_mut().unwrap().add(gst::Buffer::new());
        }
        source.push_list(list).unwrap();
        let arrivals = shared.arrivals.lock().unwrap();
        assert_eq!(arrivals.count, 5);
        assert!(arrivals.last.unwrap() >= first);
        assert!(wake.is_empty());
        assert!(!shared.lock().frame_hint);
        assert_eq!(shared.lock().status.frames, FrameState::Awaiting);
        let (replacement, _) = Shared::new(rectangle(320));
        assert!(replacement.arrivals.lock().unwrap().last.is_none());
        assert_eq!(replacement.arrivals.lock().unwrap().count, 0);
        assert!(!replacement.lock().frame_hint);
    }

    #[test]
    fn gap_hints_survive_resume_and_clear_on_stop() {
        let (shared, _) = Shared::new(rectangle(320));
        let start = Instant::now();
        let interval = Duration::from_millis(10);
        let mut monitor = FrameMonitor::new(start, interval);
        shared.record_frames(0, start, 1);
        shared.check_frames(&mut monitor, start);
        shared.lock().frame_hint = false;
        shared.lock().dirty = false;
        let gap_at = start + interval * crate::frames::FRAME_GAP_INTERVALS;
        shared.check_frames(&mut monitor, gap_at);
        assert!(shared.lock().frame_hint);
        assert_eq!(shared.lock().status.frames, FrameState::Stalled);
        shared.lock().dirty = false;
        shared.check_frames(&mut monitor, gap_at);
        assert!(!shared.lock().dirty);
        let resumed = gap_at + interval;
        shared.record_frames(0, resumed, 1);
        shared.check_frames(&mut monitor, resumed);
        assert_eq!(shared.lock().status.frames, FrameState::Recent);
        assert!(std::mem::take(&mut shared.lock().frame_hint));
        assert!(!std::mem::take(&mut shared.lock().frame_hint));
        shared.check_frames(
            &mut monitor,
            resumed + interval * crate::frames::FRAME_GAP_INTERVALS,
        );
        assert!(shared.lock().frame_hint);
        shared.change(Control::stop);
        assert!(!shared.lock().frame_hint);
        shared.lock().dirty = false;
        shared.check_frames(&mut monitor, resumed + Duration::from_secs(2));
        assert!(!shared.lock().dirty);
        assert_eq!(shared.lock().status.frames, FrameState::Stalled);
    }

    #[test]
    fn fps_changes_publish_status_without_metadata_hints_or_per_frame_updates() {
        let (shared, _) = Shared::new(rectangle(320));
        let start = Instant::now();
        let mut monitor = FrameMonitor::new(start, Duration::from_millis(16));
        shared.record_frames(0, start, 1);
        shared.check_frames(&mut monitor, start);
        shared.lock().frame_hint = false;
        shared.lock().dirty = false;
        shared.record_frames(0, start + Duration::from_secs(1), 59);
        shared.check_frames(&mut monitor, start + Duration::from_secs(1));
        assert_eq!(shared.lock().status.fps_hundredths, Some(6000));
        assert!(shared.lock().dirty);
        assert!(!shared.lock().frame_hint);
        shared.lock().dirty = false;
        shared.record_frames(0, start + Duration::from_millis(1001), 1);
        shared.check_frames(&mut monitor, start + Duration::from_millis(1001));
        assert!(!shared.lock().dirty);
        shared.change(Control::stop);
        assert_eq!(shared.lock().status.fps_hundredths, None);
    }

    fn wait_for_frame_state(shared: &Shared, notifications: &Receiver<()>, expected: FrameState) {
        let deadline = Instant::now() + WAIT;
        while shared.lock().status.frames != expected {
            notifications
                .recv_deadline(deadline)
                .expect("Frame state did not reach UI");
        }
    }

    #[test]
    fn corrupted_arrivals_wake_a_stalled_worker_and_good_frames_recover_without_restart() {
        let (fake, calls) = Fake::new();
        let (shared, notifications, worker) = spawn(|| Ok(fake));
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(320))
        );
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Play);
        shared.change(Control::playing);
        shared.record_frames(1, Instant::now(), 1);
        wait_for_frame_state(&shared, &notifications, FrameState::Recent);
        wait_for_frame_state(&shared, &notifications, FrameState::Stalled);

        let requested = capture_config();
        let caps = requested.caps.clone();
        let (source, sink) = caps_pad(requested, Arc::clone(&shared));
        watch_corruption(&source, Arc::clone(&shared), false).unwrap();
        watch_frames(&sink, Arc::clone(&shared)).unwrap();
        begin_buffers(&source, &caps);
        for _ in 0..181 {
            source.push(corrupted_buffer(true)).unwrap();
        }
        wait_for_frame_state(&shared, &notifications, FrameState::Corrupted);
        assert_eq!(shared.lock().status.state, PlaybackState::Playing);
        assert!(shared.lock().status.failure.is_none());
        assert!(calls.is_empty());
        source.push(corrupted_buffer(false)).unwrap();
        wait_for_frame_state(&shared, &notifications, FrameState::Recent);
        assert_eq!(shared.arrivals.lock().unwrap().consecutive_corrupted, 0);
        assert!(calls.is_empty());
        shared.change(Control::stop);
        finish(&shared, notifications, worker);
        assert_eq!(
            calls.try_iter().collect::<Vec<_>>(),
            [Call::Close, Call::Dropped]
        );
    }

    #[test]
    fn worker_checks_the_gap_deadline_and_wakes_on_resumed_frame() {
        let (fake, calls) = Fake::new();
        let (shared, notifications, worker) = spawn(|| Ok(fake));
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(320))
        );
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Play);
        let requested = capture_config();
        let caps = requested.caps.clone();
        let (source, sink) = caps_pad(requested, Arc::clone(&shared));
        watch_frames(&sink, Arc::clone(&shared)).unwrap();
        begin_buffers(&source, &caps);
        // No GStreamer Playing event yet: startup still produces a fast hint.
        let deadline = Instant::now() + WAIT;
        while !shared.lock().frame_hint {
            notifications
                .recv_deadline(deadline)
                .expect("No startup frame-gap hint");
        }
        assert_eq!(
            shared.lock().status.state,
            PlaybackState::WaitingForFirstFrame
        );
        assert_eq!(shared.lock().status.frames, FrameState::Awaiting);
        shared.lock().frame_hint = false;
        source.push(gst::Buffer::new()).unwrap();
        wait_for_frame_state(&shared, &notifications, FrameState::Recent);
        shared.change(Control::playing);
        wait_for_frame_state(&shared, &notifications, FrameState::Stalled);
        shared.lock().frame_hint = false;
        source.push(gst::Buffer::new()).unwrap();
        wait_for_frame_state(&shared, &notifications, FrameState::Recent);
        assert!(shared.lock().frame_hint);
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
        assert_eq!(wake.len(), 1);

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
            shared.change(Control::play_requested);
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
    fn first_frame_wait_requires_negotiation_and_play_request_in_either_order() {
        for negotiated_first in [false, true] {
            let requested = capture_config();
            let caps = requested.caps.clone();
            let (shared, _) = Shared::new(rectangle(320));
            let (source, _sink) = caps_pad(requested, Arc::clone(&shared));
            if !negotiated_first {
                shared.change(Control::play_requested);
            }
            assert_eq!(shared.lock().status.state, PlaybackState::Starting);
            assert!(source.push_event(gst::event::Caps::new(&caps)));
            if negotiated_first {
                assert_eq!(shared.lock().status.state, PlaybackState::Starting);
                shared.change(Control::play_requested);
            }
            assert_eq!(
                shared.lock().status.state,
                PlaybackState::WaitingForFirstFrame
            );
            assert_eq!(shared.lock().status.frames, FrameState::Awaiting);
            shared.change(Control::playing);
            assert_eq!(shared.lock().status.state, PlaybackState::Playing);
            // Late startup callbacks must not downgrade a playing pipeline.
            shared.change(Control::capture_verified);
            shared.change(Control::play_requested);
            assert_eq!(shared.lock().status.state, PlaybackState::Playing);
        }
    }

    #[test]
    fn startup_callbacks_cannot_revive_a_stopping_failed_or_stopped_stream() {
        for failed in [false, true] {
            let (shared, _) = Shared::new(rectangle(320));
            if failed {
                shared.change(|control| control.fail("startup failed"));
            } else {
                shared.change(Control::stop);
            }
            for state in [PlaybackState::Stopping, PlaybackState::Stopped] {
                shared.lock().status.state = state;
                shared.change(Control::capture_verified);
                shared.change(Control::play_requested);
                shared.change(Control::playing);
                assert_eq!(shared.lock().status.state, state);
                assert_eq!(shared.lock().status.failure.is_some(), failed);
            }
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
        let mut create = Some(create);
        spawn_ordered(
            prepare,
            vec![PlaybackPath::Direct],
            move |capture, _recipe| {
                create.take().expect("Single-recipe fixture creates once")(CaptureConfig {
                    device: capture.device.clone(),
                    caps: capture.caps.clone(),
                })
                .map_err(PlaybackFailure::from)
            },
        )
    }

    fn spawn_ordered(
        prepare: impl FnOnce() -> io::Result<CaptureConfig> + Send + 'static,
        order: Vec<PlaybackPath>,
        create: impl FnMut(&CaptureConfig, &PipelineRecipe) -> Result<Fake, PlaybackFailure>
        + Send
        + 'static,
    ) -> (Arc<Shared>, Receiver<()>, JoinHandle<()>) {
        let (shared, wake) = Shared::new(rectangle(320));
        let worker_shared = Arc::clone(&shared);
        let (notify, notifications) = bounded(1);
        let gpu = test_gpu_config();
        let worker = thread::spawn(move || {
            run(
                &worker_shared,
                wake,
                || {
                    let _ = notify.try_send(());
                },
                prepare,
                order,
                gpu,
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
        start_worker(&mut worker, vec![PlaybackPath::Direct], move |_| {
            gate.recv_timeout(WAIT).unwrap();
        })
        .unwrap();
        let first_id = worker.as_ref().unwrap().thread().id();

        let duplicate = catch_unwind(AssertUnwindSafe(|| {
            start_worker(&mut worker, vec![PlaybackPath::Direct], |_| {}).unwrap();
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
            shared.lock().status.capture_format,
            Some(CaptureFormat::Nv12)
        );
        assert_eq!(shared.lock().status.capture_frame_rate, Some((60000, 1001)));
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
        let mut missing_rate = capture_config();
        missing_rate
            .caps
            .make_mut()
            .structure_mut(0)
            .unwrap()
            .remove_field("framerate");
        let mut zero_rate = capture_config();
        zero_rate
            .caps
            .make_mut()
            .structure_mut(0)
            .unwrap()
            .set("framerate", gst::Fraction::new(0, 1));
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
            (
                Ok(missing_rate),
                "Capture configuration requires a positive frame rate",
            ),
            (
                Ok(zero_rate),
                "Capture configuration requires a positive frame rate",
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
    fn startup_failure_preserves_error_kind_for_application_recovery() {
        for kind in [io::ErrorKind::NotFound, io::ErrorKind::Unsupported] {
            let (shared, notifications, worker) = spawn_with_capture(
                move || Err(io::Error::new(kind, "capture preparation failed")),
                |_| panic!("Failed preparation must not create output"),
            );
            finish(&shared, notifications, worker);
            assert_eq!(
                shared.lock().status.failure,
                Some(PlaybackFailure::Startup {
                    kind,
                    message: "capture preparation failed".into(),
                })
            );
        }
    }

    #[test]
    fn selected_path_survives_a_failed_single_attempt() {
        let (shared, wake) = Shared::new(rectangle(320));
        let expected = PlaybackPath::Direct;
        run::<Fake>(
            &shared,
            wake,
            || {},
            || Ok(capture_config()),
            vec![expected],
            test_gpu_config(),
            |_, recipe| {
                assert_eq!(recipe.kind, expected);
                Err(PlaybackFailure::from(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "test recipe is unavailable",
                )))
            },
        );
        let status = &shared.lock().status;
        assert_eq!(status.state, PlaybackState::Stopped);
        assert_eq!(status.path, Some(expected));
        assert!(matches!(
            status.failure,
            Some(PlaybackFailure::Startup {
                kind: io::ErrorKind::Unsupported,
                ..
            })
        ));
    }

    #[test]
    fn fallback_waits_for_cleanup_preserves_mode_and_layout_and_honors_cancellation() {
        for cancel in [false, true] {
            let (mut first, first_calls) = Fake::new();
            first.play = PlayResult::Unavailable;
            let (release, gate) = bounded(1);
            first.close_gate = Some(gate);
            let (second, second_calls) = Fake::new();
            let mut outputs = std::collections::VecDeque::from([first, second]);
            let (attempted, attempts) = bounded(3);
            let mode = capture_config();
            let expected_caps = mode.caps.clone();
            let expected_device = mode.device.clone();
            let (shared, notifications, worker) = spawn_ordered(
                || Ok(capture_config()),
                vec![PlaybackPath::Direct, PlaybackPath::Hardware],
                move |capture, recipe| {
                    assert_eq!(capture.caps, expected_caps);
                    assert_eq!(capture.device, expected_device);
                    attempted.send(recipe.kind).unwrap();
                    Ok(outputs.pop_front().expect("No recipe is attempted twice"))
                },
            );
            assert_eq!(attempts.recv_timeout(WAIT).unwrap(), PlaybackPath::Direct);
            assert_eq!(
                first_calls.recv_timeout(WAIT).unwrap(),
                Call::Configure(rectangle(320))
            );
            assert_eq!(first_calls.recv_timeout(WAIT).unwrap(), Call::Play);
            assert_eq!(first_calls.recv_timeout(WAIT).unwrap(), Call::Close);
            assert!(
                attempts.is_empty(),
                "A replacement started before teardown finished"
            );
            let resized = rectangle(720);
            shared.change(|control| {
                control.requested_rectangle = resized;
                control.rectangle = Some(resized);
                if cancel {
                    control.stop();
                }
            });
            release.send(()).unwrap();
            assert_eq!(first_calls.recv_timeout(WAIT).unwrap(), Call::Dropped);
            if !cancel {
                assert_eq!(attempts.recv_timeout(WAIT).unwrap(), PlaybackPath::Hardware);
                assert_eq!(
                    second_calls.recv_timeout(WAIT).unwrap(),
                    Call::Configure(resized)
                );
                assert_eq!(second_calls.recv_timeout(WAIT).unwrap(), Call::Play);
                assert_eq!(shared.lock().status.path, Some(PlaybackPath::Hardware));
                assert!(shared.lock().status.failure.is_none());
                shared.change(Control::stop);
            }
            finish(&shared, notifications, worker);
            assert!(attempts.is_empty());
            assert_eq!(shared.lock().status.attempt_failures.len(), 1);
            if !cancel {
                assert_eq!(
                    second_calls.try_iter().collect::<Vec<_>>(),
                    [Call::Close, Call::Dropped]
                );
            }
        }
    }

    #[test]
    fn unavailable_recipes_are_exhausted_once_and_retried_on_a_fresh_start() {
        let order = vec![
            PlaybackPath::Software,
            PlaybackPath::Direct,
            PlaybackPath::Hardware,
        ];
        let expected_attempts = vec![
            PlaybackPath::Software,
            PlaybackPath::Direct,
            PlaybackPath::Hardware,
            PlaybackPath::Hardware,
        ];
        for _ in 0..2 {
            let (attempted, attempts) = bounded(4);
            let (shared, notifications, worker) = spawn_ordered(
                || Ok(capture_config()),
                order.clone(),
                move |_, recipe| {
                    attempted.send(recipe.kind).unwrap();
                    Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!("{:?} unavailable", recipe.kind),
                    )
                    .into())
                },
            );
            finish(&shared, notifications, worker);
            assert_eq!(attempts.try_iter().collect::<Vec<_>>(), expected_attempts);
            let status = &shared.lock().status;
            assert_eq!(status.attempt_failures.len(), 4);
            assert!(matches!(
                status.failure,
                Some(PlaybackFailure::Startup {
                    kind: io::ErrorKind::Unsupported,
                    ..
                })
            ));
            for path in &order {
                assert!(
                    status
                        .failure
                        .as_ref()
                        .unwrap()
                        .message()
                        .contains(&format!("{path:?} unavailable"))
                );
            }
        }
    }

    #[test]
    fn exhausted_recipes_preserve_access_failure_kind() {
        let order = vec![
            PlaybackPath::Software,
            PlaybackPath::Direct,
            PlaybackPath::Hardware,
        ];
        for (failure_kind, expected) in [
            (
                io::ErrorKind::PermissionDenied,
                io::ErrorKind::PermissionDenied,
            ),
            (io::ErrorKind::WouldBlock, io::ErrorKind::WouldBlock),
        ] {
            let (shared, notifications, worker) = spawn_ordered(
                || Ok(capture_config()),
                order.clone(),
                move |_, recipe| {
                    Err(PlaybackFailure::PathUnavailable {
                        kind: failure_kind,
                        message: format!("{:?} unavailable", recipe.kind),
                    })
                },
            );
            finish(&shared, notifications, worker);
            assert!(matches!(
                shared.lock().status.failure,
                Some(PlaybackFailure::Startup { kind, .. }) if kind == expected
            ));
        }
    }

    #[test]
    fn terminal_creation_and_cleanup_failures_do_not_try_another_recipe() {
        let (control, _) = Shared::new(rectangle(320));
        control.change(|control| {
            control.fail(PlaybackFailure::PathUnavailable {
                kind: io::ErrorKind::Unsupported,
                message: "early bus error".into(),
            });
            control.fail(PlaybackFailure::CleanupFailed(
                "later teardown failure".into(),
            ));
        });
        assert!(matches!(
            control.lock().status.failure,
            Some(PlaybackFailure::CleanupFailed(_))
        ));
        for failure in [
            PlaybackFailure::Disconnected("capture permission/busy/disconnect".into()),
            PlaybackFailure::CleanupFailed("uncertain native teardown".into()),
            PlaybackFailure::Other("unclassified startup failure".into()),
        ] {
            let expected = failure.clone();
            let (attempted, attempts) = bounded(3);
            let (shared, notifications, worker) = spawn_ordered(
                || Ok(capture_config()),
                vec![PlaybackPath::Direct, PlaybackPath::Software],
                move |_, recipe| {
                    attempted.send(recipe.kind).unwrap();
                    Err(failure.clone())
                },
            );
            finish(&shared, notifications, worker);
            assert_eq!(
                attempts.try_iter().collect::<Vec<_>>(),
                [PlaybackPath::Direct]
            );
            assert_eq!(shared.lock().status.failure, Some(expected));
        }
        let (mut fake, calls) = Fake::new();
        fake.play = PlayResult::Unavailable;
        fake.fail_close = true;
        let mut fake = Some(fake);
        let (shared, notifications, worker) = spawn_ordered(
            || Ok(capture_config()),
            vec![PlaybackPath::Direct, PlaybackPath::Software],
            move |_, _| Ok(fake.take().expect("Failed cleanup must stop replacement")),
        );
        finish(&shared, notifications, worker);
        assert_eq!(calls.try_iter().last(), Some(Call::Dropped));
        assert!(matches!(
            shared.lock().status.failure,
            Some(PlaybackFailure::CleanupFailed(_))
        ));
        assert_eq!(shared.lock().status.attempt_failures.len(), 1);
    }

    #[test]
    fn playing_without_frames_is_valid_and_standby_does_not_fall_back() {
        let (fake, calls) = Fake::new();
        let mut fake = Some(fake);
        let (shared, notifications, worker) = spawn_ordered(
            || Ok(capture_config()),
            vec![PlaybackPath::Direct, PlaybackPath::Software],
            move |_, _| Ok(fake.take().expect("Standby must not advance recipes")),
        );
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(320))
        );
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Play);
        shared.change(Control::playing);
        assert_eq!(shared.lock().status.state, PlaybackState::Playing);
        assert_eq!(shared.arrivals.lock().unwrap().count, 0);
        let start = Instant::now();
        shared.check_frames(
            &mut FrameMonitor::new(start, Duration::from_millis(16)),
            start + Duration::from_secs(4),
        );
        assert!(shared.lock().status.failure.is_none());
        assert!(shared.lock().status.attempt_failures.is_empty());
        assert_eq!(shared.lock().status.path, Some(PlaybackPath::Direct));
        shared.change(Control::stop);
        finish(&shared, notifications, worker);
        assert!(shared.lock().status.failure.is_none());
    }

    #[test]
    fn begin_attempt_records_and_clears_hardware_metadata() {
        let (shared, _wake) = Shared::new(rectangle(320));
        let hardware = HardwarePlayback {
            device: "/dev/dri/renderD128".into(),
            label: Some("Intel Graphics".into()),
            backend: crate::HardwareBackend::VaApi,
            output: crate::HardwareOutput::SystemBgra,
        };
        assert!(shared.begin_attempt(PlaybackPath::Hardware, Some(hardware.clone())));
        assert_eq!(shared.lock().status.hardware, Some(hardware));
        assert!(shared.begin_attempt(PlaybackPath::Software, None));
        assert_eq!(shared.lock().status.hardware, None);
    }

    #[test]
    fn retired_callbacks_cannot_change_the_next_attempt() {
        gst::init().unwrap();
        let (shared, _) = Shared::new(rectangle(320));
        assert!(shared.begin_attempt(PlaybackPath::Direct, None));
        let pipeline = gst::Pipeline::new();
        watch_bus(&pipeline, Arc::clone(&shared)).unwrap();
        let requested = capture_config();
        let caps = requested.caps.clone();
        let (source, _sink) = caps_pad(requested, Arc::clone(&shared));
        watch_frames(&source, Arc::clone(&shared)).unwrap();
        watch_corruption(&source, Arc::clone(&shared), false).unwrap();
        assert!(shared.begin_attempt(PlaybackPath::Software, None));
        pipeline
            .post_message(
                gst::message::Error::builder(gst::CoreError::Negotiation, "retired error").build(),
            )
            .unwrap();
        begin_buffers(&source, &caps);
        source.push(corrupted_buffer(true)).unwrap();
        assert!(shared.lock().status.failure.is_none());
        assert_eq!(shared.lock().status.path, Some(PlaybackPath::Software));
        assert!(!shared.lock().capture_verified);
        let arrivals = shared.arrivals.lock().unwrap();
        assert_eq!(arrivals.count, 0);
        assert_eq!(arrivals.consecutive_corrupted, 0);
        assert!(arrivals.last.is_none());
    }

    #[test]
    fn explicit_path_errors_fall_back_independently_of_frame_counts() {
        for count in [0, 1, 60] {
            let (first, first_calls) = Fake::new();
            let (second, second_calls) = Fake::new();
            let mut outputs = std::collections::VecDeque::from([first, second]);
            let (shared, notifications, worker) = spawn_ordered(
                || Ok(capture_config()),
                vec![PlaybackPath::Direct, PlaybackPath::Software],
                move |_, _| Ok(outputs.pop_front().unwrap()),
            );
            assert_eq!(
                first_calls.recv_timeout(WAIT).unwrap(),
                Call::Configure(rectangle(320))
            );
            assert_eq!(first_calls.recv_timeout(WAIT).unwrap(), Call::Play);
            shared.change(Control::playing);
            shared.record_frames(1, Instant::now(), count);
            let sink = gst::Bin::builder().name("video-sink").build();
            let message = gst::message::Error::builder(
                gst::ResourceError::Write,
                "Path import failed when video arrived",
            )
            .src(&sink)
            .build();
            let gst::MessageView::Error(error) = message.view() else {
                unreachable!()
            };
            shared.change(|control| control.fail(classify_error(error)));
            assert_eq!(first_calls.recv_timeout(WAIT).unwrap(), Call::Close);
            assert_eq!(first_calls.recv_timeout(WAIT).unwrap(), Call::Dropped);
            assert_eq!(
                second_calls.recv_timeout(WAIT).unwrap(),
                Call::Configure(rectangle(320))
            );
            assert_eq!(second_calls.recv_timeout(WAIT).unwrap(), Call::Play);
            assert_eq!(shared.lock().status.path, Some(PlaybackPath::Software));
            assert_eq!(shared.arrivals.lock().unwrap().count, 0);
            shared.change(Control::stop);
            finish(&shared, notifications, worker);
            assert!(shared.lock().status.failure.is_none());
            assert_eq!(shared.lock().status.attempt_failures.len(), 1);
        }
    }

    #[test]
    fn structured_errors_distinguish_negotiation_capture_access_and_accelerator_access() {
        gst::init().unwrap();
        let source = gst::Bin::builder().name("capture-source").build();
        let converter = gst::Bin::builder().name("capture-converter").build();
        let sink = gst::Bin::builder().name("video-sink").build();
        let cases = [
            (
                gst::message::Error::builder(gst::StreamError::Failed, "opaque translated text")
                    .src(&source)
                    .details(
                        gst::Structure::builder("details")
                            .field("flow-return", gst::FlowError::NotNegotiated as i32)
                            .build(),
                    )
                    .build(),
                Some(io::ErrorKind::Unsupported),
            ),
            (
                gst::message::Error::builder(gst::ResourceError::NotAuthorized, "opaque text")
                    .src(&converter)
                    .build(),
                Some(io::ErrorKind::PermissionDenied),
            ),
            (
                gst::message::Error::builder(
                    gst::ResourceError::Settings,
                    "unsupported allocation",
                )
                .src(&source)
                .build(),
                Some(io::ErrorKind::Unsupported),
            ),
            (
                gst::message::Error::builder(gst::ResourceError::Busy, "opaque text")
                    .src(&source)
                    .build(),
                Some(io::ErrorKind::WouldBlock),
            ),
            (
                gst::message::Error::builder(gst::ResourceError::NotAuthorized, "opaque text")
                    .src(&source)
                    .build(),
                Some(io::ErrorKind::PermissionDenied),
            ),
            (
                gst::message::Error::builder(gst::ResourceError::NotFound, "opaque text")
                    .src(&source)
                    .build(),
                Some(io::ErrorKind::NotFound),
            ),
            (
                gst::message::Error::builder(
                    gst::ResourceError::Failed,
                    "buffer cannot have a wl_buffer",
                )
                .src(&sink)
                .build(),
                Some(io::ErrorKind::Other),
            ),
        ];
        for (message, expected) in cases {
            let gst::MessageView::Error(error) = message.view() else {
                unreachable!()
            };
            match (classify_error(error), expected) {
                (PlaybackFailure::PathUnavailable { kind, .. }, Some(expected)) => {
                    assert_eq!(kind, expected)
                }
                (PlaybackFailure::Disconnected(_), None) => {}
                (actual, expected) => panic!("{actual:?}, expected {expected:?}"),
            }
        }
    }

    #[test]
    fn gstreamer_resource_errors_map_to_device_access_kinds() {
        for (resource, expected) in [
            (
                gst::ResourceError::NotAuthorized,
                io::ErrorKind::PermissionDenied,
            ),
            (gst::ResourceError::NotFound, io::ErrorKind::NotFound),
            (gst::ResourceError::Busy, io::ErrorKind::WouldBlock),
            (gst::ResourceError::Read, io::ErrorKind::Other),
        ] {
            assert_eq!(gst_resource_error_kind(resource), expected);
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
    fn view_crop_updates_configure_without_restarting_playback() {
        let (fake, calls) = Fake::new();
        let (shared, notifications, worker) = spawn(|| Ok(fake));
        assert_eq!(
            calls.recv_timeout(WAIT).unwrap(),
            Call::Configure(rectangle(320))
        );
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Play);
        for crop in [
            ViewCrop::new(0.25, 0.25, 0.5, 0.5).unwrap(),
            ViewCrop::new(0.5, 0.5, 0.25, 0.25).unwrap(),
        ] {
            shared.change(|control| {
                control.crop = Some(Some(crop));
                control.requested_crop = Some(crop);
            });
            assert_eq!(calls.recv_timeout(WAIT).unwrap(), Call::Crop(crop));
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
                .contains("first error")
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
    fn invalid_view_crops_are_rejected() {
        for (x, y, width, height) in [
            (-0.1, 0.0, 0.5, 0.5),
            (0.0, -0.1, 0.5, 0.5),
            (0.0, 0.0, 0.0, 0.5),
            (0.0, 0.0, 0.5, 0.0),
            (0.75, 0.0, 0.5, 0.5),
            (0.0, 0.75, 0.5, 0.5),
            (f64::NAN, 0.0, 0.5, 0.5),
            (0.0, 0.0, f64::INFINITY, 0.5),
        ] {
            assert_eq!(
                ViewCrop::new(x, y, width, height).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        assert!(ViewCrop::new(0.0, 0.0, 1.0, 1.0).is_ok());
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
