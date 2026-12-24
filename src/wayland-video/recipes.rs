//! Capture recipes. Device path and requested dimensions/rate are set on
//! the named elements after parsing, rather than interpolated into these strings.

use crate::LOG_TARGET;
use gstreamer as gst;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    fmt, io,
    path::{Path, PathBuf},
};

/// DRM format modifier value meaning the effective modifier is implicit.
pub const DRM_FORMAT_MOD_INVALID: u64 = (1 << 56) - 1;

/// DRM format fourcc and modifier pair used by DMA-BUF caps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct DmabufFormat {
    pub format: u32,
    pub modifier: u64,
}

/// Compositor-advertised DMA-BUF format sets.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct CompositorDmabufFormats {
    /// Formats for the compositor-preferred device/tranches, in preference order.
    pub preferred: Vec<DmabufFormat>,
    /// All formats advertised by any tranche, used for compatibility checks.
    pub supported: Vec<DmabufFormat>,
}

impl DmabufFormat {
    /// Parses GStreamer's `drm-format` string form (`FOURCC` or
    /// `FOURCC:0xMODIFIER`).
    pub fn from_gst_drm_format(value: &str) -> Option<Self> {
        let (fourcc, modifier) = match value.split_once(':') {
            Some((fourcc, modifier)) => (fourcc, Some(modifier)),
            None => (value, None),
        };
        let bytes: [u8; 4] = fourcc.as_bytes().try_into().ok()?;
        let format = u32::from_le_bytes(bytes);
        let modifier = match modifier {
            None => 0,
            Some(value) => {
                let digits = value
                    .strip_prefix("0x")
                    .or_else(|| value.strip_prefix("0X"))?;
                u64::from_str_radix(digits, 16).ok()?
            }
        };
        Some(Self { format, modifier })
    }

    pub fn gst_drm_format(self) -> Option<String> {
        let bytes = self.format.to_le_bytes();
        if !bytes.iter().all(|byte| byte.is_ascii_graphic()) {
            return None;
        }
        let fourcc = std::str::from_utf8(&bytes).ok()?;
        if self.modifier == 0 {
            Some(fourcc.to_owned())
        } else {
            Some(format!("{fourcc}:0x{:016x}", self.modifier))
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlaybackPath {
    Direct,
    Hardware,
    Software,
}

/// Default order tried for every playback start/restart.
pub const DEFAULT_PLAYBACK_ORDER: &[PlaybackPath] = &[
    PlaybackPath::Direct,
    PlaybackPath::Hardware,
    PlaybackPath::Software,
];

/// Per-GPU VA-API facts consumed by capability-based recipe generation.
/// Decoder and encoder maps use codec names as keys and GStreamer element
/// factory names as values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GpuPipelineCapabilities {
    pub render_node: PathBuf,
    /// Raw inventory display name for diagnostics/UI; not a stable identity.
    pub gpu_name: Option<String>,
    /// Linux `dev_t` values of DRM nodes backed by this GPU, including primary
    /// and render nodes, for mapping compositor feedback.
    pub device_numbers: Vec<u64>,
    pub decoders: BTreeMap<String, String>,
    pub encoders: BTreeMap<String, String>,
    pub postproc: Option<PostprocPipelineCapabilities>,
}

/// VA postprocessor factory and its supported output memory modes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostprocPipelineCapabilities {
    pub factory: String,
    pub dmabuf_output: bool,
    /// Concrete DRM format+modifier pairs advertised for DMA-BUF output.
    pub dmabuf_formats: Vec<DmabufFormat>,
    pub system_bgra_output: bool,
}

/// GPU selection and capability snapshot supplied to Player.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct GpuPlaybackConfig {
    /// Explicit --gpu override render node, or None for automatic selection.
    pub selected_render_node: Option<PathBuf>,
    /// Candidate GPUs in preference order.
    pub capabilities: Vec<GpuPipelineCapabilities>,
    /// Compositor-advertised DMA-BUF formats/modifiers, or None when feedback
    /// is unavailable.
    pub compositor_formats: Option<CompositorDmabufFormats>,
}

impl GpuPlaybackConfig {
    /// Put a compositor-preferred GPU first while preserving the remaining order.
    /// Explicit `--gpu` selection is strict and ignores compositor preference.
    pub fn with_preferred_gpu(&self, preferred: Option<&Path>) -> Self {
        let mut config = self.clone();
        if config.selected_render_node.is_some() {
            return config;
        }
        if let Some(preferred) = preferred
            && let Some(index) = config
                .capabilities
                .iter()
                .position(|capability| capability.render_node == preferred)
        {
            let capability = config.capabilities.remove(index);
            config.capabilities.insert(0, capability);
        }
        config
    }

    /// Attach compositor-advertised DMA-BUF formats for output compatibility.
    pub fn with_compositor_formats(&self, formats: Option<&CompositorDmabufFormats>) -> Self {
        let mut config = self.clone();
        config.compositor_formats = formats.cloned();
        config
    }
}

/// Hardware recipe output memory mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareOutput {
    Dmabuf,
    SystemBgra,
}

impl HardwareOutput {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Dmabuf => "DMA_DRM",
            Self::SystemBgra => "system BGRA",
        }
    }

    pub const fn ui_label(self) -> &'static str {
        match self {
            Self::Dmabuf => "DMA-BUF",
            Self::SystemBgra => "copy",
        }
    }
}

/// Accelerator backend for a generated Hardware recipe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HardwareBackend {
    VaApi,
}

impl HardwareBackend {
    pub const fn label(self) -> &'static str {
        match self {
            Self::VaApi => "VA-API",
        }
    }
}

/// Selected Hardware path metadata reported to UI and logs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HardwarePlayback {
    pub gpu: PathBuf,
    pub gpu_name: Option<String>,
    pub backend: HardwareBackend,
    pub output: HardwareOutput,
}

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
/// Hardware includes conversion and, for JPEG, decoding.
#[derive(Debug, Clone)]
pub struct PipelineRecipe {
    pub kind: PlaybackPath,
    pub format: CaptureFormat,
    pub snippet: Cow<'static, str>,
    /// Generated Hardware metadata; None for static paths.
    pub hardware: Option<HardwarePlayback>,
}

macro_rules! recipe {
    ($kind:ident, $format:ident, $io:literal, $caps:literal $(, $processing:expr)*) => {
        PipelineRecipe {
            kind: PlaybackPath::$kind,
            format: CaptureFormat::$format,
            snippet: Cow::Borrowed(concat!(
                "v4l2src name=capture-source io-mode=", $io,
                " ! capsfilter name=capture-mode caps=\"", $caps, "\"",
                " ! identity name=capture-integrity drop-buffer-flags=corrupted signal-handoffs=false",
                $(" ! ", $processing),*
            )),
            hardware: None,
        }
    };
}

macro_rules! software_convert {
    () => {
        "videoconvert"
    };
}

/// Static non-Hardware recipes in table order. Hardware recipes are generated
/// per GPU so unsupported codecs and output memory modes are never attempted.
///
/// The worker validates MJPEG marker/restart structure and drops malformed 4K
/// MS2130S frames before decoding. Hardware MJPEG uses jpegparse for the parsed
/// caps required by VA decoders; software avdec_mjpeg parses each frame directly
/// from V4L2's complete-JPEG buffers (`parsed=true`).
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
/// Hardware candidates are filtered by GPU capabilities and, for an explicit
/// --gpu selection, restricted to that render node.
pub fn recipes(
    format: CaptureFormat,
    order: &[PlaybackPath],
    gpu: &GpuPlaybackConfig,
) -> Vec<PipelineRecipe> {
    let compositor_formats = gpu.compositor_formats.as_ref().map_or_else(
        || "unavailable".into(),
        |formats| {
            format!(
                "preferred={}, supported={}",
                formats.preferred.len(),
                formats.supported.len()
            )
        },
    );
    log::debug!(
        target: LOG_TARGET,
        "Generating playback recipes: format={format}, order={order:?}, selected_gpu={:?}, hardware_gpus={}, compositor_formats={compositor_formats}",
        gpu.selected_render_node,
        gpu.capabilities.len(),
    );
    log::trace!(
        target: LOG_TARGET,
        "Playback recipe inputs for {format}: gpu_capabilities={gpu:?}"
    );
    let mut selected = Vec::new();
    for kind in order {
        match kind {
            PlaybackPath::Hardware => selected.extend(hardware_recipes(format, gpu)),
            PlaybackPath::Direct | PlaybackPath::Software => selected.extend(
                PIPELINES
                    .iter()
                    .filter(|recipe| recipe.kind == *kind && recipe.format == format)
                    .cloned(),
            ),
        }
    }
    let candidates = selected
        .iter()
        .map(|recipe| {
            let hardware = recipe
                .hardware
                .as_ref()
                .map(|hardware| format!("({},{})", hardware.gpu.display(), hardware.output.label()))
                .unwrap_or_default();
            format!("{:?}{hardware}", recipe.kind)
        })
        .collect::<Vec<_>>();
    log::info!(
        target: LOG_TARGET,
        "Playback recipes for {format}: order={order:?}, selected_gpu={}, candidates={candidates:?}",
        gpu.selected_render_node
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "auto".into()),
    );
    selected
}

fn hardware_recipes(format: CaptureFormat, gpu: &GpuPlaybackConfig) -> Vec<PipelineRecipe> {
    let mut selected = Vec::new();
    let mut seen = BTreeSet::new();
    if gpu.capabilities.is_empty() {
        log::info!(
            target: LOG_TARGET,
            "Hardware candidates for {format}: none (no VA-API GPU capabilities discovered)"
        );
        return selected;
    }
    if let Some(selected_node) = &gpu.selected_render_node
        && !gpu
            .capabilities
            .iter()
            .any(|capabilities| &capabilities.render_node == selected_node)
    {
        log::info!(
            target: LOG_TARGET,
            "Hardware candidates for {format}: none (selected GPU {} is absent from capability inventory)",
            selected_node.display(),
        );
        return selected;
    }
    for capabilities in &gpu.capabilities {
        if gpu
            .selected_render_node
            .as_ref()
            .is_some_and(|selected| selected != &capabilities.render_node)
        {
            log::debug!(
                target: LOG_TARGET,
                "Skipping GPU {} for {format}: explicit --gpu selects {}",
                capabilities.render_node.display(),
                gpu.selected_render_node.as_ref().unwrap().display(),
            );
            continue;
        }
        if !seen.insert(capabilities.render_node.clone()) {
            log::debug!(
                target: LOG_TARGET,
                "Skipping duplicate GPU capability entry {} for {format}",
                capabilities.render_node.display(),
            );
            continue;
        }
        let Some(postproc) = capabilities.postproc.as_ref() else {
            log::info!(
                target: LOG_TARGET,
                "Skipping Hardware {format} on {}: no VA postprocessor",
                capabilities.render_node.display(),
            );
            continue;
        };
        if !valid_factory_name(&postproc.factory) {
            log::info!(
                target: LOG_TARGET,
                "Skipping Hardware {format} on {}: invalid postprocessor factory name {:?}",
                capabilities.render_node.display(),
                postproc.factory,
            );
            continue;
        }
        let dmabuf_format = match &gpu.compositor_formats {
            Some(compositor_formats) => {
                compatible_dmabuf_format(&compositor_formats.preferred, &postproc.dmabuf_formats)
                    .or_else(|| {
                        compatible_dmabuf_format(
                            &compositor_formats.supported,
                            &postproc.dmabuf_formats,
                        )
                    })
            }
            None => None,
        };
        let dmabuf_enabled =
            postproc.dmabuf_output && (gpu.compositor_formats.is_none() || dmabuf_format.is_some());
        if postproc.dmabuf_output && gpu.compositor_formats.is_some() && dmabuf_format.is_none() {
            log::info!(
                target: LOG_TARGET,
                "Skipping Hardware {format} DMA-BUF on {}: no compatible compositor format/modifier",
                capabilities.render_node.display(),
            );
        }
        let mut outputs = Vec::new();
        if dmabuf_enabled {
            outputs.push(HardwareOutput::Dmabuf);
        }
        if postproc.system_bgra_output {
            outputs.push(HardwareOutput::SystemBgra);
        }
        if outputs.is_empty() {
            log::info!(
                target: LOG_TARGET,
                "Skipping Hardware {format} on {}: postprocessor {} has no compatible output mode",
                capabilities.render_node.display(),
                postproc.factory,
            );
            continue;
        }
        if format == CaptureFormat::Mjpeg {
            match capabilities.decoders.get("jpeg") {
                None => {
                    log::info!(
                        target: LOG_TARGET,
                        "Skipping Hardware {format} on {}: no VA JPEG decoder",
                        capabilities.render_node.display(),
                    );
                    continue;
                }
                Some(decoder) if !valid_factory_name(decoder) => {
                    log::info!(
                        target: LOG_TARGET,
                        "Skipping Hardware {format} on {}: invalid JPEG decoder factory name {decoder:?}",
                        capabilities.render_node.display(),
                    );
                    continue;
                }
                Some(_) => {}
            }
        }
        let decoder = (format == CaptureFormat::Mjpeg)
            .then(|| capabilities.decoders.get("jpeg").map(String::as_str))
            .flatten()
            .unwrap_or("none");
        for output in outputs {
            match hardware_recipe(format, capabilities, output, dmabuf_format) {
                Ok(recipe) => {
                    let dmabuf_format = match (output, dmabuf_format) {
                        (HardwareOutput::Dmabuf, Some(format)) => format
                            .gst_drm_format()
                            .unwrap_or_else(|| format!("0x{:08x}", format.format)),
                        (HardwareOutput::Dmabuf, None) => "negotiated".into(),
                        (HardwareOutput::SystemBgra, _) => "system".into(),
                    };
                    log::info!(
                        target: LOG_TARGET,
                        "Hardware candidate for {format}: GPU={}, postproc={}, output={}, drm_format={dmabuf_format}, jpeg_decoder={decoder}",
                        capabilities.render_node.display(),
                        postproc.factory,
                        output.label(),
                    );
                    selected.push(recipe);
                }
                Err(reason) => {
                    log::info!(
                        target: LOG_TARGET,
                        "Skipping Hardware {format} on {}: {reason}",
                        capabilities.render_node.display(),
                    );
                }
            }
        }
    }
    selected
}

fn compatible_dmabuf_format(
    compositor: &[DmabufFormat],
    postproc: &[DmabufFormat],
) -> Option<DmabufFormat> {
    compositor.iter().find_map(|advertised| {
        postproc.iter().copied().find(|supported| {
            supported.format == advertised.format && supported.modifier == advertised.modifier
        })
    })
}

fn hardware_recipe(
    format: CaptureFormat,
    gpu: &GpuPipelineCapabilities,
    output: HardwareOutput,
    dmabuf_format: Option<DmabufFormat>,
) -> Result<PipelineRecipe, String> {
    let postproc = gpu
        .postproc
        .as_ref()
        .ok_or_else(|| "no VA postprocessor".to_string())?;
    if !valid_factory_name(&postproc.factory) {
        return Err(format!(
            "invalid postprocessor factory name {:?}",
            postproc.factory
        ));
    }
    let dmabuf_caps = match output {
        HardwareOutput::Dmabuf => {
            if !postproc.dmabuf_output {
                return Err(format!(
                    "postprocessor {} does not advertise {} output",
                    postproc.factory,
                    output.label()
                ));
            }
            match dmabuf_format {
                Some(format) => format!(
                    "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format={}",
                    format
                        .gst_drm_format()
                        .ok_or_else(|| "invalid DRM format for DMA-BUF output".to_string())?
                ),
                None => "video/x-raw(memory:DMABuf),format=DMA_DRM".into(),
            }
        }
        HardwareOutput::SystemBgra => {
            if !postproc.system_bgra_output {
                return Err(format!(
                    "postprocessor {} does not advertise {} output",
                    postproc.factory,
                    output.label()
                ));
            }
            "video/x-raw,format=BGRA".into()
        }
    };
    let (io_mode, input_caps) = match format {
        CaptureFormat::Nv12 => ("dmabuf", "video/x-raw,format=NV12"),
        CaptureFormat::Yuyv => ("dmabuf", "video/x-raw,format=YUY2"),
        CaptureFormat::Mjpeg => ("mmap", "image/jpeg"),
    };
    let postproc_name = &postproc.factory;
    let processing = match (format, output) {
        (CaptureFormat::Mjpeg, HardwareOutput::Dmabuf) => {
            let decoder = gpu
                .decoders
                .get("jpeg")
                .ok_or_else(|| "no VA JPEG decoder".to_string())?;
            if !valid_factory_name(decoder) {
                return Err(format!("invalid JPEG decoder factory name {decoder:?}"));
            }
            format!(
                "jpegparse name=capture-parser ! {decoder} name=capture-decoder ! capsfilter caps=\"video/x-raw(memory:VAMemory)\" ! {postproc_name} name=capture-converter disable-passthrough=true ! capsfilter caps=\"video/x-raw(memory:VAMemory),format=NV12\" ! {postproc_name} name=capture-export disable-passthrough=true ! capsfilter caps=\"{dmabuf_caps}\""
            )
        }
        (CaptureFormat::Mjpeg, HardwareOutput::SystemBgra) => {
            let decoder = gpu
                .decoders
                .get("jpeg")
                .ok_or_else(|| "no VA JPEG decoder".to_string())?;
            if !valid_factory_name(decoder) {
                return Err(format!("invalid JPEG decoder factory name {decoder:?}"));
            }
            format!(
                "jpegparse name=capture-parser ! {decoder} name=capture-decoder ! capsfilter caps=\"video/x-raw(memory:VAMemory)\" ! {postproc_name} name=capture-converter disable-passthrough=true ! capsfilter caps=\"{dmabuf_caps}\""
            )
        }
        (_, HardwareOutput::Dmabuf) => format!(
            "{postproc_name} name=capture-converter disable-passthrough=true ! capsfilter caps=\"{dmabuf_caps}\""
        ),
        (_, HardwareOutput::SystemBgra) => format!(
            "{postproc_name} name=capture-converter disable-passthrough=true ! capsfilter caps=\"{dmabuf_caps}\""
        ),
    };
    Ok(PipelineRecipe {
        kind: PlaybackPath::Hardware,
        format,
        snippet: Cow::Owned(format!(
            "v4l2src name=capture-source io-mode={io_mode} ! capsfilter name=capture-mode caps=\"{input_caps}\" ! identity name=capture-integrity drop-buffer-flags=corrupted signal-handoffs=false ! {processing}"
        )),
        hardware: Some(HardwarePlayback {
            gpu: gpu.render_node.clone(),
            gpu_name: gpu.gpu_name.clone(),
            backend: HardwareBackend::VaApi,
            output,
        }),
    })
}

fn valid_factory_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Parses a comma-separated ordered list of playback paths.
/// Omitted paths are never implicitly appended.
pub fn parse_playback_order(value: &str) -> io::Result<Vec<PlaybackPath>> {
    let mut order = Vec::with_capacity(3);
    for token in value.split(',').map(str::trim) {
        let kind = match token {
            "offload" => PlaybackPath::Direct,
            "hardware" => PlaybackPath::Hardware,
            "software" => PlaybackPath::Software,
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "Invalid playback path entry {token:?}; expected offload, hardware, or software"
                    ),
                ));
            }
        };
        if order.contains(&kind) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("Duplicate playback path entry {token:?}"),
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

    fn gpu_caps(
        render_node: &str,
        postproc: &str,
        dmabuf_output: bool,
        system_bgra_output: bool,
        jpeg_decoder: Option<&str>,
    ) -> GpuPipelineCapabilities {
        GpuPipelineCapabilities {
            render_node: render_node.into(),
            gpu_name: Some("Test GPU".into()),
            device_numbers: Vec::new(),
            decoders: jpeg_decoder
                .map(|factory| BTreeMap::from([("jpeg".into(), factory.into())]))
                .unwrap_or_default(),
            encoders: BTreeMap::new(),
            postproc: Some(PostprocPipelineCapabilities {
                factory: postproc.into(),
                dmabuf_output,
                dmabuf_formats: Vec::new(),
                system_bgra_output,
            }),
        }
    }

    fn feedback_formats(formats: Vec<DmabufFormat>) -> Option<CompositorDmabufFormats> {
        Some(CompositorDmabufFormats {
            supported: formats.clone(),
            preferred: formats,
        })
    }

    fn test_gpu_config() -> GpuPlaybackConfig {
        GpuPlaybackConfig {
            selected_render_node: None,
            compositor_formats: None,
            capabilities: vec![gpu_caps(
                "/dev/dri/renderD128",
                "vapostproc",
                true,
                true,
                Some("vajpegdec"),
            )],
        }
    }

    #[test]
    fn parses_and_formats_gst_drm_format_strings() {
        let format = DmabufFormat::from_gst_drm_format("NV12").unwrap();
        assert_eq!(format.format, u32::from_le_bytes(*b"NV12"));
        assert_eq!(format.modifier, 0);
        assert_eq!(format.gst_drm_format().as_deref(), Some("NV12"));

        let tiled = DmabufFormat::from_gst_drm_format("NV12:0x0100000000000002").unwrap();
        assert_eq!(tiled.modifier, 0x0100_0000_0000_0002);
        assert_eq!(
            tiled.gst_drm_format().as_deref(),
            Some("NV12:0x0100000000000002")
        );
        assert!(DmabufFormat::from_gst_drm_format("NV12:bad").is_none());
    }

    #[test]
    fn offload_remains_candidate_when_parent_feedback_lacks_capture_format() {
        let nv12_tiled = DmabufFormat::from_gst_drm_format("NV12:0x0100000000000002").unwrap();
        let mut gpu = test_gpu_config();
        gpu.compositor_formats = feedback_formats(vec![nv12_tiled]);
        for format in [CaptureFormat::Nv12, CaptureFormat::Yuyv] {
            let selected = recipes(format, &[PlaybackPath::Direct], &gpu);
            assert_eq!(selected.len(), 1);
            assert_eq!(selected[0].kind, PlaybackPath::Direct);
        }
    }

    #[test]
    fn matched_compositor_formats_constrain_or_skip_dmabuf_output() {
        let nv12_linear = DmabufFormat::from_gst_drm_format("NV12").unwrap();
        let nv12_tiled = DmabufFormat::from_gst_drm_format("NV12:0x0100000000000002").unwrap();
        let ar24_linear = DmabufFormat::from_gst_drm_format("AR24").unwrap();
        let mut gpu = test_gpu_config();
        {
            let postproc = gpu.capabilities[0].postproc.as_mut().unwrap();
            postproc.dmabuf_formats = vec![nv12_tiled, ar24_linear];
        }
        gpu.compositor_formats = feedback_formats(vec![
            DmabufFormat {
                format: nv12_linear.format,
                modifier: DRM_FORMAT_MOD_INVALID,
            },
            nv12_linear,
            nv12_tiled,
        ]);
        let selected = recipes(CaptureFormat::Nv12, &[PlaybackPath::Hardware], &gpu);
        assert_eq!(
            selected
                .iter()
                .map(|recipe| recipe.hardware.as_ref().unwrap().output)
                .collect::<Vec<_>>(),
            [HardwareOutput::Dmabuf, HardwareOutput::SystemBgra]
        );
        assert!(selected[0].snippet.contains("drm-format=NV12"));

        gpu.compositor_formats = feedback_formats(vec![ar24_linear, nv12_tiled]);
        let selected = recipes(CaptureFormat::Mjpeg, &[PlaybackPath::Hardware], &gpu);
        assert_eq!(selected.len(), 2);
        assert!(selected[0].snippet.contains("drm-format=AR24\""));
        assert!(selected[1].snippet.contains("format=BGRA"));

        gpu.capabilities[0]
            .postproc
            .as_mut()
            .unwrap()
            .dmabuf_formats = vec![nv12_linear];
        gpu.compositor_formats = feedback_formats(vec![DmabufFormat {
            format: nv12_linear.format,
            modifier: DRM_FORMAT_MOD_INVALID,
        }]);
        let selected = recipes(CaptureFormat::Nv12, &[PlaybackPath::Hardware], &gpu);
        assert_eq!(selected.len(), 1);
        assert_eq!(
            selected[0].hardware.as_ref().unwrap().output,
            HardwareOutput::SystemBgra
        );
        assert!(!selected[0].snippet.contains("DMABuf"));

        gpu.capabilities[0]
            .postproc
            .as_mut()
            .unwrap()
            .dmabuf_formats = vec![nv12_tiled];
        gpu.compositor_formats = Some(CompositorDmabufFormats {
            preferred: vec![ar24_linear],
            supported: vec![ar24_linear, nv12_tiled],
        });
        let selected = recipes(CaptureFormat::Nv12, &[PlaybackPath::Hardware], &gpu);
        assert_eq!(selected.len(), 2);
        assert_eq!(
            selected[0].hardware.as_ref().unwrap().output,
            HardwareOutput::Dmabuf
        );
        assert!(selected[0].snippet.contains("drm-format=NV12"));

        gpu.capabilities[0]
            .postproc
            .as_mut()
            .unwrap()
            .dmabuf_formats = vec![DmabufFormat {
            format: u32::from_le_bytes(*b"XB24"),
            modifier: 0,
        }];
        gpu.compositor_formats = feedback_formats(vec![ar24_linear]);
        let selected = recipes(CaptureFormat::Nv12, &[PlaybackPath::Hardware], &gpu);
        assert_eq!(selected.len(), 1);
        assert_eq!(
            selected[0].hardware.as_ref().unwrap().output,
            HardwareOutput::SystemBgra
        );
        assert!(!selected[0].snippet.contains("DMABuf"));

        gpu.capabilities[0]
            .postproc
            .as_mut()
            .unwrap()
            .system_bgra_output = false;
        assert!(recipes(CaptureFormat::Nv12, &[PlaybackPath::Hardware], &gpu).is_empty());
    }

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
        let order = parse_playback_order(" software, offload, hardware ").unwrap();
        let gpu = test_gpu_config();
        for _ in 0..2 {
            for format in [
                CaptureFormat::Nv12,
                CaptureFormat::Yuyv,
                CaptureFormat::Mjpeg,
            ] {
                let selected = recipes(format, &order, &gpu);
                assert!(selected.iter().all(|recipe| recipe.format == format));
                let kinds: Vec<_> = selected.iter().map(|recipe| recipe.kind).collect();
                let expected = if format == CaptureFormat::Mjpeg {
                    vec![
                        PlaybackPath::Software,
                        PlaybackPath::Hardware,
                        PlaybackPath::Hardware,
                    ]
                } else {
                    vec![
                        PlaybackPath::Software,
                        PlaybackPath::Direct,
                        PlaybackPath::Hardware,
                        PlaybackPath::Hardware,
                    ]
                };
                assert_eq!(kinds, expected);
                let hardware_outputs: Vec<_> = selected
                    .iter()
                    .filter(|recipe| recipe.kind == PlaybackPath::Hardware)
                    .map(|recipe| recipe.hardware.as_ref().unwrap().output)
                    .collect();
                assert_eq!(
                    hardware_outputs,
                    [HardwareOutput::Dmabuf, HardwareOutput::SystemBgra]
                );
            }
        }
        let forced = parse_playback_order("software").unwrap();
        assert_eq!(recipes(CaptureFormat::Mjpeg, &forced, &gpu).len(), 1);
        assert_eq!(
            recipes(CaptureFormat::Mjpeg, &[PlaybackPath::Direct], &gpu).len(),
            0
        );
    }

    #[test]
    fn hardware_recipes_require_capabilities_and_choose_output_memory() {
        let no_postproc = GpuPlaybackConfig {
            selected_render_node: None,
            compositor_formats: None,
            capabilities: vec![GpuPipelineCapabilities {
                render_node: "/dev/dri/renderD128".into(),
                gpu_name: None,
                device_numbers: Vec::new(),
                decoders: BTreeMap::from([("jpeg".into(), "vajpegdec".into())]),
                encoders: BTreeMap::new(),
                postproc: None,
            }],
        };
        assert!(recipes(CaptureFormat::Nv12, &[PlaybackPath::Hardware], &no_postproc).is_empty());
        assert!(
            recipes(
                CaptureFormat::Mjpeg,
                &[PlaybackPath::Hardware],
                &no_postproc
            )
            .is_empty()
        );

        let no_jpeg_decode = GpuPlaybackConfig {
            selected_render_node: None,
            compositor_formats: None,
            capabilities: vec![gpu_caps(
                "/dev/dri/renderD128",
                "vapostproc",
                true,
                true,
                None,
            )],
        };
        let raw_recipes = recipes(
            CaptureFormat::Nv12,
            &[PlaybackPath::Hardware],
            &no_jpeg_decode,
        );
        assert_eq!(raw_recipes.len(), 2);
        assert_eq!(
            raw_recipes
                .iter()
                .map(|recipe| recipe.hardware.as_ref().unwrap().output)
                .collect::<Vec<_>>(),
            [HardwareOutput::Dmabuf, HardwareOutput::SystemBgra]
        );
        assert!(raw_recipes[0].snippet.contains("format=DMA_DRM"));
        assert!(raw_recipes[1].snippet.contains("format=BGRA"));
        assert!(
            recipes(
                CaptureFormat::Mjpeg,
                &[PlaybackPath::Hardware],
                &no_jpeg_decode
            )
            .is_empty()
        );

        let system_only = GpuPlaybackConfig {
            selected_render_node: None,
            compositor_formats: None,
            capabilities: vec![gpu_caps(
                "/dev/dri/renderD128",
                "varenderD128postproc",
                false,
                true,
                Some("varenderD128jpegdec"),
            )],
        };
        for format in [
            CaptureFormat::Nv12,
            CaptureFormat::Yuyv,
            CaptureFormat::Mjpeg,
        ] {
            let selected = recipes(format, &[PlaybackPath::Hardware], &system_only);
            assert_eq!(selected.len(), 1);
            let snippet = selected[0].snippet.as_ref();
            assert!(snippet.contains("caps=\"video/x-raw,format=BGRA\""));
            assert!(!snippet.contains("DMABuf"));
            assert!(snippet.contains("varenderD128postproc"));
        }
    }

    #[test]
    fn explicit_gpu_filters_hardware_candidates_but_auto_preserves_order() {
        let capabilities = vec![
            gpu_caps(
                "/dev/dri/renderD128",
                "vapostproc",
                true,
                true,
                Some("vajpegdec"),
            ),
            gpu_caps(
                "/dev/dri/renderD129",
                "varenderD129postproc",
                true,
                true,
                Some("varenderD129jpegdec"),
            ),
        ];
        let auto = GpuPlaybackConfig {
            selected_render_node: None,
            capabilities: capabilities.clone(),
            compositor_formats: None,
        };
        let auto_nodes: Vec<_> = recipes(CaptureFormat::Mjpeg, &[PlaybackPath::Hardware], &auto)
            .into_iter()
            .map(|recipe| recipe.hardware.as_ref().unwrap().gpu.clone())
            .collect();
        assert_eq!(
            auto_nodes,
            vec![
                PathBuf::from("/dev/dri/renderD128"),
                PathBuf::from("/dev/dri/renderD128"),
                PathBuf::from("/dev/dri/renderD129"),
                PathBuf::from("/dev/dri/renderD129")
            ]
        );

        let explicit_second = GpuPlaybackConfig {
            selected_render_node: Some("/dev/dri/renderD129".into()),
            capabilities: capabilities.clone(),
            compositor_formats: None,
        };
        let selected = recipes(
            CaptureFormat::Mjpeg,
            &[PlaybackPath::Hardware, PlaybackPath::Software],
            &explicit_second,
        );
        let hardware: Vec<_> = selected
            .iter()
            .filter(|recipe| recipe.kind == PlaybackPath::Hardware)
            .collect();
        assert_eq!(hardware.len(), 2);
        assert_eq!(
            hardware
                .iter()
                .map(|recipe| recipe.hardware.as_ref().unwrap().output)
                .collect::<Vec<_>>(),
            [HardwareOutput::Dmabuf, HardwareOutput::SystemBgra]
        );
        for recipe in &hardware {
            assert_eq!(
                recipe.hardware.as_ref().unwrap().gpu.as_path(),
                std::path::Path::new("/dev/dri/renderD129")
            );
            assert!(
                recipe
                    .snippet
                    .contains("varenderD129jpegdec name=capture-decoder")
            );
            assert!(recipe.snippet.contains("varenderD129postproc"));
            assert!(!recipe.snippet.contains("renderD128"));
        }
        assert!(
            selected
                .iter()
                .any(|recipe| recipe.kind == PlaybackPath::Software)
        );

        let missing = GpuPlaybackConfig {
            selected_render_node: Some("/dev/dri/renderD130".into()),
            capabilities: vec![capabilities[0].clone()],
            compositor_formats: None,
        };
        assert!(recipes(CaptureFormat::Nv12, &[PlaybackPath::Hardware], &missing).is_empty());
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
            "offload,",
            ",software",
            "offload,,software",
            "OFFLOAD",
            "direct",
            "vaapi",
            "offload,offload",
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
        let gpu = test_gpu_config();
        // End/restart the test stream at each VA element, so its input/output
        // memory caps can differ without requiring a VA plugin or driver.
        for format in [
            CaptureFormat::Nv12,
            CaptureFormat::Yuyv,
            CaptureFormat::Mjpeg,
        ] {
            let selected = recipes(format, &[PlaybackPath::Hardware], &gpu);
            assert_eq!(selected.len(), 2);
            for recipe in &selected {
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
                match recipe.hardware.as_ref().unwrap().output {
                    HardwareOutput::Dmabuf => {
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
                    HardwareOutput::SystemBgra => {
                        assert_eq!(
                            memory_filters,
                            if recipe.format == CaptureFormat::Mjpeg {
                                1
                            } else {
                                0
                            }
                        );
                        assert_eq!(nv12_memory_filters, 0);
                        assert!(snippet.contains("caps=\"video/x-raw,format=BGRA\""));
                    }
                }
            }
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
