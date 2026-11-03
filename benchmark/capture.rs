//! Portal session and GStreamer capture, isolated from the Wayland event thread.

use crate::{
    color_window::Color,
    detection::{PixelFormat, classify_rgb32, validate_rgb32_layout},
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

impl WindowScreencast {
    pub fn open(stop: &AtomicBool) -> io::Result<Self> {
        let context = glib::MainContext::new();
        let proxy = context.block_on(cancellable(Screencast::new(), stop))?;
        let session =
            context.block_on(cancellable(proxy.create_session(Default::default()), stop))?;
        let setup = context.block_on(cancellable(
            async {
                let sources = proxy.available_source_types().await?;
                if !sources.contains(SourceType::Window) {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "This desktop's ScreenCast portal does not support window capture",
                    )
                    .into());
                }
                proxy
                    .select_sources(
                        &session,
                        SelectSourcesOptions::default()
                            .set_sources(Some(SourceType::Window.into()))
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
                        io::Error::other("Portal must return exactly one window stream").into(),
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
    run_pipewire_frames(fd, node, stop, move |frame| {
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
        Ok(())
    })
}

pub fn run_pipewire_frames<F>(
    fd: OwnedFd,
    node: u32,
    stop: &AtomicBool,
    mut on_frame: F,
) -> io::Result<()>
where
    F: FnMut(FrameView<'_>) -> io::Result<()> + Send + 'static,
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
    let formats = gst::List::from_iter(
        SUPPORTED_FORMATS
            .iter()
            .map(|(format, _)| format.to_str().to_send_value()),
    );
    let sink = gst_app::AppSink::builder()
        .caps(
            &gst::Caps::builder("video/x-raw")
                .field("format", formats)
                .build(),
        )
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
                let sample = sink.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                if let Err(error) = with_sample_frame(&sample, arrived_at, &mut on_frame) {
                    log::error!("Cannot inspect capture frame: {error}");
                    if let Ok(mut slot) = callback_failure.lock()
                        && slot.is_none()
                    {
                        *slot = Some(error);
                    }
                    return Err(gst::FlowError::Error);
                }
                if !callback_first_frame.swap(true, Ordering::Relaxed)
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
                    "Capture produced no frames within 10 seconds",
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

pub fn with_sample_frame<T>(
    sample: &gst::Sample,
    arrived_at: Instant,
    f: impl FnOnce(FrameView<'_>) -> io::Result<T>,
) -> io::Result<T> {
    let caps = sample
        .caps()
        .ok_or_else(|| io::Error::other("Capture frame has no caps"))?;
    let info = gst_video::VideoInfo::from_caps(caps).map_err(io::Error::other)?;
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
            let sample = gst::Sample::builder().caps(&caps).buffer(&buffer).build();
            let now = Instant::now();
            let observation = observe(&sample, now).unwrap();
            assert_eq!(observation.arrived_at, now);
            assert_eq!(observation.size, (3, 3));
            assert_eq!(observation.color, Some(Color::Red), "format={format:?}");
        }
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
