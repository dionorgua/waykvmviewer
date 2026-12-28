//! Shared capture format classification and consumer processing profiles.
//!
//! Playback recipes, screenshots, and future recording/remote consumers use the
//! same raw format vocabulary and processing knowledge. Presentation policy and
//! pipeline lifecycle remain with each consumer.

use gstreamer as gst;
use std::fmt;

/// Software JPEG decoder already required by the Software MJPEG playback recipe.
pub(crate) const SOFTWARE_JPEG_DECODER: &str = "avdec_mjpeg";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureFormat {
    Nv12,
    Yuyv,
    Mjpeg,
}

impl fmt::Display for CaptureFormat {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Nv12 => "NV12",
            Self::Yuyv => "YUYV",
            Self::Mjpeg => "MJPEG",
        })
    }
}

impl CaptureFormat {
    /// Classify fixed capture caps from a source pad or capture configuration.
    pub fn from_caps(caps: &gst::CapsRef) -> std::io::Result<Self> {
        let mode = caps
            .structure(0)
            .filter(|_| caps.is_fixed())
            .ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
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
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "Playback supports NV12, YUYV, and MJPEG capture",
            )
        })
    }

    /// Capture input mode and caps used by generated Hardware recipes.
    pub(crate) const fn hardware_input(self) -> (&'static str, &'static str) {
        match self {
            Self::Nv12 => ("dmabuf", "video/x-raw,format=NV12"),
            Self::Yuyv => ("dmabuf", "video/x-raw,format=YUY2"),
            Self::Mjpeg => ("mmap", "image/jpeg"),
        }
    }
}

/// What a tapped buffer contains and how it is stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameKind {
    Nv12DmaBuf,
    Nv12System,
    Yuy2DmaBuf,
    Yuy2System,
    Jpeg,
}

impl FrameKind {
    /// Classify fixed capture caps at `capture-integrity:src`.
    pub fn from_caps(caps: &gst::CapsRef) -> Option<Self> {
        let mode = caps.structure(0)?;
        match mode.name().as_str() {
            "image/jpeg" => Some(Self::Jpeg),
            "video/x-raw" => {
                let format = mode.get::<&str>("format").ok()?;
                let dmabuf = caps
                    .features(0)
                    .is_some_and(|features| features.contains("memory:DMABuf"));
                match (format, dmabuf) {
                    ("DMA_DRM", true) => {
                        match mode.get::<&str>("drm-format").ok()?.split(':').next()? {
                            "NV12" => Some(Self::Nv12DmaBuf),
                            "YUYV" => Some(Self::Yuy2DmaBuf),
                            _ => None,
                        }
                    }
                    ("NV12", false) => Some(Self::Nv12System),
                    ("YUY2", false) => Some(Self::Yuy2System),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub const fn storage(self) -> FrameStorage {
        self.profile().storage
    }

    pub const fn capture_format(self) -> CaptureFormat {
        self.profile().format
    }

    pub const fn profile(self) -> &'static FrameFormatProfile {
        match self {
            Self::Nv12DmaBuf => &NV12_DMABUF_PROFILE,
            Self::Nv12System => &NV12_SYSTEM_PROFILE,
            Self::Yuy2DmaBuf => &YUY2_DMABUF_PROFILE,
            Self::Yuy2System => &YUY2_SYSTEM_PROFILE,
            Self::Jpeg => &JPEG_PROFILE,
        }
    }
}

/// Raw data layout of a tapped frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameStorage {
    Nv12Planes,
    Yuy2Pack,
    Jpeg,
}

/// Processing needed to turn a copied raw frame into a video-capable stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameProcessing {
    /// Raw video is converted with `videoconvert`.
    RawVideo,
    /// Parse and decode compressed JPEG, then convert.
    JpegDecode {
        parser: &'static str,
        decoder: &'static str,
    },
}

/// Consumer-neutral profile for one raw frame kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameFormatProfile {
    pub kind: FrameKind,
    pub format: CaptureFormat,
    pub storage: FrameStorage,
    pub processing: FrameProcessing,
}

static NV12_DMABUF_PROFILE: FrameFormatProfile = FrameFormatProfile {
    kind: FrameKind::Nv12DmaBuf,
    format: CaptureFormat::Nv12,
    storage: FrameStorage::Nv12Planes,
    processing: FrameProcessing::RawVideo,
};
static NV12_SYSTEM_PROFILE: FrameFormatProfile = FrameFormatProfile {
    kind: FrameKind::Nv12System,
    format: CaptureFormat::Nv12,
    storage: FrameStorage::Nv12Planes,
    processing: FrameProcessing::RawVideo,
};
static YUY2_DMABUF_PROFILE: FrameFormatProfile = FrameFormatProfile {
    kind: FrameKind::Yuy2DmaBuf,
    format: CaptureFormat::Yuyv,
    storage: FrameStorage::Yuy2Pack,
    processing: FrameProcessing::RawVideo,
};
static YUY2_SYSTEM_PROFILE: FrameFormatProfile = FrameFormatProfile {
    kind: FrameKind::Yuy2System,
    format: CaptureFormat::Yuyv,
    storage: FrameStorage::Yuy2Pack,
    processing: FrameProcessing::RawVideo,
};
static JPEG_PROFILE: FrameFormatProfile = FrameFormatProfile {
    kind: FrameKind::Jpeg,
    format: CaptureFormat::Mjpeg,
    storage: FrameStorage::Jpeg,
    processing: FrameProcessing::JpegDecode {
        parser: "jpegparse",
        decoder: SOFTWARE_JPEG_DECODER,
    },
};

/// Complete raw format profile table used by completeness tests and consumers.
pub static FRAME_FORMATS: &[FrameFormatProfile] = &[
    NV12_DMABUF_PROFILE,
    NV12_SYSTEM_PROFILE,
    YUY2_DMABUF_PROFILE,
    YUY2_SYSTEM_PROFILE,
    JPEG_PROFILE,
];

pub fn frame_profiles() -> &'static [FrameFormatProfile] {
    FRAME_FORMATS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caps(text: &str) -> gst::Caps {
        gst::init().unwrap();
        text.parse().unwrap()
    }

    #[test]
    fn capture_formats_classify_raw_and_encoded_caps() {
        for (text, expected) in [
            ("video/x-raw,format=NV12", CaptureFormat::Nv12),
            (
                "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12",
                CaptureFormat::Nv12,
            ),
            (
                "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=YUYV:0x0100000000000002",
                CaptureFormat::Yuyv,
            ),
            ("image/jpeg", CaptureFormat::Mjpeg),
        ] {
            assert_eq!(
                CaptureFormat::from_caps(&caps(text)).unwrap(),
                expected,
                "{text}"
            );
        }
        assert!(CaptureFormat::from_caps(&caps("video/x-raw,format=BGR")).is_err());
    }

    #[test]
    fn frame_kind_classifies_capture_caps() {
        assert_eq!(
            FrameKind::from_caps(&caps(
                "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12,width=1920,height=1080"
            )),
            Some(FrameKind::Nv12DmaBuf)
        );
        assert_eq!(
            FrameKind::from_caps(&caps("video/x-raw,format=NV12,width=1920,height=1080")),
            Some(FrameKind::Nv12System)
        );
        assert_eq!(
            FrameKind::from_caps(&caps(
                "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=YUYV,width=1920,height=1080"
            )),
            Some(FrameKind::Yuy2DmaBuf)
        );
        assert_eq!(
            FrameKind::from_caps(&caps("video/x-raw,format=YUY2,width=1920,height=1080")),
            Some(FrameKind::Yuy2System)
        );
        assert_eq!(
            FrameKind::from_caps(&caps("image/jpeg,width=1920,height=1080")),
            Some(FrameKind::Jpeg)
        );
        assert_eq!(
            FrameKind::from_caps(&caps("video/x-raw,format=RGB,width=1920,height=1080")),
            None
        );
    }

    #[test]
    fn profiles_cover_every_frame_kind_and_capture_format() {
        let kinds = [
            FrameKind::Nv12DmaBuf,
            FrameKind::Nv12System,
            FrameKind::Yuy2DmaBuf,
            FrameKind::Yuy2System,
            FrameKind::Jpeg,
        ];
        for kind in kinds {
            let profile = kind.profile();
            assert_eq!(profile.kind, kind);
            assert_eq!(profile.storage, kind.storage());
            assert_eq!(profile.format, kind.capture_format());
            assert!(frame_profiles().contains(profile));
        }
        for format in [
            CaptureFormat::Nv12,
            CaptureFormat::Yuyv,
            CaptureFormat::Mjpeg,
        ] {
            assert!(
                frame_profiles()
                    .iter()
                    .any(|profile| profile.format == format),
                "no frame profiles for {format}"
            );
        }
        assert_eq!(
            FrameKind::Jpeg.profile().processing,
            FrameProcessing::JpegDecode {
                parser: "jpegparse",
                decoder: SOFTWARE_JPEG_DECODER
            }
        );
        for kind in kinds.iter().filter(|kind| **kind != FrameKind::Jpeg) {
            assert_eq!(kind.profile().processing, FrameProcessing::RawVideo);
        }
    }
}
