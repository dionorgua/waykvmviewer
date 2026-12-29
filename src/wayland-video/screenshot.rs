//! One-shot screenshot consumer on the shared latest-frame slot.

use crate::{
    LOG_TARGET,
    capture_format::{FrameFormatProfile, FrameProcessing},
    frame_tap::{Frame, FrameTap, FrameTiming, copy_frame},
};
use crossbeam_channel::{Sender, TrySendError, bounded};
use gstreamer::{self as gst, prelude::*};
use std::{
    fs::{self, OpenOptions},
    io,
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, atomic::AtomicBool},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const REQUEST_CAPACITY: usize = 4;
const FRAME_WAIT_TIMEOUT: Duration = Duration::from_secs(1);
const ENCODE_TIMEOUT: Duration = Duration::from_secs(5);
const CANCEL_POLL: Duration = Duration::from_millis(50);
const MAX_FILENAME_ATTEMPTS: u32 = 1000;
const MAX_ENCODED_IMAGE_BYTES: usize = 256 * 1024 * 1024;
static NEXT_TEMPORARY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

type PendingResult<T> = Arc<Mutex<Option<Result<T, String>>>>;

/// Pixel rectangle in the aspect-corrected screenshot frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScreenshotRegion {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// One screenshot request with the presentation-derived output size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScreenshotRequest {
    pub directory: PathBuf,
    /// None saves the captured frame dimensions without resampling.
    pub output_dimensions: Option<(u32, u32)>,
    /// Optional crop in the aspect-corrected frame coordinate space.
    pub region: Option<ScreenshotRegion>,
}

/// One request to encode a captured image as PNG bytes for an in-memory consumer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageCaptureRequest {
    /// None keeps the captured frame dimensions without resampling.
    pub output_dimensions: Option<(u32, u32)>,
    /// Optional crop in the aspect-corrected frame coordinate space.
    pub region: Option<ScreenshotRegion>,
}

enum ImageRequest {
    File(ScreenshotRequest),
    Image(ImageCaptureRequest),
}

pub(crate) struct ScreenshotConsumer {
    sender: Option<Sender<ImageRequest>>,
    result: PendingResult<PathBuf>,
    image_result: PendingResult<Vec<u8>>,
    cancel: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|cancel| cancel.load(std::sync::atomic::Ordering::Acquire))
}

impl ScreenshotConsumer {
    pub(crate) fn start(tap: FrameTap, wake: Arc<dyn Fn() + Send + Sync>) -> io::Result<Self> {
        let (sender, receiver) = bounded(REQUEST_CAPACITY);
        let result = Arc::new(Mutex::new(None));
        let worker_result = Arc::clone(&result);
        let image_result = Arc::new(Mutex::new(None));
        let worker_image_result = Arc::clone(&image_result);
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel);
        let thread = thread::Builder::new()
            .name("screenshot".into())
            .spawn(move || {
                run(
                    receiver,
                    tap,
                    worker_result,
                    worker_image_result,
                    wake,
                    worker_cancel,
                )
            })?;
        Ok(Self {
            sender: Some(sender),
            result,
            image_result,
            cancel,
            thread: Some(thread),
        })
    }

    pub(crate) fn request(&self, request: ScreenshotRequest) -> io::Result<()> {
        self.send(ImageRequest::File(request))
    }

    pub(crate) fn request_image(&self, request: ImageCaptureRequest) -> io::Result<()> {
        self.send(ImageRequest::Image(request))
    }

    fn send(&self, request: ImageRequest) -> io::Result<()> {
        let sender = self.sender.as_ref().ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotConnected, "Screenshot consumer stopped")
        })?;
        match sender.try_send(request) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Screenshot queue is full",
            )),
            Err(TrySendError::Disconnected(_)) => Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Screenshot consumer stopped",
            )),
        }
    }

    pub(crate) fn take_result(&self) -> Option<Result<PathBuf, String>> {
        self.result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    pub(crate) fn take_image_result(&self) -> Option<Result<Vec<u8>, String>> {
        self.image_result
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}

impl Drop for ScreenshotConsumer {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Release);
        self.sender.take();
        let Some(thread) = self.thread.take() else {
            return;
        };
        if thread.is_finished() {
            if thread.join().is_err() {
                log::error!(target: LOG_TARGET, "Screenshot consumer panicked");
            }
            return;
        }
        let teardown = thread::Builder::new()
            .name("screenshot-teardown".into())
            .spawn(move || {
                if thread.join().is_err() {
                    log::error!(target: LOG_TARGET, "Screenshot consumer panicked");
                }
            });
        if let Err(error) = teardown {
            log::error!(
                target: LOG_TARGET,
                "Cannot start screenshot teardown thread: {error}"
            );
        }
    }
}

fn run(
    receiver: crossbeam_channel::Receiver<ImageRequest>,
    tap: FrameTap,
    result: PendingResult<PathBuf>,
    image_result: PendingResult<Vec<u8>>,
    wake: Arc<dyn Fn() + Send + Sync>,
    cancel: Arc<AtomicBool>,
) {
    while !is_cancelled(Some(&cancel)) {
        let Ok(request) = receiver.recv() else {
            break;
        };
        if is_cancelled(Some(&cancel)) {
            break;
        }
        let outcome = match request {
            ImageRequest::File(request) => ImageOutcome::File(request_screenshot(
                &tap,
                &request,
                SystemTime::now(),
                Some(&cancel),
            )),
            ImageRequest::Image(request) => {
                ImageOutcome::Image(request_image(&tap, &request, Some(&cancel)))
            }
        };
        if is_cancelled(Some(&cancel)) {
            break;
        }
        match outcome {
            ImageOutcome::File(outcome) => {
                *result
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
            }
            ImageOutcome::Image(outcome) => {
                *image_result
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outcome);
            }
        }
        wake();
    }
}

enum ImageOutcome {
    File(Result<PathBuf, String>),
    Image(Result<Vec<u8>, String>),
}

fn wait_for_frame(tap: &FrameTap, cancel: Option<&AtomicBool>) -> Result<Frame, String> {
    let deadline = Instant::now() + FRAME_WAIT_TIMEOUT;
    let frame = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break None;
        }
        if let Some(frame) = tap.wait_latest(remaining.min(CANCEL_POLL)) {
            break Some(frame);
        }
        if is_cancelled(cancel) {
            return Err("Screenshot cancelled".to_owned());
        }
    };
    let frame = frame.ok_or_else(|| "No video frame is available".to_owned())?;
    if frame.generation != tap.generation() {
        return Err("Video stream restarted".to_owned());
    }
    Ok(frame)
}

fn request_screenshot(
    tap: &FrameTap,
    request: &ScreenshotRequest,
    now: SystemTime,
    cancel: Option<&AtomicBool>,
) -> Result<PathBuf, String> {
    let _enabled = tap.enable_scope();
    let frame = wait_for_frame(tap, cancel)?;
    save_screenshot_with_cancel(
        frame,
        &request.directory,
        request.output_dimensions,
        request.region,
        now,
        cancel,
    )
}

fn request_image(
    tap: &FrameTap,
    request: &ImageCaptureRequest,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>, String> {
    let _enabled = tap.enable_scope();
    let frame = wait_for_frame(tap, cancel)?;
    image_bytes(frame, request.output_dimensions, request.region, cancel)
}

fn image_bytes(
    frame: Frame,
    output_dimensions: Option<(u32, u32)>,
    region: Option<ScreenshotRegion>,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>, String> {
    let encoding = prepare_encoding(frame, output_dimensions, region)?;
    encode_png_bytes(encoding, cancel)
}

#[cfg(test)]
fn save_screenshot(
    frame: Frame,
    directory: &Path,
    output_dimensions: Option<(u32, u32)>,
    now: SystemTime,
) -> Result<PathBuf, String> {
    save_screenshot_with_cancel(frame, directory, output_dimensions, None, now, None)
}

fn prepare_encoding(
    frame: Frame,
    output_dimensions: Option<(u32, u32)>,
    region: Option<ScreenshotRegion>,
) -> Result<ScreenshotEncoding, String> {
    let profile = *frame.kind.profile();
    let mut data = Vec::new();
    let copied = copy_frame(frame, &mut data)
        .map_err(|error| format!("Cannot copy video frame: {error}"))?;
    let output = output_size(output_dimensions, (copied.width, copied.height))?;
    let frame_dimensions = output.unwrap_or((copied.width, copied.height));
    validate_region(region, frame_dimensions)?;
    Ok(ScreenshotEncoding {
        output,
        source_dimensions: (copied.width, copied.height),
        region,
        profile,
        caps: copied.caps,
        data,
        timing: copied.timing,
    })
}

fn save_screenshot_with_cancel(
    frame: Frame,
    directory: &Path,
    output_dimensions: Option<(u32, u32)>,
    region: Option<ScreenshotRegion>,
    now: SystemTime,
    cancel: Option<&AtomicBool>,
) -> Result<PathBuf, String> {
    let encoding = prepare_encoding(frame, output_dimensions, region)?;
    fs::create_dir_all(directory).map_err(|error| {
        format!(
            "Cannot create screenshot directory {}: {error}",
            directory.display()
        )
    })?;
    write_png_atomically(directory, encoding, now, cancel)
}

fn validate_region(region: Option<ScreenshotRegion>, frame: (usize, usize)) -> Result<(), String> {
    let Some(region) = region else {
        return Ok(());
    };
    let right = u64::from(region.x) + u64::from(region.width);
    let bottom = u64::from(region.y) + u64::from(region.height);
    if region.width == 0 || region.height == 0 || right > frame.0 as u64 || bottom > frame.1 as u64
    {
        return Err(format!(
            "Screenshot region {}x{}+{}+{} is outside {}x{}",
            region.width, region.height, region.x, region.y, frame.0, frame.1
        ));
    }
    Ok(())
}

struct ScreenshotEncoding {
    output: Option<(usize, usize)>,
    source_dimensions: (usize, usize),
    region: Option<ScreenshotRegion>,
    profile: FrameFormatProfile,
    caps: gst::Caps,
    data: Vec<u8>,
    timing: FrameTiming,
}

fn output_size(
    requested: Option<(u32, u32)>,
    source: (usize, usize),
) -> Result<Option<(usize, usize)>, String> {
    let Some((width, height)) = requested else {
        return Ok(None);
    };
    if width == 0 || height == 0 {
        return Err(format!(
            "Invalid screenshot output dimensions {width}x{height}"
        ));
    }
    let width = usize::try_from(width)
        .map_err(|_| format!("Screenshot output width {width} is out of range"))?;
    let height = usize::try_from(height)
        .map_err(|_| format!("Screenshot output height {height} is out of range"))?;
    Ok(((width, height) != source).then_some((width, height)))
}

fn publish_png(temporary: &Path, directory: &Path, now: SystemTime) -> Result<PathBuf, String> {
    let timestamp = format_timestamp(now);
    let base = format!("waykvmviewer_{timestamp}");
    for attempt in 0..MAX_FILENAME_ATTEMPTS {
        let name = if attempt == 0 {
            format!("{base}.png")
        } else {
            format!("{base}_{attempt}.png")
        };
        let destination = directory.join(name);
        match fs::hard_link(temporary, &destination) {
            Ok(()) => {
                if let Err(error) = fs::remove_file(temporary) {
                    log::warn!(
                        target: LOG_TARGET,
                        "Cannot remove temporary screenshot {}: {error}",
                        temporary.display()
                    );
                }
                return Ok(destination);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "Cannot publish screenshot {}: {error}",
                    destination.display()
                ));
            }
        }
    }
    Err(format!(
        "Cannot choose a unique screenshot filename in {}",
        directory.display()
    ))
}

fn format_timestamp(now: SystemTime) -> String {
    let seconds = now
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs());
    let days = (seconds / 86_400) as i64;
    let day_seconds = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = day_seconds / 3600;
    let minute = (day_seconds % 3600) / 60;
    let second = day_seconds % 60;
    format!("{year:04}{month:02}{day:02}_{hour:02}{minute:02}{second:02}")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (year + i64::from(month <= 2), month, day)
}

fn temporary_path(directory: &Path, sequence: u64) -> PathBuf {
    directory.join(format!(
        ".waykvmviewer-{}-{sequence}.tmp",
        std::process::id()
    ))
}

fn reserve_temporary_file(directory: &Path, sequence: u64) -> io::Result<(PathBuf, fs::File)> {
    let path = temporary_path(directory, sequence);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)?;
    Ok((path, file))
}

fn encode_png_bytes(
    encoding: ScreenshotEncoding,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>, String> {
    encode_png_to_memory(encoding, cancel)
}

fn write_png_atomically(
    directory: &Path,
    encoding: ScreenshotEncoding,
    now: SystemTime,
    cancel: Option<&AtomicBool>,
) -> Result<PathBuf, String> {
    let (temporary, file) = loop {
        let sequence = NEXT_TEMPORARY.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        match reserve_temporary_file(directory, sequence) {
            Ok(reserved) => break reserved,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "Cannot create temporary screenshot in {}: {error}",
                    directory.display()
                ));
            }
        }
    };
    if let Err(error) = encode_png_to_file(&file, encoding, cancel) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    let result = publish_png(&temporary, directory, now);
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

enum PngSink<'a> {
    File(&'a fs::File),
    Memory,
}

fn encode_png_to_file(
    file: &fs::File,
    encoding: ScreenshotEncoding,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    encode_png(encoding, PngSink::File(file), cancel).map(drop)
}

fn encode_png_to_memory(
    encoding: ScreenshotEncoding,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<u8>, String> {
    encode_png(encoding, PngSink::Memory, cancel)?
        .ok_or_else(|| "PNG encoder did not produce image data".to_owned())
}

fn encode_png(
    encoding: ScreenshotEncoding,
    destination: PngSink<'_>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<Vec<u8>>, String> {
    let ScreenshotEncoding {
        output,
        source_dimensions,
        region,
        profile,
        caps,
        data,
        timing,
    } = encoding;
    let pipeline = gst::Pipeline::new();
    let outcome = (|| -> Result<Option<Vec<u8>>, String> {
        let source = gst::ElementFactory::make("appsrc")
            .name("screenshot-source")
            .property("caps", &caps)
            .property("format", gst::Format::Time)
            .property("is-live", false)
            .property("block", true)
            .build()
            .map_err(|error| format!("Cannot create screenshot source: {error}"))?;
        let jpeg = match profile.processing {
            FrameProcessing::RawVideo => None,
            FrameProcessing::JpegDecode { parser, decoder } => {
                let parser = gst::ElementFactory::make(parser)
                    .name("screenshot-parser")
                    .build()
                    .map_err(|error| {
                        format!("Cannot create screenshot JPEG parser {parser}: {error}")
                    })?;
                let decoder = gst::ElementFactory::make(decoder)
                    .name("screenshot-decoder")
                    .build()
                    .map_err(|error| {
                        format!("Cannot create screenshot JPEG decoder {decoder}: {error}")
                    })?;
                Some((parser, decoder))
            }
        };
        let converter = gst::ElementFactory::make("videoconvert")
            .name("screenshot-converter")
            .build()
            .map_err(|error| format!("Cannot create screenshot converter: {error}"))?;
        let frame_dimensions = output.unwrap_or(source_dimensions);
        let scale = output
            .map(|(width, height)| {
                let width = i32::try_from(width)
                    .map_err(|_| "Screenshot output width is out of range".to_owned())?;
                let height = i32::try_from(height)
                    .map_err(|_| "Screenshot output height is out of range".to_owned())?;
                let scale = gst::ElementFactory::make("videoscale")
                    .name("screenshot-scale")
                    .build()
                    .map_err(|error| format!("Cannot create screenshot scaler: {error}"))?;
                Ok::<_, String>((scale, width, height))
            })
            .transpose()?;
        let filter = if output.is_some() || region.is_some() {
            let (width, height) = frame_dimensions;
            let width = i32::try_from(width)
                .map_err(|_| "Screenshot output width is out of range".to_owned())?;
            let height = i32::try_from(height)
                .map_err(|_| "Screenshot output height is out of range".to_owned())?;
            let mut builder = gst::Caps::builder("video/x-raw")
                .field("format", "RGB")
                .field("width", width)
                .field("height", height);
            if let Some(mode) = caps.structure(0)
                && let Ok(framerate) = mode.get::<gst::Fraction>("framerate")
            {
                builder = builder.field("framerate", framerate);
            }
            let caps = builder.build();
            Some(
                gst::ElementFactory::make("capsfilter")
                    .name("screenshot-size")
                    .property("caps", &caps)
                    .build()
                    .map_err(|error| format!("Cannot create screenshot size filter: {error}"))?,
            )
        } else {
            None
        };
        let crop = region
            .map(|region| {
                let frame = (frame_dimensions.0 as u32, frame_dimensions.1 as u32);
                let right = frame
                    .0
                    .checked_sub(region.x)
                    .and_then(|rest| rest.checked_sub(region.width))
                    .ok_or_else(|| "Screenshot region is outside the frame".to_owned())?;
                let bottom = frame
                    .1
                    .checked_sub(region.y)
                    .and_then(|rest| rest.checked_sub(region.height))
                    .ok_or_else(|| "Screenshot region is outside the frame".to_owned())?;
                let u32_property = |name: &str, value: u32| -> Result<i32, String> {
                    i32::try_from(value).map_err(|_| format!("Screenshot {name} is out of range"))
                };
                let element = gst::ElementFactory::make("videocrop")
                    .name("screenshot-crop")
                    .property("left", u32_property("left", region.x)?)
                    .property("right", u32_property("right", right)?)
                    .property("top", u32_property("top", region.y)?)
                    .property("bottom", u32_property("bottom", bottom)?)
                    .build()
                    .map_err(|error| format!("Cannot create screenshot cropper: {error}"))?;
                Ok::<_, String>(element)
            })
            .transpose()?;
        let encoder = gst::ElementFactory::make("pngenc")
            .name("screenshot-encoder")
            .build()
            .map_err(|error| format!("Cannot create PNG encoder: {error}"))?;
        let (sink, memory) = match destination {
            PngSink::File(file) => {
                let sink = gst::ElementFactory::make("fdsink")
                    .name("screenshot-sink")
                    .property("fd", file.as_raw_fd())
                    .property("sync", false)
                    .build()
                    .map_err(|error| format!("Cannot create screenshot sink: {error}"))?;
                (sink, false)
            }
            PngSink::Memory => {
                let sink = gst::ElementFactory::make("appsink")
                    .name("screenshot-sink")
                    .property("emit-signals", false)
                    .property("sync", false)
                    .property("max-buffers", 0u32)
                    .property("drop", false)
                    .property("wait-on-eos", false)
                    .build()
                    .map_err(|error| format!("Cannot create screenshot memory sink: {error}"))?;
                (sink, true)
            }
        };
        let mut elements = vec![source.clone()];
        if let Some((parser, decoder)) = &jpeg {
            elements.push(parser.clone());
            elements.push(decoder.clone());
        }
        elements.push(converter.clone());
        if let Some((scale, _, _)) = &scale {
            elements.push(scale.clone());
        }
        if let Some(filter) = &filter {
            elements.push(filter.clone());
        }
        if let Some(crop) = &crop {
            elements.push(crop.clone());
        }
        elements.push(encoder.clone());
        elements.push(sink.clone());
        pipeline
            .add_many(elements.iter())
            .map_err(|error| format!("Cannot assemble screenshot pipeline: {error}"))?;
        gst::Element::link_many(elements.iter())
            .map_err(|error| format!("Cannot link screenshot pipeline: {error}"))?;
        let bus = pipeline
            .bus()
            .ok_or_else(|| "Screenshot pipeline has no bus".to_owned())?;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(|error| format!("Cannot start screenshot encoder: {error}"))?;

        let mut buffer = gst::Buffer::from_mut_slice(data);
        if let Some(mutable) = buffer.get_mut() {
            mutable.set_pts(timing.pts.unwrap_or(gst::ClockTime::ZERO));
            mutable.set_dts(timing.dts);
            mutable.set_duration(timing.duration.unwrap_or(gst::ClockTime::from_seconds(1)));
        }
        let flow: gst::FlowReturn = source.emit_by_name("push-buffer", &[&buffer]);
        flow.into_result()
            .map_err(|error| format!("Cannot push screenshot frame: {error}"))?;
        let flow: gst::FlowReturn = source.emit_by_name("end-of-stream", &[]);
        flow.into_result()
            .map_err(|error| format!("Cannot finish screenshot stream: {error}"))?;

        let deadline = Instant::now() + ENCODE_TIMEOUT;
        let message = loop {
            if is_cancelled(cancel) {
                return Err("Screenshot cancelled".to_owned());
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("Screenshot encoder timed out".to_owned());
            }
            let wait = remaining.min(CANCEL_POLL);
            if let Some(message) = bus.timed_pop_filtered(
                Some(gst::ClockTime::from_mseconds(
                    u64::try_from(wait.as_millis()).unwrap_or(u64::MAX).max(1),
                )),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            ) {
                break message;
            }
        };
        match message.view() {
            gst::MessageView::Eos(_) if memory => pull_app_sink_bytes(&sink).map(Some),
            gst::MessageView::Eos(_) => Ok(None),
            gst::MessageView::Error(error) => Err(format!(
                "Cannot encode PNG: {} ({:?})",
                error.error(),
                error.debug()
            )),
            _ => Err("Unexpected screenshot encoder message".into()),
        }
    })();
    let _ = pipeline.set_state(gst::State::Null);
    outcome
}

fn pull_app_sink_bytes(sink: &gst::Element) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    loop {
        let sample: Option<gst::Sample> = sink.emit_by_name("pull-sample", &[]);
        let Some(sample) = sample else {
            break;
        };
        let Some(buffer) = sample.buffer() else {
            continue;
        };
        let map = buffer
            .map_readable()
            .map_err(|error| format!("Cannot read encoded PNG buffer: {error}"))?;
        let chunk = map.as_slice();
        let new_len = bytes
            .len()
            .checked_add(chunk.len())
            .ok_or_else(|| "Encoded image is too large".to_owned())?;
        if new_len > MAX_ENCODED_IMAGE_BYTES {
            return Err(format!(
                "Encoded image exceeds {MAX_ENCODED_IMAGE_BYTES} bytes"
            ));
        }
        bytes
            .try_reserve(chunk.len())
            .map_err(|error| format!("Cannot allocate encoded image buffer: {error}"))?;
        bytes.extend_from_slice(chunk);
    }
    if bytes.is_empty() {
        Err("PNG encoder produced no image data".into())
    } else {
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture_format::FrameKind;
    use crate::frame_tap::{Frame, FrameGeneration};
    use gstreamer_video::VideoInfo;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    fn temp_directory(name: &str) -> PathBuf {
        let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "waykvmviewer-screenshot-{}-{id}-{name}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn system_nv12_frame(width: i32, height: i32, value: u8) -> Frame {
        let caps: gst::Caps = gst::Caps::builder("video/x-raw")
            .field("format", "NV12")
            .field("width", width)
            .field("height", height)
            .field("framerate", gst::Fraction::new(1, 1))
            .build();
        let info = VideoInfo::from_caps(&caps).unwrap();
        let mut data = vec![0; info.size()];
        let y_offset = info.offset()[0];
        let uv_offset = info.offset()[1];
        let y_stride = info.stride()[0] as usize;
        let uv_stride = info.stride()[1] as usize;
        for row in 0..height as usize {
            let start = y_offset + row * y_stride;
            data[start..start + width as usize].fill(value);
        }
        for row in 0..height as usize / 2 {
            let start = uv_offset + row * uv_stride;
            data[start..start + width as usize].fill(128);
        }
        Frame {
            buffer: gst::Buffer::from_mut_slice(data),
            caps,
            kind: FrameKind::Nv12System,
            generation: FrameGeneration::ZERO,
        }
    }

    fn system_nv12_frame_with_caps(
        caps_text: &str,
        width: i32,
        height: i32,
        luma: u8,
        u: u8,
        v: u8,
    ) -> Frame {
        let caps: gst::Caps = caps_text.parse().unwrap();
        let info = VideoInfo::from_caps(&caps).unwrap();
        let mut data = vec![0; info.size()];
        let y_offset = info.offset()[0];
        let uv_offset = info.offset()[1];
        let y_stride = info.stride()[0] as usize;
        let uv_stride = info.stride()[1] as usize;
        for row in 0..height as usize {
            let start = y_offset + row * y_stride;
            data[start..start + width as usize].fill(luma);
        }
        for row in 0..height as usize / 2 {
            let start = uv_offset + row * uv_stride;
            for column in 0..width as usize {
                data[start + column] = if column.is_multiple_of(2) { u } else { v };
            }
        }
        Frame {
            buffer: gst::Buffer::from_mut_slice(data),
            caps,
            kind: FrameKind::Nv12System,
            generation: FrameGeneration::ZERO,
        }
    }

    fn system_yuy2_frame(width: i32, height: i32) -> Frame {
        let caps: gst::Caps = gst::Caps::builder("video/x-raw")
            .field("format", "YUY2")
            .field("width", width)
            .field("height", height)
            .field("framerate", gst::Fraction::new(1, 1))
            .build();
        let info = VideoInfo::from_caps(&caps).unwrap();
        let mut data = vec![0; info.size()];
        let offset = info.offset()[0];
        let stride = info.stride()[0] as usize;
        for row in 0..height as usize {
            let row_start = offset + row * stride;
            for pair in 0..(width as usize / 2) {
                let start = row_start + pair * 4;
                data[start..start + 4].copy_from_slice(&[200, 128, 200, 128]);
            }
        }
        Frame {
            buffer: gst::Buffer::from_mut_slice(data),
            caps,
            kind: FrameKind::Yuy2System,
            generation: FrameGeneration::ZERO,
        }
    }

    fn make_jpeg_bytes(width: i32, height: i32) -> Vec<u8> {
        let id = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let output = std::env::temp_dir().join(format!(
            "waykvmviewer-jpeg-fixture-{}-{id}.jpg",
            std::process::id()
        ));
        let caps: gst::Caps = gst::Caps::builder("video/x-raw")
            .field("format", "RGB")
            .field("width", width)
            .field("height", height)
            .field("framerate", gst::Fraction::new(1, 1))
            .build();
        let pipeline = gst::Pipeline::new();
        let source = gst::ElementFactory::make("videotestsrc")
            .name("jpeg-test-source")
            .property("num-buffers", 1i32)
            .build()
            .unwrap();
        let filter = gst::ElementFactory::make("capsfilter")
            .name("jpeg-test-caps")
            .property("caps", &caps)
            .build()
            .unwrap();
        let encoder = gst::ElementFactory::make("jpegenc")
            .name("jpeg-test-encoder")
            .build()
            .unwrap();
        let sink = gst::ElementFactory::make("filesink")
            .name("jpeg-test-sink")
            .property("location", output.to_str().unwrap())
            .property("sync", false)
            .build()
            .unwrap();
        pipeline
            .add_many([&source, &filter, &encoder, &sink])
            .unwrap();
        gst::Element::link_many([&source, &filter, &encoder, &sink]).unwrap();
        let bus = pipeline.bus().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let message = bus
            .timed_pop_filtered(
                Some(gst::ClockTime::from_seconds(5)),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .unwrap();
        let failed = match message.view() {
            gst::MessageView::Error(error) => {
                Some(format!("{} ({:?})", error.error(), error.debug()))
            }
            _ => None,
        };
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(failed.is_none(), "JPEG fixture failed: {failed:?}");
        let bytes = fs::read(&output).unwrap();
        fs::remove_file(output).unwrap();
        bytes
    }

    fn png_dimensions(path: &Path) -> (u32, u32) {
        let bytes = fs::read(path).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        (
            u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
            u32::from_be_bytes(bytes[20..24].try_into().unwrap()),
        )
    }

    fn decode_png_rgb(path: &Path, width: usize, height: usize) -> Vec<u8> {
        let rgb_caps: gst::Caps = gst::Caps::builder("video/x-raw")
            .field("format", "RGB")
            .field("width", width as i32)
            .field("height", height as i32)
            .build();
        let output = path.with_extension("rgb");
        let pipeline = gst::Pipeline::new();
        let source = gst::ElementFactory::make("filesrc")
            .name("png-test-source")
            .property("location", path.to_str().unwrap())
            .build()
            .unwrap();
        let decoder = gst::ElementFactory::make("pngdec")
            .name("png-test-decoder")
            .build()
            .unwrap();
        let converter = gst::ElementFactory::make("videoconvert")
            .name("png-test-converter")
            .build()
            .unwrap();
        let filter = gst::ElementFactory::make("capsfilter")
            .name("png-test-rgb")
            .property("caps", &rgb_caps)
            .build()
            .unwrap();
        let sink = gst::ElementFactory::make("filesink")
            .name("png-test-sink")
            .property("location", output.to_str().unwrap())
            .property("sync", false)
            .build()
            .unwrap();
        pipeline
            .add_many([&source, &decoder, &converter, &filter, &sink])
            .unwrap();
        gst::Element::link_many([&source, &decoder, &converter, &filter, &sink]).unwrap();
        let bus = pipeline.bus().unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let message = bus
            .timed_pop_filtered(
                Some(gst::ClockTime::from_seconds(5)),
                &[gst::MessageType::Eos, gst::MessageType::Error],
            )
            .unwrap();
        let failed = match message.view() {
            gst::MessageView::Error(error) => {
                Some(format!("{} ({:?})", error.error(), error.debug()))
            }
            _ => None,
        };
        pipeline.set_state(gst::State::Null).unwrap();
        assert!(failed.is_none(), "PNG decode failed: {failed:?}");
        let bytes = fs::read(&output).unwrap();
        fs::remove_file(output).unwrap();
        let info = VideoInfo::from_caps(&rgb_caps).unwrap();
        let stride = info.stride()[0] as usize;
        let offset = info.offset()[0];
        let row_bytes = width * 3;
        let mut rgb = Vec::with_capacity(row_bytes * height);
        for row in 0..height {
            let start = offset + row * stride;
            rgb.extend_from_slice(&bytes[start..start + row_bytes]);
        }
        rgb
    }

    #[test]
    fn timestamp_formatting_uses_utc_calendar_fields() {
        assert_eq!(
            format_timestamp(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            "20231114_221320"
        );
    }

    #[test]
    fn screenshot_encodes_png_atomically_with_dimensions_and_no_temp_left() {
        gst::init().unwrap();
        let directory = temp_directory("encode");
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let path = save_screenshot(system_nv12_frame(16, 16, 32), &directory, None, now).unwrap();
        assert_eq!(
            path.file_name().unwrap(),
            "waykvmviewer_20231114_221320.png"
        );
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 16);
        assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 16);
        assert_eq!(
            fs::read_dir(&directory).unwrap().count(),
            1,
            "temporary file should be renamed away"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn screenshot_reuses_latest_frame_and_avoids_existing_names() {
        gst::init().unwrap();
        let directory = temp_directory("names");
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let first = save_screenshot(system_nv12_frame(16, 16, 32), &directory, None, now).unwrap();
        let second = save_screenshot(system_nv12_frame(16, 16, 32), &directory, None, now).unwrap();
        assert_eq!(
            first.file_name().unwrap(),
            "waykvmviewer_20231114_221320.png"
        );
        assert_eq!(
            second.file_name().unwrap(),
            "waykvmviewer_20231114_221320_1.png"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn screenshot_supports_system_yuy2_and_scaling() {
        gst::init().unwrap();
        let directory = temp_directory("yuy2");
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let path =
            save_screenshot(system_yuy2_frame(32, 18), &directory, Some((24, 18)), now).unwrap();
        assert_eq!(png_dimensions(&path), (24, 18));
        let rgb = decode_png_rgb(&path, 24, 18);
        assert_eq!(rgb.len(), 24 * 18 * 3);
        assert!(
            rgb.iter().all(|&channel| channel > 100),
            "decoded YUY2 screenshot contains near-black pixels"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn screenshot_supports_raw_mjpeg_and_scaling() {
        gst::init().unwrap();
        let directory = temp_directory("mjpeg");
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let jpeg = make_jpeg_bytes(32, 16);
        let caps: gst::Caps = "image/jpeg,width=32,height=16,framerate=1/1"
            .parse()
            .unwrap();
        let frame = Frame {
            buffer: gst::Buffer::from_mut_slice(jpeg),
            caps,
            kind: FrameKind::Jpeg,
            generation: FrameGeneration::ZERO,
        };
        let path = save_screenshot(frame, &directory, Some((24, 16)), now).unwrap();
        assert_eq!(png_dimensions(&path), (24, 16));
        let rgb = decode_png_rgb(&path, 24, 16);
        assert_eq!(rgb.len(), 24 * 16 * 3);
        assert!(
            rgb.iter().any(|&channel| channel > 100),
            "decoded MJPEG screenshot is blank"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn screenshot_scales_to_the_requested_output_dimensions() {
        gst::init().unwrap();
        let directory = temp_directory("scale");
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let path = save_screenshot(
            system_nv12_frame(32, 18, 32),
            &directory,
            Some((24, 18)),
            now,
        )
        .unwrap();
        let bytes = fs::read(&path).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 24);
        assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 18);

        let error = save_screenshot(
            system_nv12_frame(32, 18, 32),
            &directory,
            Some((0, 18)),
            now,
        )
        .unwrap_err();
        assert!(
            error.contains("Invalid screenshot output dimensions"),
            "{error}"
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn screenshot_encodes_unaligned_widths_without_black_pixels() {
        gst::init().unwrap();
        for (width, height) in [(18usize, 16usize), (1366, 768)] {
            let directory = temp_directory(&format!("stride-{width}"));
            let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            let path = save_screenshot(
                system_nv12_frame(width as i32, height as i32, 200),
                &directory,
                None,
                now,
            )
            .unwrap();
            assert_eq!(png_dimensions(&path), (width as u32, height as u32));
            let rgb = decode_png_rgb(&path, width, height);
            assert_eq!(rgb.len(), width * height * 3);
            assert!(
                rgb.iter().all(|&channel| channel > 100),
                "decoded {width}x{height} screenshot contains near-black pixels"
            );
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn screenshot_conversion_preserves_negotiated_colorimetry() {
        gst::init().unwrap();
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let mut decoded = Vec::new();
        for colorimetry in ["bt709", "bt601"] {
            let directory = temp_directory(&format!("color-{colorimetry}"));
            let frame = system_nv12_frame_with_caps(
                &format!(
                    "video/x-raw,format=NV12,width=18,height=16,framerate=1/1,\
                     colorimetry={colorimetry},chroma-site=mpeg2"
                ),
                18,
                16,
                120,
                64,
                192,
            );
            let path = save_screenshot(frame, &directory, None, now).unwrap();
            decoded.push(decode_png_rgb(&path, 18, 16));
            fs::remove_dir_all(directory).unwrap();
        }
        assert_ne!(decoded[0], decoded[1]);
    }

    #[test]
    fn concurrent_saves_publish_without_overwriting() {
        gst::init().unwrap();
        let directory = temp_directory("concurrent");
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let mut handles = Vec::new();
        for value in [32u8, 200u8] {
            let directory = directory.clone();
            let barrier = std::sync::Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                let frame = system_nv12_frame(16, 16, value);
                barrier.wait();
                save_screenshot(frame, &directory, None, now)
            }));
        }
        let mut paths = handles
            .into_iter()
            .map(|handle| handle.join().unwrap().unwrap())
            .collect::<Vec<_>>();
        paths.sort();
        assert_eq!(paths.len(), 2);
        assert_ne!(paths[0], paths[1]);
        for path in &paths {
            assert!(path.is_file());
        }
        assert_eq!(
            fs::read_dir(&directory)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".png"))
                .count(),
            2
        );
        assert!(
            fs::read_dir(&directory)
                .unwrap()
                .filter_map(|entry| entry.ok())
                .all(|entry| !entry.file_name().to_string_lossy().ends_with(".tmp"))
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn request_enables_the_tap_until_a_frame_arrives_then_clears_it() {
        gst::init().unwrap();
        let directory = temp_directory("on-demand");
        let tap = FrameTap::new();
        let publisher_tap = tap.clone();
        let publisher = thread::spawn(move || {
            while !publisher_tap.is_enabled() {
                thread::yield_now();
            }
            publisher_tap.publish(system_nv12_frame(16, 16, 32));
        });
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let request = ScreenshotRequest {
            directory: directory.clone(),
            output_dimensions: None,
            region: None,
        };
        let path = request_screenshot(&tap, &request, now, None).unwrap();
        publisher.join().unwrap();
        assert!(path.is_file());
        assert!(!tap.is_enabled());
        assert!(tap.latest().is_none());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn screenshot_scaling_preserves_normal_capture_frame_rates() {
        gst::init().unwrap();
        for framerate in ["30/1", "60/1"] {
            let directory = temp_directory("scaled-rate");
            let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            let frame = system_nv12_frame_with_caps(
                &format!("video/x-raw,format=NV12,width=32,height=18,framerate={framerate}"),
                32,
                18,
                200,
                128,
                128,
            );
            let path = save_screenshot(frame, &directory, Some((24, 18)), now).unwrap();
            assert_eq!(png_dimensions(&path), (24, 18));
            let rgb = decode_png_rgb(&path, 24, 18);
            assert_eq!(rgb.len(), 24 * 18 * 3);
            assert!(rgb.iter().any(|&channel| channel > 100));
            fs::remove_dir_all(directory).unwrap();
        }
    }

    #[test]
    fn dropping_consumer_cancels_pending_work_without_blocking() {
        gst::init().unwrap();
        let directory = temp_directory("cancel");
        let tap = FrameTap::new();
        let consumer = ScreenshotConsumer::start(tap, Arc::new(|| {})).unwrap();
        for _ in 0..REQUEST_CAPACITY {
            consumer
                .request(ScreenshotRequest {
                    directory: directory.clone(),
                    output_dimensions: None,
                    region: None,
                })
                .unwrap();
        }
        let started = Instant::now();
        drop(consumer);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "screenshot teardown blocked for {:?}",
            started.elapsed()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn screenshot_crops_region_after_aspect_scaling() {
        gst::init().unwrap();
        let directory = temp_directory("crop");
        let now = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let region = ScreenshotRegion {
            x: 2,
            y: 1,
            width: 12,
            height: 9,
        };
        let path = save_screenshot_with_cancel(
            system_nv12_frame(32, 18, 200),
            &directory,
            Some((24, 18)),
            Some(region),
            now,
            None,
        )
        .unwrap();
        assert_eq!(png_dimensions(&path), (12, 9));
        let rgb = decode_png_rgb(&path, 12, 9);
        assert_eq!(rgb.len(), 12 * 9 * 3);
        assert!(rgb.iter().any(|&channel| channel > 100));
        let error = save_screenshot_with_cancel(
            system_nv12_frame(32, 18, 200),
            &directory,
            Some((24, 18)),
            Some(ScreenshotRegion {
                x: 20,
                y: 1,
                width: 12,
                height: 9,
            }),
            now,
            None,
        )
        .unwrap_err();
        assert!(error.contains("outside 24x18"), "{error}");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn image_request_encodes_cropped_png_bytes() {
        gst::init().unwrap();
        let bytes = image_bytes(
            system_nv12_frame(32, 18, 200),
            Some((24, 18)),
            Some(ScreenshotRegion {
                x: 2,
                y: 1,
                width: 12,
                height: 9,
            }),
            None,
        )
        .unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        assert_eq!(u32::from_be_bytes(bytes[16..20].try_into().unwrap()), 12);
        assert_eq!(u32::from_be_bytes(bytes[20..24].try_into().unwrap()), 9);
    }

    #[test]
    fn temporary_screenshot_file_is_reserved_exclusively() {
        let directory = temp_directory("reserve");
        let victim = directory.join("victim");
        fs::write(&victim, b"keep").unwrap();
        let sequence = 42;
        let temporary = temporary_path(&directory, sequence);
        std::os::unix::fs::symlink(&victim, &temporary).unwrap();
        let error = reserve_temporary_file(&directory, sequence).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&victim).unwrap(), b"keep");
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn screenshot_reports_missing_frames() {
        let tap = FrameTap::new();
        assert!(tap.wait_latest(Duration::ZERO).is_none());
    }
}
