use super::permission_denied;
use crate::device::{Device, Subsystem, UsbId};
use gstreamer::{self as gst, prelude::*};
use std::{io, path::Path};
use wayland_video::gst_resource_error_kind;

const MAX_CAPS_STRUCTURES: usize = 4096;

struct SupportedDevice {
    usb_id: UsbId,
    name: &'static str,
    /// Preferred link rate, not an admission check for slower links.
    preferred_usb_link_speed_kbps: u32,
}

const SUPPORTED_DEVICES: &[SupportedDevice] = &[
    SupportedDevice {
        usb_id: UsbId {
            vendor_id: 0x534d,
            product_id: 0x2109,
        },
        name: "MS2109",
        preferred_usb_link_speed_kbps: 480_000,
    },
    SupportedDevice {
        usb_id: UsbId {
            vendor_id: 0x345f,
            product_id: 0x2109,
        },
        name: "MS2109S",
        preferred_usb_link_speed_kbps: 480_000,
    },
    SupportedDevice {
        usb_id: UsbId {
            vendor_id: 0x345f,
            product_id: 0x2130,
        },
        name: "MS2130",
        preferred_usb_link_speed_kbps: 5_000_000,
    },
    SupportedDevice {
        usb_id: UsbId {
            vendor_id: 0x345f,
            product_id: 0x2132,
        },
        name: "MS2130S",
        preferred_usb_link_speed_kbps: 5_000_000,
    },
];

/// V4L capture matching and synchronous capability queries.
pub struct V4lCapture;

impl V4lCapture {
    /// Returns all compatible video candidates from a capture-filtered inventory.
    /// The application will select a candidate and handle ambiguity.
    pub fn find(devices: &[Device]) -> Vec<&Device> {
        devices
            .iter()
            .filter(|device| Self::supported_device(device).is_some())
            .collect()
    }

    /// Preferred link rate for this supported capture device, selected by USB ID.
    /// Slower links may still expose usable modes.
    pub fn preferred_usb_link_speed_kbps(device: &Device) -> Option<u32> {
        Self::supported_device(device).map(|supported| supported.preferred_usb_link_speed_kbps)
    }

    /// Backend model name for a supported capture endpoint.
    pub fn display_name(device: &Device) -> Option<&'static str> {
        Self::supported_device(device).map(|supported| supported.name)
    }

    fn supported_device(device: &Device) -> Option<&'static SupportedDevice> {
        if device.subsystem != Subsystem::Video4Linux {
            return None;
        }
        let usb_id = device.usb_id()?;
        SUPPORTED_DEVICES
            .iter()
            .find(|supported| supported.usb_id == usb_id)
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
            if permission_denied(path).is_some() {
                io::Error::new(io::ErrorKind::PermissionDenied, error.to_string())
            } else {
                error
            }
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
    let failure = source.bus().and_then(|bus| {
        bus.iter()
            .take(32)
            .find_map(|message| match message.view() {
                gst::MessageView::Error(error) => Some((
                    error
                        .error()
                        .kind::<gst::ResourceError>()
                        .map_or(io::ErrorKind::Other, gst_resource_error_kind),
                    error.error().to_string(),
                )),
                _ => None,
            })
    });
    match failure {
        Some((kind, detail)) => io::Error::new(kind, detail),
        None => io::Error::other(fallback.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_CAPS_STRUCTURES, V4lCapture, query_source};
    use crate::device::{Device, Subsystem, UsbId, UsbIdentity};
    use gstreamer::{self as gst, prelude::*};
    use std::{
        path::Path,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    #[test]
    fn preferred_speed_uses_capture_identity_independently_of_negotiated_speed() {
        let mut device = Device {
            subsystem: Subsystem::Video4Linux,
            devnode: "/dev/video0".into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                },
                syspath: "/sys/devices/test-usb".into(),
                link_speed_kbps: None,
            }),
            name: None,
        };
        for speed in [None, Some(480_000), Some(5_000_000)] {
            device.usb.as_mut().unwrap().link_speed_kbps = speed;
            assert_eq!(
                V4lCapture::preferred_usb_link_speed_kbps(&device),
                Some(5_000_000)
            );
        }
        for subsystem in [Subsystem::Hidraw, Subsystem::Tty, Subsystem::Input] {
            device.subsystem = subsystem;
            assert_eq!(V4lCapture::preferred_usb_link_speed_kbps(&device), None);
        }
        device.subsystem = Subsystem::Video4Linux;
        device.usb.as_mut().unwrap().id.product_id = 0xffff;
        assert_eq!(V4lCapture::preferred_usb_link_speed_kbps(&device), None);
        device.usb.as_mut().unwrap().id.product_id = 0x2132;
        device.usb.as_mut().unwrap().id.vendor_id = 0xffff;
        assert_eq!(V4lCapture::preferred_usb_link_speed_kbps(&device), None);
    }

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
    fn supported_capture_endpoints_have_backend_names() {
        for (vendor_id, product_id, expected) in [
            (0x534d, 0x2109, "MS2109"),
            (0x345f, 0x2109, "MS2109S"),
            (0x345f, 0x2130, "MS2130"),
            (0x345f, 0x2132, "MS2130S"),
        ] {
            let device = Device {
                subsystem: Subsystem::Video4Linux,
                devnode: "/dev/video0".into(),
                usb: Some(UsbIdentity {
                    id: UsbId {
                        vendor_id,
                        product_id,
                    },
                    syspath: "/sys/test".into(),
                    link_speed_kbps: None,
                }),
                name: None,
            };
            assert_eq!(V4lCapture::display_name(&device), Some(expected));
        }
    }

    #[test]
    fn invalid_device_never_returns_generic_template_caps() {
        // /dev/null is a known non-V4L2 node on this Linux-only application.
        // A missing v4l2 plugin must also report failure instead of capabilities.
        let error = V4lCapture::query_capabilities(Path::new("/dev/null")).unwrap_err();
        assert!(!error.to_string().is_empty());
    }
}
