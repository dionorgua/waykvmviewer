//! Shared frame tap for scene consumers (screenshot, monitor, recorder).
//!
//! The probe only clones buffer refs. Mapping, copying, conversion, and encoding
//! belong to consumer threads.

use crate::capture_format::{FrameKind, FrameStorage};
use crossbeam_channel::{RecvError, RecvTimeoutError, TryRecvError};
use gstreamer::{self as gst, prelude::*};
use gstreamer_video::{
    VideoChromaSite, VideoColorimetry, VideoFormat, VideoFrame, VideoInfo, VideoInfoDmaDrm,
    prelude::*,
};
use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

/// Monotonic stream generation used to reject stale frames after resets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct FrameGeneration(u64);

impl FrameGeneration {
    pub const ZERO: Self = Self(0);

    pub const fn value(self) -> u64 {
        self.0
    }
}

/// One tapped frame: a cheap buffer ref plus the metadata consumers need.
#[derive(Debug)]
pub struct Frame {
    pub buffer: gst::Buffer,
    pub caps: gst::Caps,
    pub kind: FrameKind,
    /// Generation assigned by the tap when this frame was published.
    pub generation: FrameGeneration,
}

impl Clone for Frame {
    fn clone(&self) -> Self {
        Self {
            buffer: self.buffer.clone(),
            caps: self.caps.clone(),
            kind: self.kind,
            generation: self.generation,
        }
    }
}

struct SubscriberQueue {
    capacity: usize,
    dropped: AtomicU64,
    inner: Mutex<SubscriberQueueState>,
    ready: Condvar,
}

#[derive(Default)]
struct SubscriberQueueState {
    frames: VecDeque<Frame>,
    closed: bool,
}

impl SubscriberQueue {
    fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            dropped: AtomicU64::new(0),
            inner: Mutex::new(SubscriberQueueState::default()),
            ready: Condvar::new(),
        }
    }

    fn try_push(&self, frame: Frame) -> bool {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.closed {
            return false;
        }
        if state.frames.len() >= self.capacity {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        state.frames.push_back(frame);
        self.ready.notify_one();
        true
    }

    fn clear(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .frames
            .clear();
    }

    fn close(&self) {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .closed = true;
        self.ready.notify_all();
    }

    fn recv(&self) -> Result<Frame, RecvError> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(frame) = state.frames.pop_front() {
                return Ok(frame);
            }
            if state.closed {
                return Err(RecvError);
            }
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn recv_timeout(&self, timeout: Duration) -> Result<Frame, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(frame) = state.frames.pop_front() {
                return Ok(frame);
            }
            if state.closed {
                return Err(RecvTimeoutError::Disconnected);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(RecvTimeoutError::Timeout);
            }
            let (guard, result) = self
                .ready
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
            if result.timed_out() && state.frames.is_empty() && !state.closed {
                return Err(RecvTimeoutError::Timeout);
            }
        }
    }

    fn try_recv(&self) -> Result<Frame, TryRecvError> {
        let mut state = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(frame) = state.frames.pop_front() {
            Ok(frame)
        } else if state.closed {
            Err(TryRecvError::Disconnected)
        } else {
            Err(TryRecvError::Empty)
        }
    }
}

struct Subscriber {
    id: u64,
    queue: Arc<SubscriberQueue>,
}

/// Independent bounded queue subscription for every-frame consumers.
pub struct FrameSubscription {
    shared: Arc<TapShared>,
    id: u64,
    queue: Arc<SubscriberQueue>,
}

impl FrameSubscription {
    pub fn recv(&self) -> Result<Frame, RecvError> {
        self.queue.recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<Frame, RecvTimeoutError> {
        self.queue.recv_timeout(timeout)
    }

    pub fn try_recv(&self) -> Result<Frame, TryRecvError> {
        self.queue.try_recv()
    }

    /// Frames dropped because this subscription's queue was full.
    pub fn dropped(&self) -> u64 {
        self.queue.dropped.load(Ordering::Relaxed)
    }

    pub fn generation(&self) -> FrameGeneration {
        self.shared.generation()
    }
}

impl Drop for FrameSubscription {
    fn drop(&mut self) {
        {
            let mut state = self
                .shared
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state
                .subscribers
                .retain(|subscriber| subscriber.id != self.id);
        }
        self.queue.close();
        release_enabled(&self.shared);
    }
}

#[derive(Default)]
struct TapState {
    generation: FrameGeneration,
    latest: Option<Frame>,
    subscribers: Vec<Subscriber>,
    next_subscriber_id: u64,
}

#[derive(Default)]
struct TapShared {
    enabled_scopes: AtomicUsize,
    published: AtomicU64,
    overwritten: AtomicU64,
    dropped: AtomicU64,
    state: Mutex<TapState>,
    latest_ready: Condvar,
}

impl TapShared {
    fn lock_state(&self) -> std::sync::MutexGuard<'_, TapState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn is_enabled(&self) -> bool {
        self.enabled_scopes.load(Ordering::Acquire) > 0
    }

    fn generation(&self) -> FrameGeneration {
        self.lock_state().generation
    }
}

/// Counters for detecting a consumer that cannot keep pace with the producer.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameTapStats {
    pub published: u64,
    /// Frames replaced in the latest slot before a consumer took them.
    pub overwritten: u64,
    /// Frames dropped across bounded subscriber queues.
    pub dropped: u64,
}

/// Keeps the tap enabled until dropped. Consumers must hold a scope while
/// observing frames so one consumer cannot disable the tap under another.
pub struct FrameTapGuard {
    shared: Arc<TapShared>,
}

impl Drop for FrameTapGuard {
    fn drop(&mut self) {
        release_enabled(&self.shared);
    }
}

fn release_enabled(shared: &TapShared) {
    let previous = shared.enabled_scopes.fetch_sub(1, Ordering::AcqRel);
    if previous == 1 {
        shared.lock_state().latest = None;
    }
}

/// Latest-frame handle shared between the pad probe and consumer threads.
#[derive(Clone)]
pub struct FrameTap {
    shared: Arc<TapShared>,
}

impl Default for FrameTap {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameTap {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(TapShared::default()),
        }
    }

    /// Enable the tap until the returned guard is dropped.
    pub fn enable_scope(&self) -> FrameTapGuard {
        self.shared.enabled_scopes.fetch_add(1, Ordering::AcqRel);
        FrameTapGuard {
            shared: Arc::clone(&self.shared),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.shared.is_enabled()
    }

    pub fn generation(&self) -> FrameGeneration {
        self.shared.generation()
    }

    pub fn clear(&self) {
        self.shared.lock_state().latest = None;
    }

    /// Latest frame, cloned for observation consumers (screenshot/monitor).
    pub fn latest(&self) -> Option<Frame> {
        self.shared.lock_state().latest.clone()
    }

    /// Take the latest frame without keeping a copy in the slot.
    pub fn take_latest(&self) -> Option<Frame> {
        self.shared.lock_state().latest.take()
    }

    /// Wait up to `timeout` for the current-generation latest frame.
    pub fn wait_latest(&self, timeout: Duration) -> Option<Frame> {
        let deadline = Instant::now() + timeout;
        let mut state = self.shared.lock_state();
        loop {
            if let Some(frame) = state.latest.as_ref() {
                if frame.generation == state.generation {
                    return Some(frame.clone());
                }
                state.latest = None;
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let (guard, result) = self
                .shared
                .latest_ready
                .wait_timeout(state, deadline.saturating_duration_since(now))
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = guard;
            if result.timed_out() && state.latest.is_none() {
                return None;
            }
        }
    }

    /// Subscribe to every published frame through an independent bounded queue.
    ///
    /// A live subscription keeps the tap enabled while it exists. The latest
    /// slot still updates for observation consumers.
    pub fn subscribe(&self, capacity: usize) -> FrameSubscription {
        let queue = Arc::new(SubscriberQueue::new(capacity));
        let id = {
            let mut state = self.shared.lock_state();
            let id = state.next_subscriber_id;
            state.next_subscriber_id = id.wrapping_add(1);
            state.subscribers.push(Subscriber {
                id,
                queue: Arc::clone(&queue),
            });
            self.shared.enabled_scopes.fetch_add(1, Ordering::AcqRel);
            id
        };
        FrameSubscription {
            shared: Arc::clone(&self.shared),
            id,
            queue,
        }
    }

    pub fn stats(&self) -> FrameTapStats {
        FrameTapStats {
            published: self.shared.published.load(Ordering::Relaxed),
            overwritten: self.shared.overwritten.load(Ordering::Relaxed),
            dropped: self.shared.dropped.load(Ordering::Relaxed),
        }
    }

    /// Advance the stream generation and discard all queued/latest frames.
    pub(crate) fn advance_generation(&self) -> FrameGeneration {
        let mut state = self.shared.lock_state();
        let next = state.generation.0.wrapping_add(1);
        let next = if next == 0 { 1 } else { next };
        state.generation = FrameGeneration(next);
        state.latest = None;
        for subscriber in &state.subscribers {
            subscriber.queue.clear();
        }
        self.shared.latest_ready.notify_all();
        state.generation
    }

    pub(crate) fn publish(&self, mut frame: Frame) {
        if !self.shared.is_enabled() {
            return;
        }
        let mut state = self.shared.lock_state();
        if !self.shared.is_enabled() {
            return;
        }
        frame.generation = state.generation;
        self.shared.published.fetch_add(1, Ordering::Relaxed);
        for subscriber in &state.subscribers {
            if !subscriber.queue.try_push(frame.clone()) {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        let previous = state.latest.replace(frame);
        self.shared.latest_ready.notify_all();
        if previous.is_some() {
            self.shared.overwritten.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn caps_shape(
    caps: &gst::CapsRef,
) -> (
    Option<FrameKind>,
    Option<i32>,
    Option<i32>,
    Option<gst::Fraction>,
) {
    let mode = caps.structure(0);
    (
        FrameKind::from_caps(caps),
        mode.and_then(|mode| mode.get::<i32>("width").ok()),
        mode.and_then(|mode| mode.get::<i32>("height").ok()),
        mode.and_then(|mode| mode.get::<gst::Fraction>("framerate").ok()),
    )
}

#[derive(Clone)]
struct ProbeCaps {
    kind: FrameKind,
    caps: gst::Caps,
}

/// Install the frame tap on the good-frame capture pad.
pub(crate) fn install_probe(
    pad: &gst::Pad,
    tap: &FrameTap,
    kind: FrameKind,
    caps: gst::Caps,
) -> io::Result<()> {
    let tap = tap.clone();
    let current = Arc::new(Mutex::new(ProbeCaps { kind, caps }));
    let probe_current = Arc::clone(&current);
    pad.add_probe(
        gst::PadProbeType::BUFFER
            | gst::PadProbeType::BUFFER_LIST
            | gst::PadProbeType::EVENT_DOWNSTREAM,
        move |_, info| {
            if let Some(event) = info.event() {
                if let gst::EventView::Caps(event) = event.view() {
                    let caps = event.caps();
                    if caps.is_fixed() {
                        let next_kind = FrameKind::from_caps(caps);
                        let next_shape = caps_shape(caps);
                        let stream_changed = {
                            let mut current = probe_current
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            let previous_shape = caps_shape(&current.caps);
                            let kind_changed = next_kind.is_some_and(|kind| kind != current.kind);
                            let changed = kind_changed || previous_shape != next_shape;
                            if let Some(kind) = next_kind {
                                current.kind = kind;
                                current.caps = caps.to_owned();
                            }
                            changed
                        };
                        if stream_changed {
                            tap.advance_generation();
                        }
                    }
                }
                return gst::PadProbeReturn::Ok;
            }
            if !tap.is_enabled() {
                return gst::PadProbeReturn::Ok;
            }
            let (kind, caps) = {
                let current = probe_current
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (current.kind, current.caps.clone())
            };
            if let Some(buffer) = info.buffer() {
                tap.publish(Frame {
                    buffer: buffer.clone(),
                    caps,
                    kind,
                    generation: FrameGeneration::ZERO,
                });
            } else if let Some(list) = info.buffer_list() {
                for buffer in list.iter() {
                    tap.publish(Frame {
                        buffer: buffer.to_owned(),
                        caps: caps.clone(),
                        kind,
                        generation: FrameGeneration::ZERO,
                    });
                }
            }
            gst::PadProbeReturn::Ok
        },
    )
    .ok_or_else(|| io::Error::other("Cannot install frame tap probe"))?;
    Ok(())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct FrameTiming {
    pub pts: Option<gst::ClockTime>,
    pub dts: Option<gst::ClockTime>,
    pub duration: Option<gst::ClockTime>,
}

pub(crate) struct CopiedFrame {
    pub width: usize,
    pub height: usize,
    pub caps: gst::Caps,
    pub timing: FrameTiming,
}

fn output_video_info(
    source_caps: &gst::Caps,
    source_info: &VideoInfo,
    format: VideoFormat,
) -> Result<VideoInfo, String> {
    let mode = source_caps
        .structure(0)
        .ok_or_else(|| "frame caps have no structure".to_owned())?;
    let colorimetry = if mode.has_field("colorimetry") {
        let value = mode
            .get::<&str>("colorimetry")
            .map_err(|error| error.to_string())?;
        Some(
            value
                .parse::<VideoColorimetry>()
                .map_err(|error| format!("invalid frame colorimetry {value:?}: {error}"))?,
        )
    } else {
        None
    };
    let chroma_site = if mode.has_field("chroma-site") {
        let value = mode
            .get::<&str>("chroma-site")
            .map_err(|error| error.to_string())?;
        Some(
            value
                .parse::<VideoChromaSite>()
                .map_err(|error| format!("invalid frame chroma-site {value:?}: {error}"))?,
        )
    } else {
        None
    };
    VideoInfo::builder(format, source_info.width(), source_info.height())
        .fps(source_info.fps())
        .par(source_info.par())
        .colorimetry_if_some(colorimetry.as_ref())
        .chroma_site_if_some(chroma_site)
        .build()
        .map_err(|error| error.to_string())
}

fn copy_jpeg(
    buffer: gst::Buffer,
    caps: gst::Caps,
    out: &mut Vec<u8>,
    timing: FrameTiming,
) -> Result<CopiedFrame, String> {
    let mode = caps
        .structure(0)
        .ok_or_else(|| "JPEG frame caps have no structure".to_owned())?;
    let width =
        mode.get::<i32>("width")
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| "JPEG frame caps have no positive width".to_owned())? as usize;
    let height =
        mode.get::<i32>("height")
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| "JPEG frame caps have no positive height".to_owned())? as usize;
    let mapped = buffer
        .map_readable()
        .map_err(|error| format!("JPEG frame map failed: {error}"))?;
    out.clear();
    out.extend_from_slice(&mapped);
    drop(mapped);
    Ok(CopiedFrame {
        width,
        height,
        caps,
        timing,
    })
}

fn copy_pixel_frame(
    buffer: gst::Buffer,
    caps: gst::Caps,
    kind: FrameKind,
    out: &mut Vec<u8>,
    timing: FrameTiming,
) -> Result<CopiedFrame, String> {
    let info = match kind {
        FrameKind::Nv12DmaBuf | FrameKind::Yuy2DmaBuf => VideoInfoDmaDrm::from_caps(&caps)
            .map_err(|error| error.to_string())?
            .to_video_info()
            .map_err(|error| error.to_string())?,
        FrameKind::Nv12System | FrameKind::Yuy2System => {
            VideoInfo::from_caps(&caps).map_err(|error| error.to_string())?
        }
        FrameKind::Jpeg => return Err("JPEG frame passed to pixel copy".into()),
    };
    let width = info.width() as usize;
    let height = info.height() as usize;
    let storage = kind.storage();
    let (target_format, plane_layout) = match storage {
        FrameStorage::Nv12Planes => {
            if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
                return Err(format!("invalid NV12 dimensions {width}x{height}"));
            }
            (
                VideoFormat::Nv12,
                vec![(height, width), (height / 2, width)],
            )
        }
        FrameStorage::Yuy2Pack => {
            if width == 0 || height == 0 || !width.is_multiple_of(2) {
                return Err(format!("invalid YUY2 dimensions {width}x{height}"));
            }
            let row_bytes = width
                .checked_mul(2)
                .ok_or("invalid YUY2 row width".to_owned())?;
            (VideoFormat::Yuy2, vec![(height, row_bytes)])
        }
        FrameStorage::Jpeg => return Err("JPEG frame passed to pixel copy".into()),
    };
    let output_info = output_video_info(&caps, &info, target_format)?;
    let output_caps = output_info.to_caps().map_err(|error| error.to_string())?;
    let output_offsets = output_info.offset();
    let output_strides = output_info.stride();
    let required = output_info.size();
    if out.len() != required {
        out.resize(required, 0);
    }

    let frame =
        VideoFrame::from_buffer_readable(buffer, &info).map_err(|_| "video frame map failed")?;
    let source_strides = frame.plane_stride();
    for (plane, (rows, row_bytes)) in plane_layout.iter().enumerate() {
        let source = frame
            .plane_data(plane as u32)
            .map_err(|error| error.to_string())?;
        let source_stride = *source_strides
            .get(plane)
            .ok_or("source plane stride missing")?;
        let source_stride = usize::try_from(source_stride).map_err(|_| "invalid source stride")?;
        let output_offset = *output_offsets
            .get(plane)
            .ok_or("output plane offset missing")?;
        let output_stride = *output_strides
            .get(plane)
            .ok_or("output plane stride missing")?;
        let output_stride =
            usize::try_from(output_stride).map_err(|_| "invalid output plane stride")?;
        for row in 0..*rows {
            let start = row * source_stride;
            let src = source
                .get(start..start + row_bytes)
                .ok_or("source plane too short")?;
            let dst = output_offset + row * output_stride;
            let dst = out
                .get_mut(dst..dst + row_bytes)
                .ok_or("output plane too short")?;
            dst.copy_from_slice(src);
        }
    }
    Ok(CopiedFrame {
        width,
        height,
        caps: output_caps,
        timing,
    })
}

pub(crate) fn copy_frame(frame: Frame, out: &mut Vec<u8>) -> Result<CopiedFrame, String> {
    let Frame {
        buffer, caps, kind, ..
    } = frame;
    let timing = FrameTiming {
        pts: buffer.pts(),
        dts: buffer.dts(),
        duration: buffer.duration(),
    };
    match kind.storage() {
        FrameStorage::Jpeg => copy_jpeg(buffer, caps, out, timing),
        FrameStorage::Nv12Planes | FrameStorage::Yuy2Pack => {
            copy_pixel_frame(buffer, caps, kind, out, timing)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(text: &str) -> gst::Caps {
        gst::init().unwrap();
        text.parse().unwrap()
    }

    fn with_timing(mut frame: Frame, timing: FrameTiming) -> Frame {
        if let Some(buffer) = frame.buffer.get_mut() {
            buffer.set_pts(timing.pts);
            buffer.set_dts(timing.dts);
            buffer.set_duration(timing.duration);
        }
        frame
    }

    fn timing() -> FrameTiming {
        FrameTiming {
            pts: Some(gst::ClockTime::from_mseconds(1000)),
            dts: Some(gst::ClockTime::from_mseconds(900)),
            duration: Some(gst::ClockTime::from_mseconds(16)),
        }
    }

    fn system_yuy2_frame(caps_text: &str, value: u8) -> Frame {
        let caps = caps(caps_text);
        let info = VideoInfo::from_caps(&caps).unwrap();
        let mut data = vec![0; info.size()];
        let offset = info.offset()[0];
        let stride = info.stride()[0] as usize;
        let width = info.width() as usize;
        let height = info.height() as usize;
        for row in 0..height {
            let start = offset + row * stride;
            data[start..start + width * 2].fill(value);
        }
        Frame {
            buffer: gst::Buffer::from_mut_slice(data),
            caps,
            kind: FrameKind::Yuy2System,
            generation: FrameGeneration::ZERO,
        }
    }

    fn system_nv12_frame(caps_text: &str, value: u8) -> Frame {
        let caps = caps(caps_text);
        let info = VideoInfo::from_caps(&caps).unwrap();
        let mut data = vec![0; info.size()];
        let y_offset = info.offset()[0];
        let uv_offset = info.offset()[1];
        let y_stride = info.stride()[0] as usize;
        let uv_stride = info.stride()[1] as usize;
        let width = info.width() as usize;
        let height = info.height() as usize;
        for row in 0..height {
            let start = y_offset + row * y_stride;
            data[start..start + width].fill(value);
        }
        for row in 0..height / 2 {
            let start = uv_offset + row * uv_stride;
            data[start..start + width].fill(128);
        }
        Frame {
            buffer: gst::Buffer::from_mut_slice(data),
            caps,
            kind: FrameKind::Nv12System,
            generation: FrameGeneration::ZERO,
        }
    }

    #[test]
    fn copy_frame_preserves_nv12_color_metadata_and_uses_aligned_output_layout() {
        let frame = with_timing(
            system_nv12_frame(
                "video/x-raw,format=NV12,width=18,height=16,framerate=30/1,\
                 colorimetry=bt709,chroma-site=mpeg2",
                128,
            ),
            timing(),
        );
        let mut out = Vec::new();
        let copied = copy_frame(frame, &mut out).unwrap();
        assert_eq!((copied.width, copied.height), (18, 16));
        assert_eq!(copied.timing, timing());
        let mode = copied.caps.structure(0).unwrap();
        assert_eq!(mode.get::<&str>("format"), Ok("NV12"));
        assert_eq!(mode.get::<&str>("colorimetry"), Ok("bt709"));
        assert_eq!(mode.get::<&str>("chroma-site"), Ok("mpeg2"));
        let output_info = VideoInfo::from_caps(&copied.caps).unwrap();
        assert_eq!(out.len(), output_info.size());
        assert!(out.len() > 18 * 16 * 3 / 2);
    }

    #[test]
    fn copy_frame_supports_system_yuy2_and_preserves_timing() {
        let frame = with_timing(
            system_yuy2_frame(
                "video/x-raw,format=YUY2,width=18,height=16,framerate=30/1,\
                 colorimetry=bt709,chroma-site=mpeg2",
                77,
            ),
            timing(),
        );
        let mut out = Vec::new();
        let copied = copy_frame(frame, &mut out).unwrap();
        assert_eq!((copied.width, copied.height), (18, 16));
        assert_eq!(copied.timing, timing());
        let mode = copied.caps.structure(0).unwrap();
        assert_eq!(mode.get::<&str>("format"), Ok("YUY2"));
        assert_eq!(mode.get::<&str>("colorimetry"), Ok("bt709"));
        assert_eq!(mode.get::<&str>("chroma-site"), Ok("mpeg2"));
        let output_info = VideoInfo::from_caps(&copied.caps).unwrap();
        assert_eq!(out.len(), output_info.size());
        assert_eq!(out[0], 77);
        assert_eq!(out[17], 77);
    }

    #[test]
    fn copy_frame_preserves_raw_jpeg_bytes_caps_and_timing() {
        let caps = caps("image/jpeg,width=18,height=16,framerate=30/1");
        let bytes = b"raw-jpeg-frame-bytes".to_vec();
        let buffer = gst::Buffer::from_mut_slice(bytes.clone());
        let frame = with_timing(
            Frame {
                buffer,
                caps,
                kind: FrameKind::Jpeg,
                generation: FrameGeneration::ZERO,
            },
            timing(),
        );
        let mut out = Vec::new();
        let copied = copy_frame(frame, &mut out).unwrap();
        assert_eq!((copied.width, copied.height), (18, 16));
        assert_eq!(copied.timing, timing());
        assert_eq!(copied.caps.structure(0).unwrap().name(), "image/jpeg");
        assert_eq!(out, bytes);
    }

    #[test]
    fn dma_yuyv_caps_map_to_video_info() {
        gst::init().unwrap();
        let caps: gst::Caps = "video/x-raw(memory:DMABuf),format=DMA_DRM,\
             drm-format=YUYV,width=18,height=16,framerate=30/1"
            .parse()
            .unwrap();
        let info = VideoInfoDmaDrm::from_caps(&caps)
            .unwrap()
            .to_video_info()
            .unwrap();
        assert_eq!(info.format(), VideoFormat::Yuy2);
        assert_eq!((info.width(), info.height()), (18, 16));
    }

    #[test]
    fn probe_uses_negotiated_caps_instead_of_requested_caps() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let source = gst::ElementFactory::make("videotestsrc")
            .name("tap-test-source")
            .property("num-buffers", 1i32)
            .build()
            .unwrap();
        let negotiated: gst::Caps = "video/x-raw,format=NV12,width=18,height=16,\
             framerate=30/1,colorimetry=bt709,chroma-site=mpeg2"
            .parse()
            .unwrap();
        let requested: gst::Caps = "video/x-raw,format=NV12,width=18,height=16,\
             framerate=30/1"
            .parse()
            .unwrap();
        let filter = gst::ElementFactory::make("capsfilter")
            .name("tap-test-filter")
            .property("caps", &negotiated)
            .build()
            .unwrap();
        let identity = gst::ElementFactory::make("identity")
            .name("capture-integrity")
            .build()
            .unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .name("tap-test-sink")
            .property("sync", false)
            .build()
            .unwrap();
        pipeline
            .add_many([&source, &filter, &identity, &sink])
            .unwrap();
        gst::Element::link_many([&source, &filter, &identity, &sink]).unwrap();
        let pad = identity.static_pad("src").unwrap();
        let tap = FrameTap::new();
        let _enabled = tap.enable_scope();
        install_probe(&pad, &tap, FrameKind::Nv12System, requested).unwrap();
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
        assert!(failed.is_none(), "tap test pipeline failed: {failed:?}");
        let frame = tap.latest().expect("frame was published");
        let mode = frame.caps.structure(0).unwrap();
        assert_eq!(mode.get::<&str>("colorimetry"), Ok("bt709"));
        assert_eq!(mode.get::<&str>("chroma-site"), Ok("mpeg2"));
    }

    #[test]
    fn probe_publishes_every_buffer_in_a_buffer_list() {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let caps: gst::Caps = "video/x-raw,format=NV12,width=16,height=16,framerate=30/1"
            .parse()
            .unwrap();
        let source = gst::ElementFactory::make("appsrc")
            .name("tap-list-source")
            .property("caps", &caps)
            .property("format", gst::Format::Time)
            .property("is-live", false)
            .property("block", true)
            .build()
            .unwrap();
        let identity = gst::ElementFactory::make("identity")
            .name("capture-integrity")
            .build()
            .unwrap();
        let sink = gst::ElementFactory::make("fakesink")
            .name("tap-list-sink")
            .property("sync", false)
            .build()
            .unwrap();
        pipeline.add_many([&source, &identity, &sink]).unwrap();
        gst::Element::link_many([&source, &identity, &sink]).unwrap();
        let pad = identity.static_pad("src").unwrap();
        let tap = FrameTap::new();
        let subscription = tap.subscribe(4);
        install_probe(&pad, &tap, FrameKind::Nv12System, caps).unwrap();
        pipeline.set_state(gst::State::Playing).unwrap();
        let list = gst::BufferList::from_iter([
            gst::Buffer::from_mut_slice(vec![0u8; 16 * 16 * 3 / 2]),
            gst::Buffer::from_mut_slice(vec![0u8; 16 * 16 * 3 / 2]),
        ]);
        let flow: gst::FlowReturn = source.emit_by_name("push-buffer-list", &[&list]);
        assert_eq!(flow, gst::FlowReturn::Ok);
        let flow: gst::FlowReturn = source.emit_by_name("end-of-stream", &[]);
        assert_eq!(flow, gst::FlowReturn::Ok);
        let first = subscription.recv_timeout(Duration::from_secs(5)).unwrap();
        let second = subscription.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(first.kind, FrameKind::Nv12System);
        assert_eq!(second.kind, FrameKind::Nv12System);
        assert_eq!(first.generation, second.generation);
        pipeline.set_state(gst::State::Null).unwrap();
    }

    #[test]
    fn tap_latest_publish_take_and_disable_clear() {
        let tap = FrameTap::new();
        let caps = caps("video/x-raw,format=NV12,width=16,height=16");
        let frame = || Frame {
            buffer: gst::Buffer::new(),
            caps: caps.clone(),
            kind: FrameKind::Nv12System,
            generation: FrameGeneration::ZERO,
        };

        let guard = tap.enable_scope();
        assert!(tap.is_enabled());
        tap.publish(frame());
        assert_eq!(tap.stats().published, 1);
        assert_eq!(tap.stats().overwritten, 0);
        assert_eq!(tap.latest().unwrap().kind, FrameKind::Nv12System);
        assert!(tap.take_latest().is_some());
        assert!(tap.take_latest().is_none());

        tap.publish(frame());
        tap.publish(frame());
        assert_eq!(tap.stats().published, 3);
        assert_eq!(tap.stats().overwritten, 1);
        assert!(tap.latest().is_some());
        drop(guard);
        assert!(tap.latest().is_none());
        assert!(!tap.is_enabled());
        tap.publish(frame());
        assert_eq!(tap.stats().published, 3);
    }

    #[test]
    fn queue_subscription_receives_frames_and_counts_full_queue_drops() {
        let tap = FrameTap::new();
        let receiver = tap.subscribe(1);
        let caps = caps("video/x-raw,format=NV12,width=16,height=16");
        let frame = || Frame {
            buffer: gst::Buffer::new(),
            caps: caps.clone(),
            kind: FrameKind::Nv12System,
            generation: FrameGeneration::ZERO,
        };

        assert!(tap.is_enabled());
        tap.publish(frame());
        let received = receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .unwrap();
        assert_eq!(received.kind, FrameKind::Nv12System);
        assert_eq!(received.generation, tap.generation());
        tap.publish(frame());
        tap.publish(frame());
        let stats = tap.stats();
        assert_eq!(stats.published, 3);
        assert_eq!(stats.dropped, 1);
        assert_eq!(receiver.dropped(), 1);
        assert_eq!(stats.overwritten, 2);
        assert!(tap.latest().is_some());

        drop(receiver);
        assert!(!tap.is_enabled());
        tap.publish(frame());
        assert_eq!(tap.stats().published, 3);
        assert!(tap.latest().is_none());
    }

    #[test]
    fn multiple_subscribers_have_independent_queues_and_drop_counters() {
        let tap = FrameTap::new();
        let slow = tap.subscribe(1);
        let fast = tap.subscribe(2);
        let caps = caps("video/x-raw,format=NV12,width=16,height=16");
        let frame = || Frame {
            buffer: gst::Buffer::new(),
            caps: caps.clone(),
            kind: FrameKind::Nv12System,
            generation: FrameGeneration::ZERO,
        };

        tap.publish(frame());
        tap.publish(frame());
        assert_eq!(slow.dropped(), 1);
        assert_eq!(fast.dropped(), 0);
        assert_eq!(tap.stats().dropped, 1);
        assert_eq!(slow.recv().unwrap().kind, FrameKind::Nv12System);
        assert_eq!(slow.try_recv().unwrap_err(), TryRecvError::Empty);
        assert_eq!(fast.recv().unwrap().kind, FrameKind::Nv12System);
        assert_eq!(fast.recv().unwrap().kind, FrameKind::Nv12System);
        assert_eq!(fast.try_recv().unwrap_err(), TryRecvError::Empty);
    }

    #[test]
    fn enable_scopes_keep_the_tap_enabled_until_every_consumer_drops() {
        let tap = FrameTap::new();
        assert!(!tap.is_enabled());
        let subscription = tap.subscribe(1);
        let guard = tap.enable_scope();
        drop(guard);
        assert!(tap.is_enabled());
        drop(subscription);
        assert!(!tap.is_enabled());
    }

    #[test]
    fn generation_advance_clears_queued_and_latest_frames() {
        let tap = FrameTap::new();
        let subscription = tap.subscribe(2);
        let caps = caps("video/x-raw,format=NV12,width=16,height=16");
        let frame = || Frame {
            buffer: gst::Buffer::new(),
            caps: caps.clone(),
            kind: FrameKind::Nv12System,
            generation: FrameGeneration::ZERO,
        };

        let first = tap.generation();
        tap.publish(frame());
        assert_eq!(
            subscription
                .recv_timeout(Duration::from_secs(1))
                .unwrap()
                .generation,
            first
        );
        tap.publish(frame());
        assert!(tap.latest().is_some());

        let next = tap.advance_generation();
        assert_ne!(first, next);
        assert!(tap.latest().is_none());
        assert_eq!(subscription.try_recv().unwrap_err(), TryRecvError::Empty);

        tap.publish(frame());
        let received = subscription.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(received.generation, next);
        assert_eq!(tap.generation(), next);
    }
}
