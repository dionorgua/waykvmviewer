//! Portal session and GStreamer capture, isolated from the Wayland event thread.

use crate::{
    capture_timing::{CaptureMetrics, FPS_LOG_INTERVAL, TimingStats},
    color_window::Color,
    detection::{PixelFormat, classify_rgb32, validate_rgb32_layout},
    visual::{VisualDecoder, VisualPacket},
};
use ashpd::desktop::{
    Session,
    screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType},
};
use gstreamer::{self as gst, glib, prelude::*};
use gstreamer_app as gst_app;
use gstreamer_video::{self as gst_video, prelude::*};
use smithay_client_toolkit::reexports::calloop::ping::Ping;
use std::{
    future::{Future, poll_fn},
    io,
    os::fd::{AsRawFd, OwnedFd},
    pin::pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    task::Poll,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const CONTROL_INTERVAL: Duration = Duration::from_millis(50);
const PORTAL_TIMEOUT: Duration = Duration::from_secs(120);
const FRAME_TIMEOUT: Duration = Duration::from_secs(10);

const SUPPORTED_FORMATS: &[(gst_video::VideoFormat, PixelFormat)] = &[
    (gst_video::VideoFormat::Bgrx, PixelFormat::Bgrx),
    (gst_video::VideoFormat::Bgra, PixelFormat::Bgrx),
    (gst_video::VideoFormat::Rgbx, PixelFormat::Rgbx),
    (gst_video::VideoFormat::Rgba, PixelFormat::Rgbx),
    (gst_video::VideoFormat::Xrgb, PixelFormat::Xrgb),
    (gst_video::VideoFormat::Argb, PixelFormat::Xrgb),
    (gst_video::VideoFormat::Xbgr, PixelFormat::Xbgr),
    (gst_video::VideoFormat::Abgr, PixelFormat::Xbgr),
];

fn pixel_format(format: gst_video::VideoFormat) -> Option<PixelFormat> {
    SUPPORTED_FORMATS
        .iter()
        .find_map(|(candidate, layout)| (*candidate == format).then_some(*layout))
}

pub struct Observation {
    pub arrived_at: Instant,
    pub size: (u32, u32),
    pub color: Option<Color>,
}

pub struct Capture {
    pub observations: Receiver<Observation>,
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

struct Completion {
    finished: Arc<AtomicBool>,
    ping: Ping,
}

impl Drop for Completion {
    fn drop(&mut self) {
        // Also wake the event loop if a dependency panics on the worker.
        self.finished.store(true, Ordering::Release);
        self.ping.ping();
    }
}

pub struct FrameView<'a> {
    pub arrived_at: Instant,
    pub width: u32,
    pub height: u32,
    pub stride: usize,
    pub format: PixelFormat,
    pub data: &'a [u8],
    pub pts: Option<gst::ClockTime>,
}

pub fn init_gstreamer() -> io::Result<()> {
    gst::init().map_err(io::Error::other)?;
    for name in ["pipewiresrc", "appsink"] {
        if gst::ElementFactory::find(name).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "Missing GStreamer element {name}; PipeWire capture needs gstreamer1.0-pipewire"
                ),
            ));
        }
    }
    Ok(())
}

impl Capture {
    /// Start the permission dialog on a worker while the helper remains responsive.
    pub fn start(ping: Ping) -> io::Result<Self> {
        init_gstreamer()?;
        let (sender, observations) = mpsc::sync_channel(128);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = finished.clone();
        let worker = thread::Builder::new()
            .name("benchmark-capture".into())
            .spawn(move || {
                let _completion = Completion {
                    finished: worker_finished,
                    ping: ping.clone(),
                };
                run(&worker_stop, sender, &ping)
            })?;
        Ok(Self {
            observations,
            stop,
            finished,
            worker: Some(worker),
        })
    }

    /// Surface worker errors to the event loop instead of silently losing capture.
    pub fn check(&mut self) -> io::Result<()> {
        if self.finished.load(Ordering::Acquire) {
            self.join()?;
            return Err(io::Error::other("Capture stopped unexpectedly"));
        }
        Ok(())
    }

    fn join(&mut self) -> io::Result<()> {
        if let Some(worker) = self.worker.take() {
            worker
                .join()
                .map_err(|_| io::Error::other("Capture worker panicked"))??;
        }
        Ok(())
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Err(error) = self.join()
            && error.kind() != io::ErrorKind::Interrupted
        {
            log::error!("Capture shutdown: {error}");
        }
    }
}

pub struct WindowScreencast {
    context: glib::MainContext,
    session: Session<Screencast>,
    fd: Option<OwnedFd>,
    node: u32,
    size: Option<(i32, i32)>,
}

#[derive(Clone, Copy)]
enum SourceSelection {
    Window,
    WindowOrMonitor,
}

impl WindowScreencast {
    pub fn open(stop: &AtomicBool) -> io::Result<Self> {
        Self::open_with_sources(stop, SourceSelection::Window)
    }

    pub fn open_visual(stop: &AtomicBool) -> io::Result<Self> {
        Self::open_with_sources(stop, SourceSelection::WindowOrMonitor)
    }

    fn open_with_sources(stop: &AtomicBool, selection: SourceSelection) -> io::Result<Self> {
        let context = glib::MainContext::new();
        let proxy = context.block_on(cancellable(Screencast::new(), stop))?;
        let session =
            context.block_on(cancellable(proxy.create_session(Default::default()), stop))?;
        let setup = context.block_on(cancellable(
            async {
                let requested = match selection {
                    SourceSelection::Window => SourceType::Window.into(),
                    SourceSelection::WindowOrMonitor => SourceType::Window | SourceType::Monitor,
                };
                let sources = requested & proxy.available_source_types().await?;
                if sources.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "This desktop's ScreenCast portal does not support the requested capture sources",
                    )
                    .into());
                }
                proxy
                    .select_sources(
                        &session,
                        SelectSourcesOptions::default()
                            .set_sources(Some(sources))
                            .set_multiple(false)
                            .set_cursor_mode(CursorMode::Hidden),
                    )
                    .await?
                    .response()?;
                let response = proxy
                    .start(&session, None, Default::default())
                    .await?
                    .response()?;
                let [stream] = response.streams() else {
                    return Err(
                        io::Error::other("Portal must return exactly one capture stream").into(),
                    );
                };
                let node = stream.pipe_wire_node_id();
                let size = stream.size().filter(|(w, h)| *w > 0 && *h > 0);
                let fd = proxy
                    .open_pipe_wire_remote(&session, Default::default())
                    .await?;
                Ok((fd, node, size))
            },
            stop,
        ));
        let (fd, node, size) = match setup {
            Ok(ready) => ready,
            Err(error) => {
                close_screencast_session(&context, &session);
                return Err(error);
            }
        };
        Ok(Self {
            context,
            session,
            fd: Some(fd),
            node,
            size,
        })
    }

    pub fn size(&self) -> Option<(i32, i32)> {
        self.size
    }

    pub fn take_pipewire(&mut self) -> io::Result<(OwnedFd, u32)> {
        let fd = self
            .fd
            .take()
            .ok_or_else(|| io::Error::other("ScreenCast PipeWire fd already taken"))?;
        Ok((fd, self.node))
    }
}

impl Drop for WindowScreencast {
    fn drop(&mut self) {
        // Keep the session alive until the pipeline is stopped, and close it even
        // after setup failure, cancellation, or a pipeline error.
        close_screencast_session(&self.context, &self.session);
    }
}

fn close_screencast_session(context: &glib::MainContext, session: &Session<Screencast>) {
    let close = context.block_on(glib::future_with_timeout(
        Duration::from_secs(2),
        session.close(),
    ));
    if let Err(error) = close {
        log::warn!("Timed out closing portal session: {error}");
    } else if let Ok(Err(error)) = close {
        log::debug!("Portal session close: {error}");
    }
}

fn run(stop: &AtomicBool, sender: SyncSender<Observation>, ping: &Ping) -> io::Result<()> {
    let mut screencast = WindowScreencast::open(stop)?;
    let (fd, node) = screencast.take_pipewire()?;
    log::info!("Capturing portal PipeWire node {node}");
    run_pipeline(fd, node, stop, sender, ping)
}

/// Portal APIs are asynchronous. Drive them on this worker's GLib context,
/// checking cancellation periodically without adding an application async runtime.
async fn cancellable<T>(
    future: impl Future<Output = ashpd::Result<T>>,
    stop: &AtomicBool,
) -> io::Result<T> {
    let mut future = pin!(future);
    let deadline = Instant::now() + PORTAL_TIMEOUT;
    let mut tick = glib::timeout_future(CONTROL_INTERVAL);
    poll_fn(|cx| {
        if stop.load(Ordering::Relaxed) {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Capture cancelled",
            )));
        }
        if Instant::now() >= deadline {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ScreenCast portal did not complete within 120 seconds",
            )));
        }
        if let Poll::Ready(result) = future.as_mut().poll(cx) {
            return Poll::Ready(result.map_err(io::Error::other));
        }
        if tick.as_mut().poll(cx).is_ready() {
            tick = glib::timeout_future(CONTROL_INTERVAL);
            let _ = tick.as_mut().poll(cx);
        }
        Poll::Pending
    })
    .await
}

fn run_pipeline(
    fd: OwnedFd,
    node: u32,
    stop: &AtomicBool,
    sender: SyncSender<Observation>,
    ping: &Ping,
) -> io::Result<()> {
    let callback_ping = ping.clone();
    run_pipewire_frames(fd, node, stop, FrameMemory::Cpu, None, move |frame| {
        let color = classify_rgb32(
            frame.data,
            frame.width as usize,
            frame.height as usize,
            frame.stride,
            frame.format,
        )?;
        log::debug!(
            "Observed size={}x{} color={color:?} pts={:?}",
            frame.width,
            frame.height,
            frame.pts
        );
        let observation = Observation {
            arrived_at: frame.arrived_at,
            size: (frame.width, frame.height),
            color,
        };
        if sender.try_send(observation).is_err() {
            callback_ping.ping();
            return Err(io::Error::other(
                "Capture observation queue overflowed; results are incomplete",
            ));
        }
        callback_ping.ping();
        Ok(true)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum FrameMemory {
    Cpu,
    DmaBuf,
}

pub fn run_pipewire_frames<F>(
    fd: OwnedFd,
    node: u32,
    stop: &AtomicBool,
    memory: FrameMemory,
    metrics: Option<Arc<Mutex<CaptureMetrics>>>,
    mut on_frame: F,
) -> io::Result<()>
where
    F: FnMut(FrameView<'_>) -> io::Result<bool> + Send + 'static,
{
    let poll_metrics = metrics.clone();
    let mut next_fps_log = Instant::now() + FPS_LOG_INTERVAL;
    let caps = match memory {
        FrameMemory::Cpu => rgb_caps(),
        FrameMemory::DmaBuf => linear_dmabuf_caps(),
    };
    run_pipewire_samples(
        fd,
        node,
        stop,
        &caps,
        move |sample, arrived_at, running_time| {
            let Some(sample) = sample else {
                if let Some(metrics) = &metrics {
                    metrics
                        .lock()
                        .map_err(|_| io::Error::other("Capture metrics lock poisoned"))?
                        .skip_buffer(arrived_at)?;
                }
                return Ok(());
            };
            if memory == FrameMemory::DmaBuf {
                require_dmabuf(
                    sample
                        .buffer()
                        .ok_or_else(|| io::Error::other("Capture sample has no buffer"))?,
                )?;
            }
            let age = sample_running_time_lag(sample, running_time);
            let mut mapped_at = None;
            let mut size = None;
            let inspected = with_sample_frame(sample, arrived_at, |frame| {
                mapped_at = Some(Instant::now());
                size = Some((frame.width, frame.height));
                on_frame(frame)
            });
            let finished = Instant::now();
            if let Some(metrics) = &metrics {
                let mut metrics = metrics
                    .lock()
                    .map_err(|_| io::Error::other("Capture metrics lock poisoned"))?;
                if let Some((width, height)) = size {
                    metrics.set_size(width, height);
                }
                let mapped_at = mapped_at.unwrap_or(finished);
                metrics.observe(
                    arrived_at,
                    inspected.as_ref().copied().unwrap_or(false),
                    mapped_at.saturating_duration_since(arrived_at),
                    finished.saturating_duration_since(mapped_at),
                    age,
                )?;
            }
            inspected.map(|_| ())
        },
        move |now| {
            if now >= next_fps_log
                && let Some(metrics) = &poll_metrics
            {
                let fps = metrics
                    .lock()
                    .map_err(|_| io::Error::other("Capture metrics lock poisoned"))?
                    .take_fps_log(now);
                if let Some(fps) = fps {
                    next_fps_log = now + FPS_LOG_INTERVAL;
                    log::info!(
                        "Capture FPS: received={:.1} unique={:.1} skipped={} interval_s={:.1} window_mapping_ms={:?} window_long_gap_pct={:?} timing_ready={}",
                        fps.received_fps,
                        fps.unique_fps,
                        fps.skipped_buffers,
                        fps.duration_s,
                        fps.timing.mapping_mean_ms,
                        fps.timing.long_gap_pct,
                        fps.timing.ready,
                    );
                }
            }
            Ok(())
        },
    )
}

fn rgb_caps() -> gst::Caps {
    let formats = gst::List::from_iter(
        SUPPORTED_FORMATS
            .iter()
            .map(|(format, _)| format.to_str().to_send_value()),
    );
    gst::Caps::builder("video/x-raw")
        .field("format", formats)
        .build()
}

fn dmabuf_fps_caps() -> gst::Caps {
    let mut caps = rgb_caps();
    caps.make_mut()
        .set_features(0, Some(gst::CapsFeatures::new(["memory:DMABuf"])));
    // Also accept the modern representation of linear DRM buffers. Ordinary
    // RGB DMA-BUF caps above additionally allow implicit modifiers in PipeWire.
    caps.make_mut().append(linear_dmabuf_caps());
    caps
}

fn linear_dmabuf_caps() -> gst::Caps {
    gst::Caps::builder("video/x-raw")
        .features(["memory:DMABuf"])
        .field("format", "DMA_DRM")
        .field(
            "drm-format",
            gst::List::new(["AR24", "XR24", "AB24", "XB24"]),
        )
        .build()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FpsMode {
    Unmapped,
    DecodePanel,
}

#[derive(Default)]
struct FpsStats {
    received: u64,
    skipped: u64,
    valid: u64,
    unique: u64,
    frame_ids: u64,
    missing_ids: u64,
    counter_jumps: u64,
    rejected: u64,
    searching: u64,
    mapping: TimingStats,
    decoding: TimingStats,
}

impl FpsStats {
    fn observe_packet(&mut self, packet: VisualPacket, previous: Option<VisualPacket>) {
        self.valid += 1;
        self.unique += u64::from(previous != Some(packet));
        match previous {
            None => self.frame_ids += 1,
            Some(previous) => {
                let delta = packet.frame_seq.wrapping_sub(previous.frame_seq);
                if delta >= 0x8000 {
                    self.counter_jumps += 1;
                } else if delta > 0 {
                    self.frame_ids += 1;
                    self.missing_ids += u64::from(delta - 1);
                }
            }
        }
    }
}

pub fn run_fps(mode: FpsMode) -> io::Result<()> {
    init_gstreamer()?;
    let stop = AtomicBool::new(false);
    log::info!(
        "DMA-BUF FPS diagnostic ({mode:?}): select a window, screen, or Share region (on KDE). Stop with Ctrl+C."
    );
    let mut screencast =
        WindowScreencast::open_with_sources(&stop, SourceSelection::WindowOrMonitor)?;
    let (fd, node) = screencast.take_pipewire()?;
    let stats = Arc::new(Mutex::new(FpsStats::default()));
    let callback_stats = stats.clone();
    let mut decoder = VisualDecoder::new();
    let mut previous = None;
    let panel_found = Arc::new(AtomicBool::new(false));
    let callback_panel_found = panel_found.clone();
    let discovery_deadline = Instant::now() + FRAME_TIMEOUT;
    let mut first = true;
    let mut logged_at = Instant::now();
    let caps = match mode {
        FpsMode::Unmapped => dmabuf_fps_caps(),
        FpsMode::DecodePanel => linear_dmabuf_caps(),
    };
    run_pipewire_samples(
        fd,
        node,
        &stop,
        &caps,
        move |sample, arrived_at, _| {
            let Some(sample) = sample else {
                let mut stats = callback_stats
                    .lock()
                    .map_err(|_| io::Error::other("Capture FPS statistics lock poisoned"))?;
                stats.received += 1;
                stats.skipped += 1;
                return Ok(());
            };
            let buffer = sample
                .buffer()
                .ok_or_else(|| io::Error::other("Capture sample has no buffer"))?;
            require_dmabuf(buffer)?;
            if first {
                log::info!(
                    "Capture memory: dmabuf ({} memory blocks)",
                    buffer.n_memory()
                );
                first = false;
            }
            let mut mapped_at = None;
            let packet = match mode {
                FpsMode::Unmapped => None,
                FpsMode::DecodePanel => with_sample_frame(sample, arrived_at, |frame| {
                    mapped_at = Some(Instant::now());
                    decoder.decode_fixed_panel(&frame)
                })?,
            };
            let finished = Instant::now();
            let mut stats = callback_stats
                .lock()
                .map_err(|_| io::Error::other("Capture FPS statistics lock poisoned"))?;
            stats.received += 1;
            if mode == FpsMode::DecodePanel {
                let mapped_at = mapped_at.unwrap_or(finished);
                stats
                    .mapping
                    .observe(mapped_at.saturating_duration_since(arrived_at));
                stats
                    .decoding
                    .observe(finished.saturating_duration_since(mapped_at));
                if let Some(packet) = packet {
                    stats.observe_packet(packet, previous);
                    previous = Some(packet);
                    callback_panel_found.store(true, Ordering::Relaxed);
                } else if previous.is_some() {
                    stats.rejected += 1;
                } else {
                    stats.searching += 1;
                }
            }
            Ok(())
        },
        move |now| {
            if mode == FpsMode::DecodePanel
                && !panel_found.load(Ordering::Relaxed)
                && now >= discovery_deadline
            {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "No valid visual panel within 10 seconds; include the entire grid and both finder bars in the capture region",
                ));
            }
            let elapsed = now.saturating_duration_since(logged_at);
            if elapsed >= FPS_LOG_INTERVAL {
                let stats = std::mem::take(
                    &mut *stats
                        .lock()
                        .map_err(|_| io::Error::other("Capture FPS statistics lock poisoned"))?,
                );
                let seconds = elapsed.as_secs_f64();
                if mode == FpsMode::Unmapped {
                    log::info!(
                        "Capture FPS (unmapped): received={:.1} skipped={} memory=dmabuf unique=unknown interval_s={:.1}",
                        stats.received as f64 / seconds,
                        stats.skipped,
                        seconds,
                    );
                } else {
                    log::info!(
                        "Capture FPS (decoded): received={:.1} valid={:.1} unique={:.1} frame_ids={:.1} skipped={} rejected={} searching={} missing_ids={} counter_jumps={} map_mean_ms={:.3} map_max_ms={:.3} decode_mean_ms={:.3} decode_max_ms={:.3} interval_s={:.1}",
                        stats.received as f64 / seconds,
                        stats.valid as f64 / seconds,
                        stats.unique as f64 / seconds,
                        stats.frame_ids as f64 / seconds,
                        stats.skipped,
                        stats.rejected,
                        stats.searching,
                        stats.missing_ids,
                        stats.counter_jumps,
                        stats.mapping.mean_ms,
                        stats.mapping.max_ms,
                        stats.decoding.mean_ms,
                        stats.decoding.max_ms,
                        seconds,
                    );
                }
                logged_at = now;
            }
            Ok(())
        },
    )
}

fn require_dmabuf(buffer: &gst::BufferRef) -> io::Result<()> {
    if buffer.n_memory() == 0
        || !buffer
            .iter_memories()
            .all(|memory| memory.is_type("dmabuf"))
    {
        let types: Vec<_> = buffer
            .iter_memories()
            .map(|memory| memory.allocator().map(|allocator| allocator.memory_type()))
            .collect();
        return Err(io::Error::other(format!(
            "DMA-BUF diagnostic received non-DMA-BUF memory {types:?}; stopping rather than reporting a fallback as DMA-BUF capture"
        )));
    }
    Ok(())
}

fn run_pipewire_samples<F, P>(
    fd: OwnedFd,
    node: u32,
    stop: &AtomicBool,
    caps: &gst::Caps,
    mut on_sample: F,
    mut on_poll: P,
) -> io::Result<()>
where
    F: FnMut(Option<&gst::Sample>, Instant, Option<gst::ClockTime>) -> io::Result<()>
        + Send
        + 'static,
    P: FnMut(Instant) -> io::Result<()>,
{
    let source = gst::ElementFactory::make("pipewiresrc")
        .property("fd", fd.as_raw_fd())
        .property("path", node.to_string())
        .property("max-buffers", 4_i32)
        .build()
        .map_err(io::Error::other)?;
    if source.find_property("on-disconnect").is_some() {
        source.set_property_from_str("on-disconnect", "error");
    }
    if caps
        .features(0)
        .is_some_and(|features| features.contains("memory:DMABuf"))
    {
        if source.find_property("use-bufferpool").is_none() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "DMA-BUF diagnostic requires pipewiresrc with use-bufferpool support",
            ));
        }
        source.set_property("use-bufferpool", true);
    }
    let sink = gst_app::AppSink::builder()
        .caps(caps)
        .max_buffers(1)
        .drop(true)
        .sync(false)
        .enable_last_sample(false)
        .wait_on_eos(false)
        .build();
    if sink.find_property("processing-deadline").is_some() {
        sink.set_property("processing-deadline", 0_u64);
    }
    let callback_error: Arc<Mutex<Option<io::Error>>> = Arc::new(Mutex::new(None));
    let first_frame = Arc::new(AtomicBool::new(false));
    let callback_first_frame = first_frame.clone();
    let callback_failure = callback_error.clone();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |sink| {
                // Timestamp before mapping, decoding, channel delivery, or wakeup.
                let arrived_at = Instant::now();
                let running_time = sink.current_running_time();
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                let inspected = usable_sample(&sample).and_then(|usable| {
                    on_sample(usable, arrived_at, running_time)?;
                    Ok(usable.is_some())
                });
                let usable = match inspected {
                    Ok(usable) => usable,
                    Err(error) => {
                        log::error!("Cannot inspect capture sample: {error}");
                        if let Ok(mut slot) = callback_failure.lock()
                            && slot.is_none()
                        {
                            *slot = Some(error);
                        }
                        return Err(gst::FlowError::Error);
                    }
                };
                if usable
                    && !callback_first_frame.swap(true, Ordering::Relaxed)
                    && let Some(caps) = sample.caps()
                {
                    log::info!("Capture stream negotiated {caps}");
                }
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    let pipeline = gst::Pipeline::new();
    pipeline
        .add_many([&source, sink.upcast_ref()])
        .map_err(io::Error::other)?;
    source.link(&sink).map_err(io::Error::other)?;
    let bus = pipeline
        .bus()
        .ok_or_else(|| io::Error::other("Capture pipeline has no bus"))?;
    let started = Instant::now();
    let result = (|| {
        pipeline
            .set_state(gst::State::Playing)
            .map_err(io::Error::other)?;
        // The stream may be damage-driven, so lack of subsequent frames is valid.
        // Only waiting for the first frame has a deadline.
        while !stop.load(Ordering::Relaxed) {
            on_poll(Instant::now())?;
            if let Ok(mut slot) = callback_error.lock()
                && let Some(error) = slot.take()
            {
                return Err(error);
            }
            if let Some(message) = bus.timed_pop_filtered(
                gst::ClockTime::from_mseconds(50),
                &[gst::MessageType::Error, gst::MessageType::Eos],
            ) {
                if let Ok(mut slot) = callback_error.lock()
                    && let Some(error) = slot.take()
                {
                    return Err(error);
                }
                match message.view() {
                    gst::MessageView::Error(error) => {
                        return Err(io::Error::other(format!(
                            "Capture pipeline: {} ({:?})",
                            error.error(),
                            error.debug()
                        )));
                    }
                    gst::MessageView::Eos(_) => {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            "Capture stream ended",
                        ));
                    }
                    _ => {}
                }
            }
            if started.elapsed() > FRAME_TIMEOUT && !first_frame.load(Ordering::Relaxed) {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Capture produced no usable image buffers within 10 seconds",
                ));
            }
        }
        Ok(())
    })();
    let stopped = pipeline
        .set_state(gst::State::Null)
        .map_err(io::Error::other);
    // fd remains alive until after the pipeline has stopped.
    drop(fd);
    result.and(stopped.map(|_| ()))
}

/// KWin can send metadata-only updates with CORRUPTED set: their image
/// contents must not be read. GAP and empty buffers likewise contain no image.
/// Filter before checking DMA-BUF memory or mapping, without treating these
/// arrivals as evidence that capture has produced its first usable image.
fn usable_sample(sample: &gst::Sample) -> io::Result<Option<&gst::Sample>> {
    let buffer = sample
        .buffer()
        .ok_or_else(|| io::Error::other("Capture sample has no buffer"))?;
    if buffer
        .flags()
        .intersects(gst::BufferFlags::CORRUPTED | gst::BufferFlags::GAP)
        || buffer.size() == 0
    {
        log::debug!(
            "Skipping capture buffer: flags={:?} size={}",
            buffer.flags(),
            buffer.size()
        );
        return Ok(None);
    }
    Ok(Some(sample))
}

/// Pipeline running-time lag, not physical display age. Invalid, discontinuous,
/// future, or non-time timestamps remain unavailable rather than being clamped.
fn sample_running_time_lag(sample: &gst::Sample, now: Option<gst::ClockTime>) -> Option<Duration> {
    let buffer = sample.buffer()?;
    if buffer
        .flags()
        .intersects(gst::BufferFlags::DISCONT | gst::BufferFlags::CORRUPTED)
    {
        return None;
    }
    let segment = sample.segment()?.downcast_ref::<gst::ClockTime>()?;
    if segment.rate() != 1.0 {
        return None;
    }
    let running_time = segment.to_running_time(buffer.pts()?)?;
    now?.checked_sub(running_time)
        .map(|lag| Duration::from_nanos(lag.nseconds()))
}

pub fn with_sample_frame<T>(
    sample: &gst::Sample,
    arrived_at: Instant,
    f: impl FnOnce(FrameView<'_>) -> io::Result<T>,
) -> io::Result<T> {
    let caps = sample
        .caps()
        .ok_or_else(|| io::Error::other("Capture frame has no caps"))?;
    let info = readable_video_info(caps)?;
    let format = pixel_format(info.format()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("Unsupported capture pixel format {:?}", info.format()),
        )
    })?;
    let buffer = sample
        .buffer()
        .ok_or_else(|| io::Error::other("Capture sample has no buffer"))?;
    if buffer.flags().contains(gst::BufferFlags::CORRUPTED) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Capture frame is marked corrupted",
        ));
    }
    let frame = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info)
        .map_err(io::Error::other)?;
    let stride = usize::try_from(frame.plane_stride()[0]).map_err(io::Error::other)?;
    let data = frame.plane_data(0).map_err(io::Error::other)?;
    validate_rgb32_layout(
        data,
        frame.width() as usize,
        frame.height() as usize,
        stride,
    )?;
    f(FrameView {
        arrived_at,
        width: frame.width(),
        height: frame.height(),
        stride,
        format,
        data,
        pts: buffer.pts(),
    })
}

fn readable_video_info(caps: &gst::CapsRef) -> io::Result<gst_video::VideoInfo> {
    let structure = caps
        .structure(0)
        .ok_or_else(|| io::Error::other("Capture caps have no video structure"))?;
    if structure.get::<&str>("format").ok() != Some("DMA_DRM") {
        return gst_video::VideoInfo::from_caps(caps).map_err(io::Error::other);
    }
    // DMA_DRM is a transport description, not a CPU pixel layout. These four
    // DRM names without a modifier describe linear packed 8-bit RGB. Relabel
    // only the metadata for mapping; never convert, copy, or guess tiled data.
    let drm_format = structure
        .get::<&str>("drm-format")
        .map_err(io::Error::other)?;
    let format = match drm_format {
        "AR24" => "BGRA",
        "XR24" => "BGRx",
        "AB24" => "RGBA",
        "XB24" => "RGBx",
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "CPU panel decoding requires linear AR24/XR24/AB24/XB24 DMA-BUF; got {drm_format}"
                ),
            ));
        }
    };
    let mut readable = caps.copy();
    let readable = readable.make_mut();
    readable.set_features(0, None);
    let structure = readable
        .structure_mut(0)
        .ok_or_else(|| io::Error::other("Capture caps have no video structure"))?;
    structure.set("format", format);
    structure.remove_field("drm-format");
    gst_video::VideoInfo::from_caps(readable).map_err(io::Error::other)
}

#[cfg(test)]
fn observe(sample: &gst::Sample, arrived_at: Instant) -> io::Result<Observation> {
    with_sample_frame(sample, arrived_at, |frame| {
        let color = classify_rgb32(
            frame.data,
            frame.width as usize,
            frame.height as usize,
            frame.stride,
            frame.format,
        )?;
        Ok(Observation {
            arrived_at: frame.arrived_at,
            size: (frame.width, frame.height),
            color,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoded_fps_distinguishes_packets_frame_ids_wrap_gaps_and_counter_resets() {
        let mut bytes = [0_u8; 20];
        bytes[2..4].copy_from_slice(&65534_u16.to_be_bytes());
        let crc = crate::visual_wire::crc16_ccitt(&bytes[1..18]);
        bytes[18..20].copy_from_slice(&crc.to_be_bytes());
        let mut packet = VisualPacket::decode(&bytes).unwrap();
        let mut previous = None;
        let mut stats = FpsStats::default();
        for (frame, key) in [
            (65534, 0),
            (65534, 0),
            (65534, 1),
            (65535, 1),
            (0, 1),
            (2, 1),
            (1, 1),
            (2, 1),
        ] {
            packet.frame_seq = frame;
            packet.key_seq = key;
            stats.observe_packet(packet, previous);
            previous = Some(packet);
        }
        assert_eq!(stats.valid, 8);
        assert_eq!(stats.unique, 7);
        assert_eq!(stats.frame_ids, 5);
        assert_eq!(stats.missing_ids, 1);
        assert_eq!(stats.counter_jumps, 1);

        // Logging clears interval counters without forgetting the last packet.
        stats = FpsStats::default();
        stats.observe_packet(packet, previous);
        assert_eq!(stats.valid, 1);
        assert_eq!(stats.unique, 0);
        assert_eq!(stats.frame_ids, 0);
    }

    #[test]
    fn cpu_decode_rejects_non_linear_or_unsupported_drm_layouts_before_mapping() {
        gst::init().unwrap();
        for drm_format in ["AR24:0x0100000000000001", "AR30", "NV12"] {
            let caps = gst::Caps::builder("video/x-raw")
                .features(["memory:DMABuf"])
                .field("format", "DMA_DRM")
                .field("drm-format", drm_format)
                .field("width", 3_i32)
                .field("height", 3_i32)
                .build();
            assert_eq!(
                readable_video_info(&caps).unwrap_err().kind(),
                io::ErrorKind::Unsupported
            );
        }
    }

    #[test]
    fn dma_fps_caps_exclude_cpu_fallback_and_memory_check_rejects_empty_or_cpu_buffers() {
        gst::init().unwrap();
        let caps = dmabuf_fps_caps();
        assert!(!caps.can_intersect(&rgb_caps()));
        for index in 0..caps.size() {
            assert!(caps.features(index).unwrap().contains("memory:DMABuf"));
        }
        assert!(require_dmabuf(&gst::Buffer::new()).is_err());
        let buffer = gst::Buffer::with_size(64).unwrap();
        let error = require_dmabuf(&buffer).unwrap_err();
        assert!(error.to_string().contains("non-DMA-BUF memory"));
    }

    #[test]
    fn capture_age_uses_segment_running_time_and_preserves_unavailable_values() {
        gst::init().unwrap();
        let mut segment = gst::FormattedSegment::<gst::ClockTime>::new();
        segment.set_start(gst::ClockTime::from_mseconds(100));
        segment.set_base(gst::ClockTime::from_mseconds(10));
        let mut buffer = gst::Buffer::new();
        buffer
            .get_mut()
            .unwrap()
            .set_pts(gst::ClockTime::from_mseconds(150));
        let sample = gst::Sample::builder()
            .buffer(&buffer)
            .segment(&segment)
            .build();
        assert_eq!(
            sample_running_time_lag(&sample, Some(gst::ClockTime::from_mseconds(80))),
            Some(Duration::from_millis(20))
        );
        assert_eq!(
            sample_running_time_lag(&sample, Some(gst::ClockTime::from_mseconds(59))),
            None
        );
        assert_eq!(sample_running_time_lag(&sample, None), None);
        assert_eq!(
            sample_running_time_lag(
                &gst::Sample::builder()
                    .buffer(&buffer)
                    .segment(&gst::FormattedSegment::<gst::format::Bytes>::new())
                    .build(),
                Some(gst::ClockTime::SECOND)
            ),
            None
        );
        drop(sample);
        buffer
            .get_mut()
            .unwrap()
            .set_flags(gst::BufferFlags::DISCONT);
        let sample = gst::Sample::builder()
            .buffer(&buffer)
            .segment(&segment)
            .build();
        assert_eq!(
            sample_running_time_lag(&sample, Some(gst::ClockTime::SECOND)),
            None
        );
    }

    #[test]
    fn observes_all_supported_formats_with_video_metadata_offset_and_padded_stride() {
        gst::init().unwrap();
        for &(format, _) in SUPPORTED_FORMATS {
            let info = gst_video::VideoInfo::builder(format, 3, 3).build().unwrap();
            let caps = info.to_caps().unwrap();
            let format_info = info.format_info();
            let poffset = format_info.poffset();
            let mut data = vec![255; 16 + 32 * 3];
            for y in 0..3 {
                for x in 0..3 {
                    let offset = 16 + y * 32 + x * 4;
                    let pixel = &mut data[offset..offset + 4];
                    pixel.fill(0);
                    pixel[poffset[0] as usize] = 220;
                    pixel[poffset[1] as usize] = 20;
                    pixel[poffset[2] as usize] = 10;
                }
            }
            let mut buffer = gst::Buffer::from_mut_slice(data);
            gst_video::VideoMeta::add_full(
                buffer.get_mut().unwrap(),
                gst_video::VideoFrameFlags::empty(),
                format,
                3,
                3,
                &[16],
                &[32],
            )
            .unwrap();
            let mut layouts = vec![caps];
            let drm_format = match format {
                gst_video::VideoFormat::Bgra => Some("AR24"),
                gst_video::VideoFormat::Bgrx => Some("XR24"),
                gst_video::VideoFormat::Rgba => Some("AB24"),
                gst_video::VideoFormat::Rgbx => Some("XB24"),
                _ => None,
            };
            if let Some(drm_format) = drm_format {
                layouts.push(
                    gst::Caps::builder("video/x-raw")
                        .features(["memory:DMABuf"])
                        .field("format", "DMA_DRM")
                        .field("drm-format", drm_format)
                        .field("width", 3_i32)
                        .field("height", 3_i32)
                        .build(),
                );
            }
            for caps in layouts {
                let sample = gst::Sample::builder().caps(&caps).buffer(&buffer).build();
                let now = Instant::now();
                let observation = observe(&sample, now).unwrap();
                assert_eq!(observation.arrived_at, now);
                assert_eq!(observation.size, (3, 3));
                assert_eq!(
                    observation.color,
                    Some(Color::Red),
                    "format={format:?} caps={caps}"
                );
            }
        }
    }

    #[test]
    fn skips_unusable_buffers_and_decodes_the_next_image() {
        gst::init().unwrap();
        let info = gst_video::VideoInfo::builder(gst_video::VideoFormat::Bgra, 1, 1)
            .build()
            .unwrap();
        let caps = info.to_caps().unwrap();
        let mut decoded = 0;
        // Flagged buffers deliberately carry no usable caps: they must be
        // ignored before layout validation or pixel mapping can run.
        for flags in [gst::BufferFlags::CORRUPTED, gst::BufferFlags::GAP] {
            let mut buffer = gst::Buffer::from_mut_slice(vec![0, 0, 255, 255]);
            buffer.get_mut().unwrap().set_flags(flags);
            let sample = gst::Sample::builder().buffer(&buffer).build();
            if let Some(sample) = usable_sample(&sample).unwrap() {
                observe(sample, Instant::now()).unwrap();
                decoded += 1;
            }
        }
        let empty = gst::Sample::builder().buffer(&gst::Buffer::new()).build();
        assert!(usable_sample(&empty).unwrap().is_none());
        assert_eq!(decoded, 0);
        let buffer = gst::Buffer::from_mut_slice(vec![0, 0, 255, 255]);
        let sample = gst::Sample::builder().caps(&caps).buffer(&buffer).build();
        if let Some(sample) = usable_sample(&sample).unwrap() {
            assert_eq!(
                observe(sample, Instant::now()).unwrap().color,
                Some(Color::Red)
            );
            decoded += 1;
        }
        assert_eq!(decoded, 1);
        // Missing buffers and invalid layouts remain real errors.
        assert!(usable_sample(&gst::Sample::builder().build()).is_err());
        let invalid = gst::Sample::builder().buffer(&buffer).build();
        assert!(observe(usable_sample(&invalid).unwrap().unwrap(), Instant::now()).is_err());
    }

    #[test]
    fn rejects_missing_caps_wrong_format_and_corrupted_frames() {
        gst::init().unwrap();
        assert!(observe(&gst::Sample::builder().build(), Instant::now()).is_err());
        for (format, length, corrupted) in [
            (gst_video::VideoFormat::Rgb, 3, false),
            (gst_video::VideoFormat::Bgra, 4, true),
        ] {
            let info = gst_video::VideoInfo::builder(format, 1, 1).build().unwrap();
            let caps = info.to_caps().unwrap();
            let mut buffer = gst::Buffer::from_mut_slice(vec![0; length]);
            if corrupted {
                buffer
                    .get_mut()
                    .unwrap()
                    .set_flags(gst::BufferFlags::CORRUPTED);
            }
            let sample = gst::Sample::builder().caps(&caps).buffer(&buffer).build();
            assert!(observe(&sample, Instant::now()).is_err());
        }
    }

    #[test]
    fn portal_wait_handles_completion_and_preexisting_cancellation_without_sleep() {
        let context = glib::MainContext::new();
        let stop = AtomicBool::new(false);
        assert_eq!(
            context
                .block_on(cancellable(std::future::ready(Ok(42)), &stop))
                .unwrap(),
            42
        );
        stop.store(true, Ordering::Relaxed);
        let result = context.block_on(cancellable(
            std::future::pending::<ashpd::Result<()>>(),
            &stop,
        ));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Interrupted);
    }
}
