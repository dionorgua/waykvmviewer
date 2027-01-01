use crate::{
    CaptureConfig, CaptureFormat, LOG_TARGET, PipelineRecipe, PlaybackFailure, Rectangle, ViewCrop,
    capture_format::FrameKind,
    frame_tap::{FrameTap, install_probe},
    interop,
    target::Target,
    worker::Backend,
};
use crossbeam_channel::{Receiver, RecvTimeoutError, bounded};
use gstreamer::{self as gst, prelude::*};
use gstreamer_video::{VideoCropMeta, VideoMeta, VideoOverlay, prelude::*};
use std::{
    io,
    mem::ManuallyDrop,
    sync::{Arc, Mutex, Once},
    time::Duration,
};

const CROP_REFRESH_TIMEOUT: Duration = Duration::from_secs(2);

/// First waylandsink plugin release that retains source video info across
/// later layout updates instead of dereferencing a cleared pointer.
const CROP_REFRESH_FIX_VERSION: (u32, u32, u32) = (1, 29, 2);

fn version_requires_crop_refresh(major: u32, minor: u32, micro: u32) -> bool {
    (major, minor, micro) < CROP_REFRESH_FIX_VERSION
}

fn parse_plugin_version(version: &str) -> Option<(u32, u32, u32)> {
    let version = version.strip_prefix('v').unwrap_or(version);
    let numeric_end = version
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(version.len());
    let prefix = version[..numeric_end].trim_end_matches('.');
    let mut parts = prefix.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let micro = parts.next().map_or(Some(0), |part| part.parse().ok())?;
    if parts.any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit())) {
        return None;
    }
    if version[..numeric_end].split('.').any(str::is_empty) {
        return None;
    }
    Some((major, minor, micro))
}

fn sink_plugin_version(sink: &gst::Element) -> Option<(u32, u32, u32)> {
    let factory = sink.factory()?;
    let plugin = factory.plugin()?;
    parse_plugin_version(&plugin.version())
}

pub(crate) struct Output {
    resources: Option<Resources>,
}

// Rust drops fields in declaration order: release both sink references before
// the target and the connection on which the native objects were created.
struct Resources {
    pipeline: gst::Pipeline,
    sink: gst::Element,
    overlay: VideoOverlay,
    target: Arc<Target>,
    crop: Arc<Mutex<CropState>>,
    crop_refresh_workaround: bool,
}

#[derive(Clone, Copy, Debug)]
struct CropState {
    desired: ViewCrop,
    active: ViewCrop,
    frame_seen: bool,
    meta_enabled: bool,
    refresh_counter: u32,
}

impl Default for CropState {
    fn default() -> Self {
        Self {
            desired: ViewCrop::WHOLE_FRAME,
            active: ViewCrop::WHOLE_FRAME,
            frame_seen: false,
            meta_enabled: false,
            refresh_counter: 0,
        }
    }
}

/// An installed IDLE probe keeps its upstream pad blocked until dropped.
struct BlockingProbe<'a> {
    pad: &'a gst::Pad,
    id: Option<gst::PadProbeId>,
}

impl<'a> BlockingProbe<'a> {
    fn install(pad: &'a gst::Pad) -> io::Result<(Self, Receiver<()>)> {
        let (entered, entered_rx) = bounded(1);
        let id = pad
            .add_probe(gst::PadProbeType::IDLE, move |_, _| {
                let _ = entered.try_send(());
                gst::PadProbeReturn::Ok
            })
            .ok_or_else(|| io::Error::other("Cannot install video sink idle probe"))?;
        Ok((Self { pad, id: Some(id) }, entered_rx))
    }
}

impl Drop for BlockingProbe<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.id.take() {
            self.pad.remove_probe(id);
        }
    }
}

impl Output {
    pub(crate) fn new(target: Arc<Target>) -> Result<Self, PlaybackFailure> {
        gst::init().map_err(io::Error::other)?;
        let sink = gst::ElementFactory::make("waylandsink")
            .name("video-sink")
            .property("sync", false)
            .build()
            .map_err(io::Error::other)?;
        if sink.find_property("force-aspect-ratio").is_some() {
            // Application layout already accounts for the intended source aspect.
            sink.set_property("force-aspect-ratio", false);
        } else {
            log::warn!(
                target: LOG_TARGET,
                "waylandsink does not expose force-aspect-ratio; GStreamer 1.28 or newer is required. Continuing without aspect-ratio correction"
            );
        }
        let overlay = sink
            .clone()
            .dynamic_cast::<VideoOverlay>()
            .map_err(|_| io::Error::other("waylandsink does not implement VideoOverlay"))?;

        let plugin_version = sink_plugin_version(&sink);
        let crop_refresh_workaround = plugin_version
            .is_none_or(|(major, minor, micro)| version_requires_crop_refresh(major, minor, micro));
        if crop_refresh_workaround {
            static LOGGED: Once = Once::new();
            LOGGED.call_once(|| match plugin_version {
                Some((major, minor, micro)) => log::info!(
                    target: LOG_TARGET,
                    "Using waylandsink crop-refresh compatibility for waylandsink plugin {major}.{minor}.{micro} (< {}.{}.{})",
                    CROP_REFRESH_FIX_VERSION.0,
                    CROP_REFRESH_FIX_VERSION.1,
                    CROP_REFRESH_FIX_VERSION.2,
                ),
                None => log::warn!(
                    target: LOG_TARGET,
                    "Cannot determine waylandsink plugin version; using crop-refresh compatibility for versions older than {}.{}.{}",
                    CROP_REFRESH_FIX_VERSION.0,
                    CROP_REFRESH_FIX_VERSION.1,
                    CROP_REFRESH_FIX_VERSION.2,
                ),
            });
        }

        // Install the cleanup owner before supplying either borrowed native
        // handle. Every subsequent error or unwind goes through its Drop.
        let mut output = Self {
            resources: Some(Resources {
                pipeline: gst::Pipeline::new(),
                sink,
                overlay,
                target,
                crop: Arc::new(Mutex::new(CropState::default())),
                crop_refresh_workaround,
            }),
        };
        // Established by the constructor above; no caller can remove resources
        // or access them while construction is in progress.
        let initialized = (|| -> io::Result<()> {
            let resources = output
                .resources
                .as_ref()
                .expect("New output owns resources");
            resources
                .pipeline
                .add(&resources.sink)
                .map_err(io::Error::other)?;
            install_crop_probe(&resources.sink, Arc::clone(&resources.crop))?;
            interop::set_display(&resources.sink, &resources.target);
            resources
                .pipeline
                .set_state(gst::State::Ready)
                .map_err(io::Error::other)?;
            // READY establishes the display before waylandsink creates its embedded
            // subtree. No video source or pipeline is started by this constructor.
            interop::attach_surface(&resources.overlay, &resources.target);
            Ok(())
        })();
        if let Err(error) = initialized {
            let mut failure = PlaybackFailure::from(error);
            if let Err(error) = output.release() {
                failure.append_cleanup_error(&error);
            }
            Err(failure)
        } else {
            Ok(output)
        }
    }

    pub(crate) fn capture(
        &mut self,
        capture: &CaptureConfig,
        recipe: &PipelineRecipe,
        frames: &FrameTap,
    ) -> io::Result<(gst::Pad, gst::Caps)> {
        let resources = self.resources.as_ref().expect("Live output owns resources");
        add_capture(
            &resources.pipeline,
            &resources.sink,
            capture,
            recipe,
            frames,
        )
    }

    pub(crate) fn pipeline(&self) -> &gst::Pipeline {
        &self
            .resources
            .as_ref()
            .expect("Live output owns resources")
            .pipeline
    }

    pub(crate) fn sink_pad(&self) -> io::Result<gst::Pad> {
        self.resources
            .as_ref()
            .expect("Live output owns resources")
            .sink
            .static_pad("sink")
            .ok_or_else(|| io::Error::other("Video sink has no sink pad"))
    }

    fn release(&mut self) -> io::Result<()> {
        let Some(resources) = self.resources.take() else {
            return Ok(());
        };
        release_after_stop(resources, |resources| {
            // GStreamer NULL transitions are synchronous. An unexpected async
            // result is not proof that native users have stopped.
            match resources.pipeline.set_state(gst::State::Null) {
                Ok(gst::StateChangeSuccess::Success) => Ok(()),
                result => Err(io::Error::other(format!(
                    "Pipeline did not stop synchronously ({result:?}); native resources retained for safety"
                ))),
            }
        })
    }
}

pub(crate) fn add_capture(
    pipeline: &gst::Pipeline,
    sink: &gst::Element,
    capture: &CaptureConfig,
    recipe: &PipelineRecipe,
    frames: &FrameTap,
) -> io::Result<(gst::Pad, gst::Caps)> {
    let result = (|| {
        if CaptureFormat::from_caps(&capture.caps)? != recipe.format {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Capture mode does not match the selected recipe",
            ));
        }
        let device = capture.device.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Capture path must be valid UTF-8",
            )
        })?;
        // Device names and mode values are supplied as properties, never
        // interpolated into GStreamer's pipeline language.
        let section = gst::parse::bin_from_description_full(
            recipe.snippet.as_ref(),
            true,
            None,
            gst::ParseFlags::FATAL_ERRORS,
        )
        .map_err(|error| {
            let kind = match error.kind::<gst::ParseError>() {
                Some(
                    gst::ParseError::NoSuchElement
                    | gst::ParseError::Link
                    | gst::ParseError::DelayedLink,
                ) => io::ErrorKind::Unsupported,
                _ => io::ErrorKind::InvalidInput,
            };
            io::Error::new(kind, error)
        })?
        .downcast::<gst::Bin>()
        .map_err(|_| io::Error::other("Capture recipe did not produce a bin"))?;
        let source = section
            .by_name("capture-source")
            .ok_or_else(|| io::Error::other("Capture recipe has no source"))?;
        let filter = section
            .by_name("capture-mode")
            .ok_or_else(|| io::Error::other("Capture recipe has no mode filter"))?;
        source.set_property("device", device);
        let requested = capture.caps.structure(0).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "Capture mode has no caps")
        })?;
        let mut caps = filter.property::<gst::Caps>("caps");
        let mode = caps
            .make_mut()
            .structure_mut(0)
            .ok_or_else(|| io::Error::other("Capture recipe has no input caps"))?;
        for name in ["width", "height", "framerate"] {
            mode.set_value(
                name,
                requested
                    .value(name)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?
                    .clone(),
            );
        }
        filter.set_property("caps", &caps);
        frames.advance_generation();
        let integrity = section
            .by_name("capture-integrity")
            .ok_or_else(|| io::Error::other("Capture recipe has no integrity filter"))?;
        let integrity_pad = integrity
            .static_pad("src")
            .ok_or_else(|| io::Error::other("Capture integrity filter has no src pad"))?;
        if let Some(kind) = FrameKind::from_caps(&caps) {
            install_probe(&integrity_pad, frames, kind, caps.clone())?;
        } else {
            log::warn!(
                target: LOG_TARGET,
                "Frame tap: unsupported capture caps for {}: {caps}",
                capture.device.display()
            );
        }
        pipeline.add(&section).map_err(io::Error::other)?;
        section
            .link(sink)
            .map_err(|error| io::Error::new(io::ErrorKind::Unsupported, error))?;
        let pad = source
            .static_pad("src")
            .ok_or_else(|| io::Error::other("Capture source has no src pad"))?;
        Ok((pad, caps))
    })();
    result.map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Capture pipeline for {}: {error}", capture.device.display()),
        )
    })
}

impl Backend for Output {
    fn configure(&mut self, rectangle: Rectangle) -> io::Result<()> {
        let resources = self.resources.as_ref().expect("Live output owns resources");
        resources
            .overlay
            .set_render_rectangle(rectangle.x, rectangle.y, rectangle.width, rectangle.height)
            .map_err(io::Error::other)
    }

    fn configure_crop(&mut self, crop: Option<ViewCrop>) -> io::Result<()> {
        let resources = self.resources.as_ref().expect("Live output owns resources");
        let desired = crop.unwrap_or(ViewCrop::WHOLE_FRAME);
        let pad = resources
            .sink
            .static_pad("sink")
            .ok_or_else(|| io::Error::other("Video sink has no sink pad"))?;
        let mut state = resources
            .crop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.desired == desired {
            return Ok(());
        }
        state.desired = desired;
        if !state.frame_seen || desired == state.active || !resources.crop_refresh_workaround {
            if desired != ViewCrop::WHOLE_FRAME {
                state.meta_enabled = true;
            }
            state.active = desired;
            return Ok(());
        }
        drop(state);

        let Some(upstream_pad) = pad.peer() else {
            restore_desired_crop(&resources.crop);
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "Cannot update zoom crop: video sink is not linked",
            ));
        };
        let (probe, entered) = match BlockingProbe::install(&upstream_pad) {
            Ok(value) => value,
            Err(error) => {
                restore_desired_crop(&resources.crop);
                return Err(error);
            }
        };
        if let Err(error) = entered.recv_timeout(CROP_REFRESH_TIMEOUT) {
            restore_desired_crop(&resources.crop);
            let kind = match error {
                RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
                RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe,
            };
            return Err(io::Error::new(
                kind,
                "Cannot update zoom crop: timed out waiting for video sink input to become idle",
            ));
        }

        let refresh = refresh_sink_caps(&pad, &resources.crop);
        let mut state = resources
            .crop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = match refresh {
            Ok(()) => {
                state.active = state.desired;
                if state.active != ViewCrop::WHOLE_FRAME {
                    state.meta_enabled = true;
                }
                Ok(())
            }
            Err(error) => {
                // Keep the last safe crop rather than letting an unrefreshed
                // crop metadata change reach waylandsink, and report failure
                // so the worker does not record the rejected crop as applied.
                state.desired = state.active;
                Err(io::Error::new(
                    error.kind(),
                    format!("Cannot refresh video sink caps for zoom: {error}"),
                ))
            }
        };
        drop(state);
        drop(probe);
        result
    }

    fn play(&mut self) -> io::Result<()> {
        self.pipeline()
            .set_state(gst::State::Playing)
            .map_err(io::Error::other)?;
        Ok(())
    }

    fn close(mut self) -> io::Result<()> {
        self.release()
    }
}

impl Drop for Output {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            log::error!(target: LOG_TARGET, "{error}");
        }
    }
}

/// Apply the application's view as sink metadata. The probe runs on the
/// streaming thread and never changes capture buffers or pipeline topology.
fn install_crop_probe(sink: &gst::Element, crop: Arc<Mutex<CropState>>) -> io::Result<()> {
    let pad = sink
        .static_pad("sink")
        .ok_or_else(|| io::Error::other("Video sink has no sink pad"))?;
    pad.add_probe(
        gst::PadProbeType::BUFFER | gst::PadProbeType::BUFFER_LIST,
        move |pad, info| {
            let crop = {
                let mut state = crop.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                state.frame_seen = true;
                state.meta_enabled.then_some(state.active)
            };
            let Some(crop) = crop else {
                return gst::PadProbeReturn::Ok;
            };
            if let Some(buffer) = info.buffer_mut() {
                apply_view_crop(pad, buffer, crop);
            } else if let Some(list) = info.buffer_list_mut() {
                let list = list.make_mut();
                list.foreach_mut(|mut buffer, _| {
                    apply_view_crop(pad, &mut buffer, crop);
                    std::ops::ControlFlow::Continue(Some(buffer))
                });
            }
            gst::PadProbeReturn::Ok
        },
    )
    .ok_or_else(|| io::Error::other("Cannot install video crop probe"))?;
    Ok(())
}

fn restore_desired_crop(crop: &Mutex<CropState>) {
    let mut state = crop.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    state.desired = state.active;
}

fn refresh_sink_caps(pad: &gst::Pad, crop: &Mutex<CropState>) -> io::Result<()> {
    let mut caps = pad
        .current_caps()
        .ok_or_else(|| io::Error::other("Video sink has no negotiated caps"))?;
    let counter = {
        let mut state = crop.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        state.refresh_counter = state.refresh_counter.wrapping_add(1);
        state.refresh_counter
    };
    let structure = caps
        .make_mut()
        .structure_mut(0)
        .ok_or_else(|| io::Error::other("Video sink caps have no structure"))?;
    // The extra field is ignored by waylandsink's video-info parsing but makes
    // the caps differ from the sticky caps, forcing set_caps/render_info refresh.
    structure.set("waykvmviewer-view-refresh", counter);
    if pad.send_event(gst::event::Caps::new(&caps)) {
        Ok(())
    } else {
        Err(io::Error::other("Video sink rejected caps refresh"))
    }
}

fn apply_view_crop(pad: &gst::Pad, buffer: &mut gst::Buffer, crop: ViewCrop) {
    let Some((width, height)) = frame_dimensions(pad, buffer) else {
        return;
    };
    apply_crop_meta(buffer, (width, height), crop);
}

fn frame_dimensions(pad: &gst::Pad, buffer: &gst::Buffer) -> Option<(u32, u32)> {
    if let Some(meta) = buffer.meta::<VideoMeta>()
        && meta.width() > 0
        && meta.height() > 0
    {
        return Some((meta.width(), meta.height()));
    }
    let caps = pad.current_caps()?;
    let mode = caps.structure(0)?;
    let width = u32::try_from(mode.get::<i32>("width").ok()?).ok()?;
    let height = u32::try_from(mode.get::<i32>("height").ok()?).ok()?;
    (width > 0 && height > 0).then_some((width, height))
}

fn apply_crop_meta(buffer: &mut gst::Buffer, frame: (u32, u32), crop: ViewCrop) {
    let existing = buffer.meta::<VideoCropMeta>().map(|meta| meta.rect());
    let Some(rect) = compose_crop(crop, frame, existing) else {
        return;
    };
    // A fresh shallow header keeps our presentation metadata off any buffer
    // retained by the frame tap or reused upstream. Pixel memory is shared.
    let mut header = buffer.clone();
    {
        let header = header.make_mut();
        if let Some(mut meta) = header.meta_mut::<VideoCropMeta>() {
            meta.set_rect(rect);
        } else {
            let _ = VideoCropMeta::add(header, rect);
        }
    }
    *buffer = header;
}

fn compose_crop(
    crop: ViewCrop,
    frame: (u32, u32),
    existing: Option<(u32, u32, u32, u32)>,
) -> Option<(u32, u32, u32, u32)> {
    let (frame_width, frame_height) = frame;
    if frame_width == 0 || frame_height == 0 {
        return None;
    }
    let (bx, by, bw, bh) = existing.unwrap_or((0, 0, frame_width, frame_height));
    let bx = bx.min(frame_width.saturating_sub(1));
    let by = by.min(frame_height.saturating_sub(1));
    let bw = bw.min(frame_width - bx);
    let bh = bh.min(frame_height - by);
    if bw == 0 || bh == 0 {
        return None;
    }
    let left = (f64::from(bx) + crop.x * f64::from(bw))
        .round()
        .clamp(f64::from(bx), f64::from(bx + bw - 1)) as u32;
    let top = (f64::from(by) + crop.y * f64::from(bh))
        .round()
        .clamp(f64::from(by), f64::from(by + bh - 1)) as u32;
    let right = (f64::from(bx) + (crop.x + crop.width) * f64::from(bw))
        .round()
        .clamp(f64::from(bx + 1), f64::from(bx + bw)) as u32;
    let bottom = (f64::from(by) + (crop.y + crop.height) * f64::from(bh))
        .round()
        .clamp(f64::from(by + 1), f64::from(by + bh)) as u32;
    // Subsampled formats such as NV12/YUY2 need even source bounds.
    let mut left = left & !1;
    let mut top = top & !1;
    if left < bx {
        left = bx;
    }
    if top < by {
        top = by;
    }
    let mut right = ((right + 1) & !1).min(bx + bw);
    let mut bottom = ((bottom + 1) & !1).min(by + bh);
    if right <= left {
        right = (left + 1).min(bx + bw);
    }
    if bottom <= top {
        bottom = (top + 1).min(by + bh);
    }
    (right > left && bottom > top).then_some((left, top, right - left, bottom - top))
}

/// Keep resources alive even if stopping fails or unwinds. Only a successful
/// stop permits normal destruction, including destruction of native targets.
fn release_after_stop<T>(resources: T, stop: impl FnOnce(&T) -> io::Result<()>) -> io::Result<()> {
    let resources = ManuallyDrop::new(resources);
    stop(&resources)?;
    drop(ManuallyDrop::into_inner(resources));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        add_capture, apply_crop_meta, compose_crop, parse_plugin_version, release_after_stop,
        version_requires_crop_refresh,
    };
    use crate::{
        CaptureConfig, CaptureFormat, FrameTap, HardwarePlaybackConfig, PipelineRecipe,
        PlaybackPath, ViewCrop, recipes,
    };
    use gstreamer::{self as gst, prelude::*};
    use gstreamer_video::VideoCropMeta;
    use std::{
        borrow::Cow,
        cell::RefCell,
        io,
        os::unix::ffi::OsStrExt,
        panic::{AssertUnwindSafe, catch_unwind},
    };

    fn pipeline() -> (gst::Pipeline, gst::Element) {
        gst::init().unwrap();
        let pipeline = gst::Pipeline::new();
        let sink = gst::ElementFactory::make("fakesink").build().unwrap();
        pipeline.add(&sink).unwrap();
        (pipeline, sink)
    }

    fn capture(caps: &str) -> CaptureConfig {
        CaptureConfig {
            device: "/dev/video-test".into(),
            caps: caps.parse().unwrap(),
        }
    }

    #[test]
    fn crop_refresh_workaround_is_limited_to_affected_gstreamer_versions() {
        for affected in [(1, 24, 0), (1, 28, 10), (1, 29, 0), (1, 29, 1)] {
            assert!(version_requires_crop_refresh(
                affected.0, affected.1, affected.2
            ));
        }
        for fixed in [(1, 29, 2), (1, 29, 3), (1, 30, 0), (2, 0, 0)] {
            assert!(!version_requires_crop_refresh(fixed.0, fixed.1, fixed.2));
        }
    }

    #[test]
    fn waylandsink_plugin_version_parses_numeric_prefixes() {
        for (text, expected) in [
            ("1.28.10", (1, 28, 10)),
            ("1.29.2", (1, 29, 2)),
            ("1.29.2-git", (1, 29, 2)),
            ("1.29", (1, 29, 0)),
            ("v1.30.0.1", (1, 30, 0)),
        ] {
            assert_eq!(parse_plugin_version(text), Some(expected));
        }
        for invalid in ["", "unknown", "1", "1.x.0"] {
            assert_eq!(parse_plugin_version(invalid), None);
        }
    }

    #[test]
    fn view_crop_rounds_to_format_friendly_bounds_and_composes_existing_meta() {
        let crop = ViewCrop::new(0.25, 0.25, 0.5, 0.5).unwrap();
        assert_eq!(
            compose_crop(crop, (1920, 1080), None),
            Some((480, 270, 960, 540))
        );
        let half = ViewCrop::new(0.25, 0.25, 0.5, 0.5).unwrap();
        assert_eq!(
            compose_crop(half, (100, 100), Some((10, 20, 60, 80))),
            Some((24, 40, 32, 40))
        );
        let odd = ViewCrop::new(1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0, 1.0 / 3.0).unwrap();
        let (x, y, width, height) = compose_crop(odd, (1921, 1081), None).unwrap();
        assert_eq!(x % 2, 0);
        assert_eq!(y % 2, 0);
        assert!(x + width <= 1921 && y + height <= 1081);
        assert!(width > 0 && height > 0);
    }

    #[test]
    fn applying_sink_crop_meta_leaves_the_shared_frame_tap_buffer_untouched() {
        gst::init().unwrap();
        let mut sink_buffer = gst::Buffer::with_size(16).unwrap();
        let frame_tap_buffer = sink_buffer.clone();
        let crop = ViewCrop::new(0.25, 0.25, 0.5, 0.5).unwrap();

        apply_crop_meta(&mut sink_buffer, (1920, 1080), crop);

        assert!(frame_tap_buffer.meta::<VideoCropMeta>().is_none());
        assert_eq!(
            sink_buffer.meta::<VideoCropMeta>().unwrap().rect(),
            (480, 270, 960, 540)
        );

        // A fresh pipeline buffer for the next frame starts without our metadata.
        let mut next_frame = frame_tap_buffer.clone();
        let smaller = ViewCrop::new(0.0, 0.0, 0.5, 0.5).unwrap();
        apply_crop_meta(&mut next_frame, (1920, 1080), smaller);
        assert_eq!(
            next_frame.meta::<VideoCropMeta>().unwrap().rect(),
            (0, 0, 960, 540)
        );
        assert!(frame_tap_buffer.meta::<VideoCropMeta>().is_none());
    }

    #[test]
    fn recipe_sets_device_mode_and_memory_without_opening_capture() {
        for (format, input) in [
            (
                CaptureFormat::Nv12,
                "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12",
            ),
            (
                CaptureFormat::Yuyv,
                "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=YUYV",
            ),
            (CaptureFormat::Mjpeg, "image/jpeg"),
        ] {
            let gpu = HardwarePlaybackConfig::default();
            for recipe in recipes(
                format,
                &[PlaybackPath::Direct, PlaybackPath::Software],
                &gpu,
            ) {
                let path = recipe.kind;
                let (pipeline, sink) = pipeline();
                let mut capture = capture(&format!(
                    "{input},width=1280,height=720,framerate=(fraction)60000/1001"
                ));
                // This must be a literal property, never parsed as pipeline syntax.
                capture.device = "/dev/video-test ! fakesrc name=injected".into();
                let frames = FrameTap::new();
                let (pad, caps) =
                    add_capture(&pipeline, &sink, &capture, &recipe, &frames).unwrap();
                let source = pipeline.by_name("capture-source").unwrap();
                let filter = pipeline.by_name("capture-mode").unwrap();
                assert_eq!(
                    source.property::<String>("device"),
                    capture.device.to_str().unwrap()
                );
                assert!(pipeline.by_name("injected").is_none());
                assert_eq!(source.static_pad("src").unwrap(), pad);
                assert_eq!(filter.property::<gst::Caps>("caps"), caps);
                let mode = caps.structure(0).unwrap();
                assert_eq!(mode.get::<i32>("width").unwrap(), 1280);
                assert_eq!(mode.get::<i32>("height").unwrap(), 720);
                assert_eq!(
                    mode.get::<gst::Fraction>("framerate").unwrap(),
                    gst::Fraction::new(60000, 1001)
                );
                assert_eq!(
                    caps.features(0).unwrap().contains("memory:DMABuf"),
                    path == PlaybackPath::Direct
                );
                if format == CaptureFormat::Mjpeg {
                    assert_eq!(mode.name(), "image/jpeg");
                } else {
                    assert_eq!(
                        mode.get::<&str>("format").unwrap(),
                        if path == PlaybackPath::Direct {
                            "DMA_DRM"
                        } else if format == CaptureFormat::Nv12 {
                            "NV12"
                        } else {
                            "YUY2"
                        }
                    );
                }
                let io_mode = source.property_value("io-mode");
                assert_eq!(
                    gst::glib::EnumValue::from_value(&io_mode).unwrap().1.nick(),
                    if path == PlaybackPath::Direct {
                        "dmabuf"
                    } else {
                        "mmap"
                    }
                );
                assert_eq!(source.current_state(), gst::State::Null);
                assert_eq!(pipeline.children().len(), 2);
                let integrity = pipeline.by_name("capture-integrity").unwrap();
                assert_eq!(
                    filter.static_pad("src").unwrap().peer(),
                    integrity.static_pad("sink")
                );
                assert!(sink.static_pad("sink").unwrap().is_linked());
            }
        }
    }

    #[test]
    fn mismatched_or_missing_recipe_elements_fail_without_adding_capture() {
        let gpu = HardwarePlaybackConfig::default();
        let software = recipes(CaptureFormat::Nv12, &[PlaybackPath::Software], &gpu);
        let recipe = software.first().unwrap();
        for caps in [
            "video/x-raw,format=BGR,width=1920,height=1080,framerate=60/1",
            "image/jpeg,width=1920,height=1080,framerate=60/1",
        ] {
            let (pipeline, sink) = pipeline();
            let frames = FrameTap::new();
            assert!(add_capture(&pipeline, &sink, &capture(caps), recipe, &frames).is_err());
            assert_eq!(pipeline.children().len(), 1);
        }
        let (pipeline, sink) = pipeline();
        let frames = FrameTap::new();
        let broken = PipelineRecipe {
            kind: PlaybackPath::Software,
            format: CaptureFormat::Nv12,
            snippet: Cow::Borrowed("waykvm-test-missing-plugin ! identity"),
            hardware: None,
        };
        let error = add_capture(
            &pipeline,
            &sink,
            &capture("video/x-raw,format=NV12,width=1920,height=1080,framerate=60/1"),
            &broken,
            &frames,
        )
        .unwrap_err();
        assert!(error.to_string().contains("waykvm-test-missing-plugin"));
        assert_eq!(pipeline.children().len(), 1);
        assert_eq!(pipeline.current_state(), gst::State::Null);
    }

    #[test]
    fn invalid_capture_path_fails_before_adding_a_source() {
        let (pipeline, sink) = pipeline();
        let mut capture = capture("video/x-raw,format=NV12,width=1920,height=1080,framerate=60/1");
        capture.device = std::ffi::OsStr::from_bytes(b"/dev/video-\xff").into();
        let gpu = HardwarePlaybackConfig::default();
        let recipe = recipes(CaptureFormat::Nv12, &[PlaybackPath::Direct], &gpu)
            .into_iter()
            .next()
            .unwrap();
        let frames = FrameTap::new();
        let error = add_capture(&pipeline, &sink, &capture, &recipe, &frames).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(pipeline.children().len(), 1);
    }

    struct Resource<'a>(&'a RefCell<Vec<&'static str>>, &'static str);

    impl Drop for Resource<'_> {
        fn drop(&mut self) {
            self.0.borrow_mut().push(self.1);
        }
    }

    #[test]
    fn native_target_is_destroyed_only_after_stop_and_sink_release() {
        let events = RefCell::new(Vec::new());
        let resources = (Resource(&events, "sink"), Resource(&events, "target"));
        release_after_stop(resources, |_| {
            events.borrow_mut().push("stopped");
            Ok(())
        })
        .unwrap();
        assert_eq!(*events.borrow(), ["stopped", "sink", "target"]);
    }

    #[test]
    fn failed_stop_retains_the_entire_resource_group() {
        let events = RefCell::new(Vec::new());
        let resources = (Resource(&events, "sink"), Resource(&events, "target"));
        let error =
            release_after_stop(resources, |_| Err(io::Error::other("refused NULL"))).unwrap_err();
        assert_eq!(error.to_string(), "refused NULL");
        assert!(events.borrow().is_empty());
    }

    #[test]
    fn unwinding_stop_retains_the_entire_resource_group() {
        let events = RefCell::new(Vec::new());
        let resources = (Resource(&events, "sink"), Resource(&events, "target"));
        let result = catch_unwind(AssertUnwindSafe(|| {
            let _ = release_after_stop(resources, |_| panic!("stop panicked"));
        }));
        assert!(result.is_err());
        assert!(events.borrow().is_empty());
    }
}
