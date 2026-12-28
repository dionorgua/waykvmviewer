use crate::{
    CaptureConfig, CaptureFormat, LOG_TARGET, PipelineRecipe, PlaybackFailure, Rectangle,
    capture_format::FrameKind,
    frame_tap::{FrameTap, install_probe},
    interop,
    target::Target,
    worker::Backend,
};
use gstreamer::{self as gst, prelude::*};
use gstreamer_video::{VideoOverlay, prelude::*};
use std::{io, mem::ManuallyDrop, sync::Arc};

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

        // Install the cleanup owner before supplying either borrowed native
        // handle. Every subsequent error or unwind goes through its Drop.
        let mut output = Self {
            resources: Some(Resources {
                pipeline: gst::Pipeline::new(),
                sink,
                overlay,
                target,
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
    use super::{add_capture, release_after_stop};
    use crate::{
        CaptureConfig, CaptureFormat, FrameTap, GpuPlaybackConfig, PipelineRecipe, PlaybackPath,
        recipes,
    };
    use gstreamer::{self as gst, prelude::*};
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
            let gpu = GpuPlaybackConfig::default();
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
        let gpu = GpuPlaybackConfig::default();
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
        let gpu = GpuPlaybackConfig::default();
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
