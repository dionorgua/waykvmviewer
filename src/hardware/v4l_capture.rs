use super::find_candidates;
use crate::device::{Device, Subsystem, UsbId};
use gstreamer::{self as gst, prelude::*};
use std::{io, path::Path};

const MAX_CAPS_STRUCTURES: usize = 4096;

const SUPPORTED_USB_IDS: &[UsbId] = &[UsbId {
    vendor_id: 0x345f,
    product_id: 0x2132,
}];

/// V4L capture matching and synchronous capability queries.
pub struct V4lCapture;

impl V4lCapture {
    /// Returns all compatible video candidates from a capture-filtered inventory.
    /// The application will select a candidate and handle ambiguity.
    pub fn find(devices: &[Device]) -> Vec<&Device> {
        find_candidates(devices, Subsystem::Video4Linux, SUPPORTED_USB_IDS)
    }

    /// Opens only the selected node, queries device caps in READY, then closes it.
    /// Call off the UI thread. No stream is started or capture mode selected.
    /// Caps retain per-structure combinations, rational rates, and memory features;
    /// an advertised DMA-BUF variant does not establish successful buffer import.
    pub fn query_capabilities(path: &Path) -> io::Result<gst::Caps> {
        let path_text = path.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Capture path must be valid UTF-8",
            )
        })?;
        let result = (|| {
            gst::init().map_err(io::Error::other)?;
            let source = gst::ElementFactory::make("v4l2src")
                .property("device", path_text)
                .build()
                .map_err(io::Error::other)?;
            query_source(source)
        })();
        result.map_err(|error: io::Error| {
            io::Error::new(
                error.kind(),
                format!("Capture capabilities for {}: {error}", path.display()),
            )
        })
    }
}

struct Probe(gst::Element);

impl Drop for Probe {
    fn drop(&mut self) {
        if let Err(error) = self.0.set_state(gst::State::Null) {
            log::error!("Cannot close capture probe: {error}");
        }
        // Error/state messages may retain the source; detach its temporary bus
        // before dropping the last application reference.
        self.0.set_bus(None::<&gst::Bus>);
    }
}

fn query_source(source: gst::Element) -> io::Result<gst::Caps> {
    let probe = Probe(source);
    probe.0.set_bus(Some(&gst::Bus::new()));
    // A closed v4l2src returns its generic pad template, not device capabilities.
    if probe.0.set_state(gst::State::Ready) != Ok(gst::StateChangeSuccess::Success) {
        return Err(probe_error(&probe.0, "Cannot open capture device in READY"));
    }
    let pad = probe
        .0
        .static_pad("src")
        .ok_or_else(|| io::Error::other("Capture source has no src pad"))?;
    let caps = pad.query_caps(None);
    if caps.is_any() || caps.is_empty() || caps.size() > MAX_CAPS_STRUCTURES {
        return Err(probe_error(
            &probe.0,
            "Missing or excessive device capabilities",
        ));
    }
    Ok(caps)
}

fn probe_error(source: &gst::Element, fallback: &str) -> io::Error {
    let detail = source.bus().and_then(|bus| {
        bus.iter()
            .take(32)
            .find_map(|message| match message.view() {
                gst::MessageView::Error(error) => Some(error.error().to_string()),
                _ => None,
            })
    });
    io::Error::other(detail.unwrap_or_else(|| fallback.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::{MAX_CAPS_STRUCTURES, V4lCapture, query_source};
    use gstreamer::{self as gst, prelude::*};
    use std::{
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    fn source(caps: gst::Caps, queried_ready: Arc<AtomicBool>) -> gst::Bin {
        let source = gst::Bin::new();
        let pad = gst::Pad::builder(gst::PadDirection::Src)
            .name("src")
            .query_function(move |_, parent, query| {
                let gst::QueryViewMut::Caps(query) = query.view_mut() else {
                    return false;
                };
                queried_ready.store(
                    parent
                        .and_then(|parent| parent.downcast_ref::<gst::Element>())
                        .is_some_and(|element| element.current_state() == gst::State::Ready),
                    Ordering::SeqCst,
                );
                query.set_result(Some(&caps));
                true
            })
            .build();
        source.add_pad(&pad).unwrap();
        source
    }

    #[test]
    fn queries_in_ready_retains_mode_combinations_and_closes_the_source() {
        gst::init().unwrap();
        let caps: gst::Caps = concat!(
            "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12,",
            "width=1920,height=1080,framerate=(fraction){60000/1001,30/1};",
            "video/x-raw,format=BGR,width=640,height=480,framerate=(fraction)[15/1,60/1];",
            "image/jpeg,width=(int)[320,1920],height=(int)[240,1080],framerate=(fraction)30/1"
        )
        .parse()
        .unwrap();
        let queried_ready = Arc::new(AtomicBool::new(false));
        let source = source(caps.clone(), Arc::clone(&queried_ready));
        let result = query_source(source.clone().upcast()).unwrap();
        assert!(queried_ready.load(Ordering::SeqCst));
        assert_eq!(result, caps);
        assert_eq!(source.current_state(), gst::State::Null);
        assert!(source.bus().is_none());
    }

    #[test]
    fn rejects_unbounded_empty_or_excessive_results_and_closes_after_errors() {
        gst::init().unwrap();
        let mut excessive = gst::Caps::new_empty();
        for width in 1..=MAX_CAPS_STRUCTURES + 1 {
            excessive.make_mut().append_structure(
                gst::Structure::builder("video/x-raw")
                    .field("width", width as i32)
                    .build(),
            );
        }
        for caps in [gst::Caps::new_any(), gst::Caps::new_empty(), excessive] {
            let source = source(caps, Arc::new(AtomicBool::new(false)));
            assert!(query_source(source.clone().upcast()).is_err());
            assert_eq!(source.current_state(), gst::State::Null);
            assert!(source.bus().is_none());
        }
        let missing_pad = gst::Bin::new();
        assert!(query_source(missing_pad.clone().upcast()).is_err());
        assert_eq!(missing_pad.current_state(), gst::State::Null);
        assert!(missing_pad.bus().is_none());
    }

    #[test]
    fn invalid_device_never_returns_generic_template_caps() {
        // /dev/null is a known non-V4L2 node on this Linux-only application.
        // A missing v4l2 plugin must also report failure instead of capabilities.
        let error = V4lCapture::query_capabilities(Path::new("/dev/null")).unwrap_err();
        assert!(error.to_string().contains("/dev/null"));
    }
}
