use crate::{CaptureConfig, LOG_TARGET, Rectangle, interop, target::Target, worker::Backend};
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
    pub(crate) fn new(target: Arc<Target>) -> io::Result<Self> {
        gst::init().map_err(io::Error::other)?;
        let sink = gst::ElementFactory::make("waylandsink")
            .property("sync", false)
            // Application layout already accounts for the intended source aspect.
            .property("force-aspect-ratio", false)
            .build()
            .map_err(io::Error::other)?;
        let overlay = sink
            .clone()
            .dynamic_cast::<VideoOverlay>()
            .map_err(|_| io::Error::other("waylandsink does not implement VideoOverlay"))?;

        // Install the cleanup owner before supplying either borrowed native
        // handle. Every subsequent error or unwind goes through its Drop.
        let output = Self {
            resources: Some(Resources {
                pipeline: gst::Pipeline::new(),
                sink,
                overlay,
                target,
            }),
        };
        // Established by the constructor above; no caller can remove resources
        // or access them while construction is in progress.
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
        Ok(output)
    }

    pub(crate) fn capture(&mut self, capture: &CaptureConfig) -> io::Result<gst::Pad> {
        let resources = self.resources.as_ref().expect("Live output owns resources");
        add_capture(&resources.pipeline, &resources.sink, capture)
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

fn add_capture(
    pipeline: &gst::Pipeline,
    sink: &gst::Element,
    capture: &CaptureConfig,
) -> io::Result<gst::Pad> {
    let result = (|| {
        if !capture
            .caps
            .structure(0)
            .is_some_and(|mode| mode.has_name("video/x-raw"))
            || !capture
                .caps
                .features(0)
                .is_some_and(|features| features.contains("memory:DMABuf"))
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Direct capture requires raw DMA-BUF video; MJPEG decoding and system-memory paths are not implemented",
            ));
        }
        let device = capture.device.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Capture path must be valid UTF-8",
            )
        })?;
        let source = gst::ElementFactory::make("v4l2src")
            .name("capture-source")
            .property("device", device)
            .property_from_str("io-mode", "dmabuf")
            .build()
            .map_err(io::Error::other)?;
        let filter = gst::ElementFactory::make("capsfilter")
            .name("capture-mode")
            .property("caps", &capture.caps)
            .build()
            .map_err(io::Error::other)?;
        let integrity = corruption_filter()?;
        pipeline
            .add_many([&source, &filter, &integrity])
            .map_err(io::Error::other)?;
        gst::Element::link_many([&source, &filter, &integrity, sink]).map_err(io::Error::other)?;
        source
            .static_pad("src")
            .ok_or_else(|| io::Error::other("Capture source has no src pad"))
    })();
    result.map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Capture pipeline for {}: {error}", capture.device.display()),
        )
    })
}

pub(crate) fn corruption_filter() -> io::Result<gst::Element> {
    gst::ElementFactory::make("identity")
        .name("capture-integrity")
        .property("drop-buffer-flags", gst::BufferFlags::CORRUPTED)
        .property("signal-handoffs", false)
        .build()
        .map_err(io::Error::other)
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
    use crate::CaptureConfig;
    use gstreamer::{self as gst, prelude::*};
    use std::{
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
    fn capture_uses_requested_device_caps_and_dma_buf_without_opening_the_device() {
        for drm_format in ["NV12", "RG24"] {
            let (pipeline, sink) = pipeline();
            let capture = capture(&format!(
                "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format={drm_format},width=1280,height=720,framerate=(fraction)60000/1001"
            ));
            let expected_caps = capture.caps.clone();
            let expected_device = capture.device.to_str().unwrap().to_owned();
            add_capture(&pipeline, &sink, &capture).unwrap();

            let source = pipeline.by_name("capture-source").unwrap();
            let filter = pipeline.by_name("capture-mode").unwrap();
            assert_eq!(source.property::<String>("device"), expected_device);
            assert_eq!(filter.property::<gst::Caps>("caps"), expected_caps);
            let io_mode = source.property_value("io-mode");
            assert_eq!(
                gst::glib::EnumValue::from_value(&io_mode).unwrap().1.nick(),
                "dmabuf"
            );
            assert_eq!(source.current_state(), gst::State::Null);
            assert_eq!(pipeline.children().len(), 4);
            let integrity = pipeline.by_name("capture-integrity").unwrap();
            assert_eq!(
                source.static_pad("src").unwrap().peer(),
                filter.static_pad("sink")
            );
            assert_eq!(
                filter.static_pad("src").unwrap().peer(),
                integrity.static_pad("sink")
            );
            assert_eq!(
                integrity.static_pad("src").unwrap().peer(),
                sink.static_pad("sink")
            );
        }
    }

    #[test]
    fn unsupported_capture_paths_fail_before_adding_a_source_or_choosing_a_fallback() {
        for caps in [
            "image/jpeg,width=1920,height=1080,framerate=(fraction)60/1",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction)60/1",
        ] {
            let (pipeline, sink) = pipeline();
            let error = add_capture(&pipeline, &sink, &capture(caps)).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert!(error.to_string().contains("/dev/video-test"));
            assert!(error.to_string().contains("raw DMA-BUF"));
            assert_eq!(pipeline.children().len(), 1);
            assert_eq!(pipeline.current_state(), gst::State::Null);
        }
    }

    #[test]
    fn invalid_capture_path_fails_before_adding_a_source() {
        let (pipeline, sink) = pipeline();
        let mut capture = capture(
            "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12,width=1920,height=1080,framerate=(fraction)60/1",
        );
        capture.device = std::ffi::OsStr::from_bytes(b"/dev/video-\xff").into();
        let error = add_capture(&pipeline, &sink, &capture).unwrap_err();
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
