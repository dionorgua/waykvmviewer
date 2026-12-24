//! Fixed capture recipes. Device path and requested dimensions/rate are set on
//! the named elements after parsing, rather than interpolated into these strings.

use gstreamer as gst;
use std::{env, io};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackPath {
    Direct,
    Hardware,
    Software,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureFormat {
    Nv12,
    Yuyv,
    Mjpeg,
}

impl CaptureFormat {
    pub(crate) fn from_caps(caps: &gst::CapsRef) -> io::Result<Self> {
        let mode = caps
            .structure(0)
            .filter(|_| caps.is_fixed())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Capture mode requires fixed caps",
                )
            })?;
        let format = match mode.name().as_str() {
            "image/jpeg" => Some(Self::Mjpeg),
            "video/x-raw" => match mode.get::<&str>("format").ok() {
                Some("NV12") => Some(Self::Nv12),
                Some("YUY2") => Some(Self::Yuyv),
                Some("DMA_DRM") => match mode
                    .get::<&str>("drm-format")
                    .ok()
                    .and_then(|format| format.split(':').next())
                {
                    Some("NV12") => Some(Self::Nv12),
                    Some("YUYV") => Some(Self::Yuyv),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        };
        format.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                "Playback supports NV12, YUYV, and MJPEG capture",
            )
        })
    }
}

/// A capture/processing section ending just before the shared waylandsink.
/// Hardware includes conversion and, for JPEG, decoding. UI labels are undecided.
#[derive(Debug)]
pub struct PipelineRecipe {
    pub kind: PlaybackPath,
    pub format: CaptureFormat,
    pub snippet: &'static str,
}

macro_rules! recipe {
    ($kind:ident, $format:ident, $io:literal, $caps:literal $(, $processing:expr)*) => {
        PipelineRecipe {
            kind: PlaybackPath::$kind,
            format: CaptureFormat::$format,
            snippet: concat!(
                "v4l2src name=capture-source io-mode=", $io,
                " ! capsfilter name=capture-mode caps=\"", $caps, "\"",
                " ! identity name=capture-integrity drop-buffer-flags=corrupted signal-handoffs=false",
                $(" ! ", $processing),*
            ),
        }
    };
}

macro_rules! va_convert {
    () => {
        // Explicit quoted caps avoid the bin parser treating the feature's
        // colon as pipeline syntax when a shorthand filter ends the snippet.
        "vapostproc name=capture-converter disable-passthrough=true ! capsfilter caps=\"video/x-raw(memory:DMABuf),format=DMA_DRM\""
    };
}

macro_rules! va_convert_nv12 {
    () => {
        // 4:2:2 MJPEG decodes to planar Y42B. Leaving the DMA-BUF format
        // unconstrained lets the VPP select DRM_FORMAT_YUV422 tiled output,
        // which waylandsink/compositors can present with corrupted chroma.
        // Convert to NV12 in VA memory before exporting a DMA-BUF.
        "vapostproc name=capture-converter disable-passthrough=true ! capsfilter caps=\"video/x-raw(memory:VAMemory),format=NV12\" ! vapostproc name=capture-export disable-passthrough=true ! capsfilter caps=\"video/x-raw(memory:DMABuf),format=DMA_DRM\""
    };
}

macro_rules! software_convert {
    () => {
        "videoconvert"
    };
}

/// Order within a kind is table order. Exact format matches avoid trying raw
/// converters on JPEG; there is no need for an ANY entry in this initial set.
///
/// The worker validates MJPEG marker/restart structure and drops malformed 4K
/// MS2130S frames before decoding. Hardware MJPEG still uses jpegparse for the
/// parsed caps required by VA decoders; software avdec_mjpeg parses each frame
/// directly from V4L2's complete-JPEG buffers (`parsed=true`).
pub const PIPELINES: &[PipelineRecipe] = &[
    recipe!(
        Direct,
        Nv12,
        "dmabuf",
        "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12"
    ),
    recipe!(
        Direct,
        Yuyv,
        "dmabuf",
        "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=YUYV"
    ),
    recipe!(
        Hardware,
        Nv12,
        "dmabuf",
        "video/x-raw,format=NV12",
        va_convert!()
    ),
    recipe!(
        Hardware,
        Yuyv,
        "dmabuf",
        "video/x-raw,format=YUY2",
        va_convert!()
    ),
    recipe!(
        Hardware,
        Mjpeg,
        "mmap",
        "image/jpeg",
        "jpegparse name=capture-parser ! vajpegdec name=capture-decoder ! capsfilter caps=\"video/x-raw(memory:VAMemory)\"",
        va_convert_nv12!()
    ),
    recipe!(
        Software,
        Nv12,
        "mmap",
        "video/x-raw,format=NV12",
        software_convert!()
    ),
    recipe!(
        Software,
        Yuyv,
        "mmap",
        "video/x-raw,format=YUY2",
        software_convert!()
    ),
    recipe!(
        Software,
        Mjpeg,
        "mmap",
        "image/jpeg",
        "avdec_mjpeg name=capture-decoder",
        software_convert!()
    ),
];

/// Restarting iteration always tries the whole requested order; no failure cache.
pub fn recipes(
    format: CaptureFormat,
    order: &[PlaybackPath],
) -> impl Iterator<Item = &'static PipelineRecipe> + '_ {
    order.iter().flat_map(move |kind| {
        PIPELINES
            .iter()
            .filter(move |recipe| recipe.kind == *kind && recipe.format == format)
    })
}

/// Call at every playback start. Omitted kinds are never implicitly appended.
pub fn playback_order() -> io::Result<Vec<PlaybackPath>> {
    match env::var("WAYKVM_PLAYBACK") {
        Ok(value) => parse_playback_order(&value),
        Err(env::VarError::NotPresent) => parse_playback_order("direct,hardware,software"),
        Err(error) => Err(io::Error::new(io::ErrorKind::InvalidInput, error)),
    }
}

pub fn parse_playback_order(value: &str) -> io::Result<Vec<PlaybackPath>> {
    let mut order = Vec::with_capacity(3);
    for token in value.split(',').map(str::trim) {
        let kind = match token {
            "direct" => PlaybackPath::Direct,
            "hardware" => PlaybackPath::Hardware,
            "software" => PlaybackPath::Software,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Invalid WAYKVM_PLAYBACK entry {token:?}; expected direct, hardware, or software"
                    ),
                ));
            }
        };
        if order.contains(&kind) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Duplicate WAYKVM_PLAYBACK entry {token:?}"),
            ));
        }
        order.push(kind);
    }
    Ok(order)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gstreamer::{self as gst, prelude::*};

    #[test]
    fn capture_encoding_is_independent_of_memory_features() {
        gst::init().unwrap();
        for (caps, expected) in [
            ("video/x-raw,format=NV12", CaptureFormat::Nv12),
            (
                "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12",
                CaptureFormat::Nv12,
            ),
            (
                "video/x-raw(memory:DMABuf),format=YUY2",
                CaptureFormat::Yuyv,
            ),
            (
                "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=YUYV:0x0100000000000002",
                CaptureFormat::Yuyv,
            ),
            ("image/jpeg", CaptureFormat::Mjpeg),
        ] {
            assert_eq!(
                CaptureFormat::from_caps(&caps.parse::<gst::Caps>().unwrap()).unwrap(),
                expected
            );
        }
        assert!(
            CaptureFormat::from_caps(&"video/x-raw,format=BGR".parse::<gst::Caps>().unwrap())
                .is_err()
        );
    }

    #[test]
    fn recipes_follow_requested_order_and_exact_format_on_every_iteration() {
        let order = parse_playback_order(" software, direct, hardware ").unwrap();
        for _ in 0..2 {
            for format in [
                CaptureFormat::Nv12,
                CaptureFormat::Yuyv,
                CaptureFormat::Mjpeg,
            ] {
                let selected: Vec<_> = recipes(format, &order).collect();
                assert!(selected.iter().all(|recipe| recipe.format == format));
                let kinds: Vec<_> = selected.iter().map(|recipe| recipe.kind).collect();
                let expected = if format == CaptureFormat::Mjpeg {
                    vec![PlaybackPath::Software, PlaybackPath::Hardware]
                } else {
                    vec![
                        PlaybackPath::Software,
                        PlaybackPath::Direct,
                        PlaybackPath::Hardware,
                    ]
                };
                assert_eq!(kinds, expected);
            }
        }
        let forced = parse_playback_order("software").unwrap();
        assert_eq!(recipes(CaptureFormat::Mjpeg, &forced).count(), 1);
        assert_eq!(
            recipes(CaptureFormat::Mjpeg, &[PlaybackPath::Direct]).count(),
            0
        );
    }

    #[test]
    fn software_mjpeg_recipe_avoids_strict_parser() {
        for recipe in PIPELINES.iter().filter(|recipe| {
            recipe.format == CaptureFormat::Mjpeg && recipe.kind == PlaybackPath::Software
        }) {
            assert!(!recipe.snippet.contains("jpegparse"), "{}", recipe.snippet);
        }
    }

    #[test]
    fn invalid_lists_are_rejected_without_adding_defaults() {
        for value in [
            "",
            " ",
            "direct,",
            ",software",
            "direct,,software",
            "DIRECT",
            "vaapi",
            "direct,direct",
        ] {
            assert_eq!(
                parse_playback_order(value).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "{value:?}"
            );
        }
    }

    #[test]
    fn hardware_memory_caps_parse_with_complete_feature_names() {
        gst::init().unwrap();
        // End/restart the test stream at each VA element, so its input/output
        // memory caps can differ without requiring a VA plugin or driver.
        for recipe in PIPELINES
            .iter()
            .filter(|recipe| recipe.kind == PlaybackPath::Hardware)
        {
            let snippet = recipe
                .snippet
                .replace(
                    "vapostproc name=capture-converter disable-passthrough=true",
                    "fakesink fakesrc",
                )
                .replace(
                    "vapostproc name=capture-export disable-passthrough=true",
                    "fakesink fakesrc",
                )
                .replace("vajpegdec name=capture-decoder", "fakesink fakesrc");
            let section = gst::parse::bin_from_description_full(
                &snippet,
                true,
                None,
                gst::ParseFlags::FATAL_ERRORS,
            )
            .unwrap_or_else(|error| panic!("{:?}: {snippet}: {error}", recipe.format))
            .downcast::<gst::Bin>()
            .unwrap();
            let mut memory_filters = 0;
            let mut nv12_memory_filters = 0;
            for filter in section.children().into_iter().filter(|element| {
                element
                    .factory()
                    .is_some_and(|factory| factory.name() == "capsfilter")
            }) {
                let caps = filter.property::<gst::Caps>("caps");
                let features = caps.features(0).unwrap();
                let mode = caps.structure(0).unwrap();
                if features.contains("memory:DMABuf") {
                    memory_filters += 1;
                    assert_eq!(mode.get::<&str>("format").unwrap(), "DMA_DRM");
                } else if features.contains("memory:VAMemory") {
                    memory_filters += 1;
                    if mode.get::<&str>("format").ok() == Some("NV12") {
                        nv12_memory_filters += 1;
                    }
                }
            }
            assert_eq!(
                memory_filters,
                if recipe.format == CaptureFormat::Mjpeg {
                    3
                } else {
                    1
                }
            );
            assert_eq!(
                nv12_memory_filters,
                if recipe.format == CaptureFormat::Mjpeg {
                    1
                } else {
                    0
                }
            );
        }
    }

    #[test]
    fn software_snippets_process_raw_and_422_jpeg_frames() {
        gst::init().unwrap();
        for recipe in PIPELINES
            .iter()
            .filter(|recipe| recipe.kind == PlaybackPath::Software)
        {
            for output in ["video/x-raw", "video/x-raw,format=RGBx"] {
                // Replace only the capture source; run the saved caps and processing
                // snippet unchanged. No V4L device or compositor is involved.
                let source = if recipe.format == CaptureFormat::Mjpeg {
                    // V4L2 supplies parsed=true caps for complete JPEG buffers.
                    "videotestsrc num-buffers=1 ! video/x-raw,format=Y42B,width=64,height=48,framerate=30/1 ! jpegenc ! jpegparse"
                } else {
                    "videotestsrc num-buffers=1 ! video/x-raw,width=64,height=48,framerate=30/1"
                };
                let snippet =
                    recipe
                        .snippet
                        .replacen("v4l2src name=capture-source io-mode=mmap", source, 1);
                let pipeline = gst::parse::launch(&format!(
                    "{snippet} ! {output} ! fakesink name=test-output sync=false"
                ))
                .unwrap()
                .downcast::<gst::Pipeline>()
                .unwrap();
                let started = pipeline.set_state(gst::State::Playing);
                let message = pipeline.bus().unwrap().timed_pop_filtered(
                    gst::ClockTime::from_seconds(5),
                    &[gst::MessageType::Eos, gst::MessageType::Error],
                );
                let caps = pipeline
                    .by_name("test-output")
                    .unwrap()
                    .static_pad("sink")
                    .unwrap()
                    .current_caps();
                pipeline.set_state(gst::State::Null).unwrap();
                started.unwrap();
                let message = message.expect("Synthetic software pipeline did not finish");
                assert!(
                    matches!(message.view(), gst::MessageView::Eos(_)),
                    "{message:?}"
                );
                let caps = caps.unwrap();
                assert!(caps.is_subset(&output.parse::<gst::Caps>().unwrap()));
                let mode = caps.structure(0).unwrap();
                assert_eq!(mode.get::<i32>("width").unwrap(), 64);
                assert_eq!(mode.get::<i32>("height").unwrap(), 48);
                assert_eq!(
                    mode.get::<gst::Fraction>("framerate").unwrap(),
                    gst::Fraction::new(30, 1)
                );
            }
        }
    }
}
