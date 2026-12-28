//! DRM/GPU inventory and VA-API capability discovery.
//!
//! Inventory discovery is read-only: udev supplies DRM render nodes and PCI
//! metadata, while GStreamer's VA-API element factories expose each device's
//! decoder, encoder, and postprocessing capabilities.

use crate::discovery::database_name;
use gstreamer::{self as gst, prelude::*};
use std::{
    collections::BTreeMap,
    ffi::OsStr,
    fmt, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
use wayland_video::{
    DRM_FORMAT_MOD_INVALID, DmabufFormat, GpuPipelineCapabilities, GpuPlaybackConfig,
    PostprocPipelineCapabilities,
};

/// One DRM render node and the capabilities available on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuDevice {
    pub render_node: PathBuf,
    /// PCI slot name such as `0000:00:02.0`, when the render node has a PCI parent.
    pub pci_address: Option<String>,
    /// PCI vendor ID when the render node has a PCI parent (for example 0x8086 Intel).
    pub vendor_id: Option<u16>,
    /// Human-readable vendor/model name from the local PCI database, when available.
    pub name: Option<String>,
    pub vaapi: VaCapabilities,
}

impl GpuDevice {
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or("Unnamed GPU")
    }
}

/// Discovered GPUs, sorted by render-node number.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GpuInventory {
    pub devices: Vec<GpuDevice>,
}

impl GpuInventory {
    /// Enumerate DRM render nodes and attach GStreamer VA-API capabilities.
    pub fn discover() -> io::Result<Self> {
        let va_capabilities = discover_va_capabilities();
        let mut enumerator = udev::Enumerator::new()?;
        enumerator.match_subsystem("drm")?;

        let mut devices = Vec::new();
        for device in enumerator.scan_devices()? {
            let Some(sysname) = device.sysname().to_str() else {
                continue;
            };
            if render_node_number(sysname).is_none() {
                continue;
            }
            let Some(render_node) = device.devnode().map(Path::to_path_buf) else {
                continue;
            };
            let pci = device.parent_with_subsystem("pci")?;
            let pci_address = pci.as_ref().and_then(pci_address);
            let vendor_id = pci.as_ref().and_then(pci_vendor_id);
            let name = pci.as_ref().and_then(database_name);
            let vaapi = va_capabilities
                .get(&render_node)
                .cloned()
                .unwrap_or_default();
            devices.push(GpuDevice {
                render_node,
                pci_address,
                vendor_id,
                name,
                vaapi,
            });
        }
        devices.sort_by(|left, right| {
            render_node_sort_key(&left.render_node).cmp(&render_node_sort_key(&right.render_node))
        });
        for gpu in &devices {
            log::info!(
                "GPU detected: {} [{}] {} (VA-API: {})",
                gpu.render_node.display(),
                gpu.pci_address.as_deref().unwrap_or("no PCI address"),
                gpu.display_name(),
                gpu.vaapi.summary(),
            );
            let postproc = gpu.vaapi.postproc.as_ref().map_or_else(
                || "none".into(),
                |postproc| {
                    format!(
                        "{} (dmabuf={}, formats={}, system_bgra={})",
                        postproc.name,
                        postproc.dmabuf_output,
                        postproc.dmabuf_formats.len(),
                        postproc.system_bgra_output,
                    )
                },
            );
            log::debug!(
                "GPU VA details: {} decoders={:?} encoders={:?} postproc={postproc}",
                gpu.render_node.display(),
                gpu.vaapi.decoders,
                gpu.vaapi.encoders,
            );
            log::trace!(
                "GPU VA full details: {} vaapi={:?}",
                gpu.render_node.display(),
                gpu.vaapi,
            );
        }
        Ok(Self { devices })
    }

    /// Resolve one strict GPU selector against this inventory.
    pub fn resolve(&self, selector: &GpuSelector) -> io::Result<&GpuDevice> {
        let matches: Vec<_> = self
            .devices
            .iter()
            .filter(|device| selector.matches(device))
            .collect();
        match matches.as_slice() {
            [device] => Ok(*device),
            [] => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "No GPU matches {selector}; available GPUs: {}",
                    self.available_selectors()
                ),
            )),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("GPU selector {selector} is ambiguous"),
            )),
        }
    }

    /// Build the capability view consumed by Player pipeline generation.
    pub fn playback_config(&self, selected_render_node: Option<PathBuf>) -> GpuPlaybackConfig {
        GpuPlaybackConfig {
            selected_render_node,
            compositor_formats: None,
            capabilities: self
                .devices
                .iter()
                .map(|gpu| GpuPipelineCapabilities {
                    render_node: gpu.render_node.clone(),
                    gpu_name: gpu.name.clone(),
                    device_numbers: drm_node_device_numbers(&gpu.render_node),
                    decoders: gpu.vaapi.decoders.clone(),
                    encoders: gpu.vaapi.encoders.clone(),
                    postproc: gpu.vaapi.postproc.as_ref().map(|postproc| {
                        PostprocPipelineCapabilities {
                            factory: postproc.name.clone(),
                            dmabuf_output: postproc.dmabuf_output,
                            dmabuf_formats: postproc.dmabuf_formats.clone(),
                            system_bgra_output: postproc.system_bgra_output,
                        }
                    }),
                })
                .collect(),
        }
    }

    /// Format the `--gpu list` inventory view.
    pub fn format(&self) -> String {
        let mut output = String::from("GPUs (--gpu):\n");
        if self.devices.is_empty() {
            output.push_str("  (none detected)\n");
            return output;
        }
        for gpu in &self.devices {
            output.push_str(&format!(
                "  {}  {}  {}  [VA-API: {}]\n",
                gpu.render_node.display(),
                gpu.pci_address.as_deref().unwrap_or("(no PCI address)"),
                gpu.display_name(),
                gpu.vaapi.summary(),
            ));
        }
        output
    }

    fn available_selectors(&self) -> String {
        if self.devices.is_empty() {
            return "(none detected)".into();
        }
        self.devices
            .iter()
            .map(|gpu| match &gpu.pci_address {
                Some(pci) => format!("{} ({pci})", gpu.render_node.display()),
                None => gpu.render_node.display().to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Explicit GPU selector accepted by `--gpu`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuSelector {
    RenderNode(PathBuf),
    PciAddress(String),
}

impl GpuSelector {
    fn matches(&self, device: &GpuDevice) -> bool {
        match self {
            Self::RenderNode(path) => device.render_node == *path,
            Self::PciAddress(address) => device
                .pci_address
                .as_deref()
                .is_some_and(|candidate| candidate.eq_ignore_ascii_case(address)),
        }
    }
}

impl fmt::Display for GpuSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RenderNode(path) => write!(formatter, "{}", path.display()),
            Self::PciAddress(address) => formatter.write_str(address),
        }
    }
}

impl std::str::FromStr for GpuSelector {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let value = raw.trim();
        if let Some(name) = value.strip_prefix("/dev/dri/") {
            if is_render_node_name(name) {
                return Ok(Self::RenderNode(PathBuf::from("/dev/dri").join(name)));
            }
        } else if is_render_node_name(value) {
            return Ok(Self::RenderNode(PathBuf::from("/dev/dri").join(value)));
        }
        if is_pci_address(value) {
            return Ok(Self::PciAddress(value.to_ascii_lowercase()));
        }
        Err(format!(
            "Invalid GPU selector {raw:?}; expected renderD..., /dev/dri/renderD..., or a PCI address such as 0000:00:02.0"
        ))
    }
}

/// GPU selection policy supplied by the CLI.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GpuSelection {
    #[default]
    Auto,
    Selected(GpuSelector),
}

impl GpuSelection {
    /// Resolve selection into Player pipeline capabilities.
    /// Explicit overrides are strict; automatic discovery failures leave
    /// hardware paths empty so display can still fall back according to order.
    pub fn playback_config(&self) -> io::Result<GpuPlaybackConfig> {
        match self {
            Self::Auto => match GpuInventory::discover() {
                Ok(inventory) => {
                    log::info!(
                        "GPU selection: auto ({} GPU(s), hardware order = discovered order)",
                        inventory.devices.len()
                    );
                    Ok(inventory.playback_config(None))
                }
                Err(error) => {
                    log::warn!(
                        "Cannot discover GPUs for playback; hardware paths unavailable: {error}"
                    );
                    Ok(GpuPlaybackConfig::default())
                }
            },
            Self::Selected(selector) => {
                let inventory = GpuInventory::discover()?;
                let gpu = inventory.resolve(selector)?;
                log::info!(
                    "Selected GPU override: {} ({})",
                    gpu.render_node.display(),
                    gpu.display_name()
                );
                Ok(inventory.playback_config(Some(gpu.render_node.clone())))
            }
        }
    }
}

/// GStreamer VA-API factories and operations available on one render node.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VaCapabilities {
    /// Codec name to GStreamer element factory name.
    pub decoders: BTreeMap<String, String>,
    pub encoders: BTreeMap<String, String>,
    pub postproc: Option<VaPostprocFactory>,
}

/// Concrete VA postprocessor factory and its supported output memory modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VaPostprocFactory {
    pub name: String,
    pub dmabuf_output: bool,
    pub dmabuf_formats: Vec<DmabufFormat>,
    pub system_bgra_output: bool,
}

impl VaCapabilities {
    pub fn is_empty(&self) -> bool {
        self.decoders.is_empty() && self.encoders.is_empty() && self.postproc.is_none()
    }

    pub fn can_decode(&self, codec: &str) -> bool {
        self.decoders.contains_key(codec)
    }

    pub fn can_encode(&self, codec: &str) -> bool {
        self.encoders.contains_key(codec)
    }

    pub fn summary(&self) -> String {
        if self.is_empty() {
            return "none".into();
        }
        let mut parts = Vec::new();
        if !self.decoders.is_empty() {
            parts.push(format!("decode {}", join_keys(&self.decoders)));
        }
        if !self.encoders.is_empty() {
            parts.push(format!("encode {}", join_keys(&self.encoders)));
        }
        if self.postproc.is_some() {
            parts.push("postproc".into());
        }
        parts.join("; ")
    }

    fn apply_factory(
        &mut self,
        name: &str,
        operation: &str,
        postproc_output: impl FnOnce() -> VaPostprocOutput,
    ) {
        if operation == "postproc" {
            let output = postproc_output();
            self.postproc = Some(VaPostprocFactory {
                name: name.to_owned(),
                dmabuf_output: output.dmabuf,
                dmabuf_formats: output.dmabuf_formats,
                system_bgra_output: output.system_bgra,
            });
        } else if let Some(codec) = operation.strip_suffix("dec")
            && !codec.is_empty()
        {
            self.decoders.insert(codec.to_owned(), name.to_owned());
        } else if let Some(codec) = operation
            .strip_suffix("lpenc")
            .or_else(|| operation.strip_suffix("enc"))
            && !codec.is_empty()
        {
            self.encoders.insert(codec.to_owned(), name.to_owned());
        }
    }
}

#[derive(Clone, Default)]
struct VaPostprocOutput {
    dmabuf: bool,
    dmabuf_formats: Vec<DmabufFormat>,
    system_bgra: bool,
}

fn join_keys(values: &BTreeMap<String, String>) -> String {
    values.keys().cloned().collect::<Vec<_>>().join(", ")
}

fn is_va_factory(factory: &gst::ElementFactory) -> bool {
    factory.longname().starts_with("VA-API")
}

fn discover_va_capabilities() -> BTreeMap<PathBuf, VaCapabilities> {
    if let Err(error) = gst::init() {
        log::warn!("Cannot initialize GStreamer for GPU capability discovery: {error}");
        return BTreeMap::new();
    }
    let mut capabilities: BTreeMap<PathBuf, VaCapabilities> = BTreeMap::new();
    for factory in
        gst::ElementFactory::factories_with_type(gst::ElementFactoryType::ANY, gst::Rank::NONE)
    {
        if !is_va_factory(&factory) {
            continue;
        }
        let name = factory.name();
        apply_va_factory(
            &mut capabilities,
            name.as_str(),
            || default_va_device_path(&factory),
            || postproc_output_caps(&factory),
        );
    }
    capabilities
}

fn apply_va_factory(
    capabilities: &mut BTreeMap<PathBuf, VaCapabilities>,
    name: &str,
    default_device_path: impl FnOnce() -> Option<PathBuf>,
    postproc_output: impl FnOnce() -> VaPostprocOutput,
) {
    let Some(parsed) = parse_va_factory_name(name) else {
        return;
    };
    let path = if parsed.device_token.is_empty() {
        default_device_path()
    } else {
        Some(PathBuf::from("/dev/dri").join(parsed.device_token))
    };
    let Some(path) = path else {
        return;
    };
    capabilities
        .entry(path)
        .or_default()
        .apply_factory(name, parsed.operation, postproc_output);
}

fn postproc_output_caps(factory: &gst::ElementFactory) -> VaPostprocOutput {
    let dmabuf_formats = postproc_dmabuf_formats(factory);
    VaPostprocOutput {
        dmabuf: !dmabuf_formats.is_empty()
            || factory_can_src(factory, "video/x-raw(memory:DMABuf),format=DMA_DRM"),
        dmabuf_formats,
        system_bgra: factory_can_src(factory, "video/x-raw,format=BGRA"),
    }
}

fn postproc_dmabuf_formats(factory: &gst::ElementFactory) -> Vec<DmabufFormat> {
    let Some(template) = factory.static_pad_templates().into_iter().find(|template| {
        template.name_template() == "src" && template.direction() == gst::PadDirection::Src
    }) else {
        return Vec::new();
    };
    parse_dmabuf_formats(&template.caps())
}

fn parse_dmabuf_formats(caps: &gst::Caps) -> Vec<DmabufFormat> {
    let mut formats = Vec::new();
    for (mode, features) in caps.iter_with_features() {
        if mode.name() != "video/x-raw" || !features.contains("memory:DMABuf") {
            continue;
        }
        if mode.get::<&str>("format").ok() != Some("DMA_DRM") {
            continue;
        }
        let Ok(value) = mode.value("drm-format") else {
            continue;
        };
        let mut values = Vec::new();
        if let Ok(text) = value.get::<&str>() {
            values.push(text.to_owned());
        } else if let Ok(list) = value.get::<gst::List>() {
            for item in list.iter() {
                if let Ok(text) = item.get::<&str>() {
                    values.push(text.to_owned());
                }
            }
        }
        for value in values {
            if let Some(format) = DmabufFormat::from_gst_drm_format(&value)
                && format.modifier != DRM_FORMAT_MOD_INVALID
                && !formats.contains(&format)
            {
                formats.push(format);
            }
        }
    }
    formats
}

fn factory_can_src(factory: &gst::ElementFactory, caps: &str) -> bool {
    caps.parse::<gst::Caps>()
        .is_ok_and(|caps| factory.can_src_any_caps(&caps))
}

fn default_va_device_path(factory: &gst::ElementFactory) -> Option<PathBuf> {
    let element = factory.create().build().ok()?;
    element.find_property("device-path")?;
    let path = element.property::<String>("device-path");
    path.starts_with("/dev/dri").then(|| PathBuf::from(path))
}

struct VaFactoryName<'a> {
    device_token: &'a str,
    operation: &'a str,
}

/// Split `vapostproc` / `varenderD129h264dec` into device token and operation.
fn parse_va_factory_name(name: &str) -> Option<VaFactoryName<'_>> {
    let rest = name.strip_prefix("va")?;
    if let Some(after_prefix) = rest.strip_prefix("renderD") {
        let digits = after_prefix.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let split = "renderD".len() + digits;
        if split >= rest.len() {
            return None;
        }
        return Some(VaFactoryName {
            device_token: &rest[..split],
            operation: &rest[split..],
        });
    }
    (!rest.is_empty()).then_some(VaFactoryName {
        device_token: "",
        operation: rest,
    })
}

fn render_node_number(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("renderD")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn is_render_node_name(name: &str) -> bool {
    render_node_number(name).is_some()
}

fn render_node_sort_key(path: &Path) -> (u32, PathBuf) {
    let number = path
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(render_node_number)
        .unwrap_or(u32::MAX);
    (number, path.to_path_buf())
}

/// Collect the Linux `dev_t` values of all DRM nodes belonging to the same
/// underlying GPU as `render_node`, including its primary card node.
fn drm_node_device_numbers(render_node: &Path) -> Vec<u64> {
    let mut numbers = Vec::new();
    if let Ok(metadata) = std::fs::metadata(render_node) {
        numbers.push(metadata.rdev());
    }
    let Some(render_name) = render_node.file_name().and_then(OsStr::to_str) else {
        return numbers;
    };
    let Some(device_key) = drm_device_key(render_name) else {
        return numbers;
    };
    let Ok(entries) = std::fs::read_dir("/sys/class/drm") else {
        return numbers;
    };
    let mut node_names: Vec<_> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| is_drm_node_name(name))
        .collect();
    node_names.sort();
    for name in node_names {
        if drm_device_key(&name).as_deref() != Some(device_key.as_path()) {
            continue;
        }
        let node = Path::new("/dev/dri").join(name);
        if let Ok(metadata) = std::fs::metadata(node) {
            let number = metadata.rdev();
            if !numbers.contains(&number) {
                numbers.push(number);
            }
        }
    }
    numbers
}

fn drm_device_key(node_name: &str) -> Option<PathBuf> {
    let path = std::fs::canonicalize(Path::new("/sys/class/drm").join(node_name)).ok()?;
    path.parent().map(Path::to_path_buf)
}

fn is_drm_node_name(name: &str) -> bool {
    let digits = name
        .strip_prefix("card")
        .or_else(|| name.strip_prefix("renderD"));
    digits.is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
    })
}

fn pci_address(device: &udev::Device) -> Option<String> {
    let value = device
        .property_value("PCI_SLOT_NAME")
        .and_then(OsStr::to_str)
        .or_else(|| device.sysname().to_str())?
        .trim();
    (!value.is_empty()).then(|| value.to_ascii_lowercase())
}

fn pci_vendor_id(device: &udev::Device) -> Option<u16> {
    let value = device.attribute_value("vendor")?.to_str()?.trim();
    let hex = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    u16::from_str_radix(hex, 16).ok()
}

fn is_pci_address(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 12
        && bytes[4] == b':'
        && bytes[7] == b':'
        && bytes[10] == b'.'
        && bytes[..4].iter().all(u8::is_ascii_hexdigit)
        && bytes[5..7].iter().all(u8::is_ascii_hexdigit)
        && bytes[8..10].iter().all(u8::is_ascii_hexdigit)
        && bytes[11].is_ascii_hexdigit()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    fn gpu(
        render_node: &str,
        pci: Option<&str>,
        name: Option<&str>,
        vaapi: VaCapabilities,
    ) -> GpuDevice {
        GpuDevice {
            render_node: render_node.into(),
            pci_address: pci.map(str::to_owned),
            vendor_id: None,
            name: name.map(str::to_owned),
            vaapi,
        }
    }

    #[test]
    fn recognizes_primary_and_render_drm_node_names() {
        for name in ["card0", "card12", "renderD128", "renderD0"] {
            assert!(is_drm_node_name(name), "{name}");
        }
        for name in ["card", "card0-HDMI-A-1", "cardx", "renderD", "renderDx", ""] {
            assert!(!is_drm_node_name(name), "{name}");
        }
    }

    #[test]
    fn parses_generic_and_device_specific_va_factory_names() {
        let generic = parse_va_factory_name("vapostproc").unwrap();
        assert_eq!(generic.device_token, "");
        assert_eq!(generic.operation, "postproc");

        let device = parse_va_factory_name("varenderD129h264dec").unwrap();
        assert_eq!(device.device_token, "renderD129");
        assert_eq!(device.operation, "h264dec");

        let jpeg = parse_va_factory_name("varenderD42jpegdec").unwrap();
        assert_eq!(jpeg.device_token, "renderD42");
        assert_eq!(jpeg.operation, "jpegdec");

        for invalid in ["nvjpegdec", "va", "varenderDpostproc", "varenderD42", ""] {
            assert!(parse_va_factory_name(invalid).is_none(), "{invalid:?}");
        }
    }

    #[test]
    fn generic_va_factories_use_their_own_default_device_paths() {
        let mut capabilities = BTreeMap::new();
        apply_va_factory(
            &mut capabilities,
            "vah264dec",
            || Some(PathBuf::from("/dev/dri/renderD128")),
            VaPostprocOutput::default,
        );
        apply_va_factory(
            &mut capabilities,
            "vapostproc",
            || Some(PathBuf::from("/dev/dri/renderD129")),
            || VaPostprocOutput {
                dmabuf: true,
                dmabuf_formats: vec![
                    DmabufFormat::from_gst_drm_format("NV12").unwrap(),
                    DmabufFormat::from_gst_drm_format("AR24:0x0100000000000002").unwrap(),
                ],
                system_bgra: true,
            },
        );
        apply_va_factory(
            &mut capabilities,
            "varenderD42jpegdec",
            || panic!("device-specific factory must not query the default device"),
            VaPostprocOutput::default,
        );

        let render128 = capabilities.get(Path::new("/dev/dri/renderD128")).unwrap();
        assert_eq!(
            render128.decoders,
            BTreeMap::from([("h264".into(), "vah264dec".into())])
        );
        assert!(render128.postproc.is_none());

        let render129 = capabilities.get(Path::new("/dev/dri/renderD129")).unwrap();
        assert!(render129.decoders.is_empty());
        assert_eq!(render129.postproc.as_ref().unwrap().name, "vapostproc");
        assert!(render129.postproc.as_ref().unwrap().dmabuf_output);
        assert_eq!(render129.postproc.as_ref().unwrap().dmabuf_formats.len(), 2);
        assert!(render129.postproc.as_ref().unwrap().system_bgra_output);

        let render42 = capabilities.get(Path::new("/dev/dri/renderD42")).unwrap();
        assert!(render42.can_decode("jpeg"));
    }

    #[test]
    fn classifies_decode_encode_and_postproc_operations() {
        let mut capabilities = VaCapabilities::default();
        for (factory, operation) in [
            ("vaav1dec", "av1dec"),
            ("vah264dec", "h264dec"),
            ("vajpegdec", "jpegdec"),
            ("vah264enc", "h264enc"),
            ("vah264lpenc", "h264lpenc"),
            ("vajpegenc", "jpegenc"),
            ("vapostproc", "postproc"),
            ("vavp9alphadecodebin", "vp9alphadecodebin"),
        ] {
            capabilities.apply_factory(factory, operation, || VaPostprocOutput {
                dmabuf: false,
                dmabuf_formats: Vec::new(),
                system_bgra: true,
            });
        }
        assert_eq!(
            capabilities.decoders,
            BTreeMap::from([
                ("av1".into(), "vaav1dec".into()),
                ("h264".into(), "vah264dec".into()),
                ("jpeg".into(), "vajpegdec".into()),
            ])
        );
        assert_eq!(
            capabilities.encoders,
            BTreeMap::from([
                ("h264".into(), "vah264lpenc".into()),
                ("jpeg".into(), "vajpegenc".into()),
            ])
        );
        let postproc = capabilities.postproc.as_ref().unwrap();
        assert_eq!(postproc.name, "vapostproc");
        assert!(!postproc.dmabuf_output);
        assert!(postproc.system_bgra_output);
        assert!(capabilities.can_decode("jpeg"));
        assert!(capabilities.can_encode("h264"));
        assert!(!capabilities.can_decode("vp9"));
        assert_eq!(
            capabilities.summary(),
            "decode av1, h264, jpeg; encode h264, jpeg; postproc"
        );
        assert_eq!(VaCapabilities::default().summary(), "none");
    }

    #[test]
    fn parses_and_normalizes_gpu_selectors() {
        for raw in ["renderD128", " /dev/dri/renderD128 "] {
            assert_eq!(
                GpuSelector::from_str(raw).unwrap(),
                GpuSelector::RenderNode("/dev/dri/renderD128".into()),
                "{raw:?}"
            );
        }
        assert_eq!(
            GpuSelector::from_str("0000:0A:00.0").unwrap(),
            GpuSelector::PciAddress("0000:0a:00.0".into())
        );
        for invalid in [
            "",
            "gpu0",
            "renderD",
            "renderDabc",
            "/dev/dri/card0",
            "/dev/dri/renderD12x",
            "0000:0A:00",
            "000:0A:00.0",
        ] {
            assert!(GpuSelector::from_str(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn resolves_strict_gpu_selectors_and_reports_missing_devices() {
        let mut intel_va = VaCapabilities::default();
        intel_va.apply_factory("vah264dec", "h264dec", VaPostprocOutput::default);
        let inventory = GpuInventory {
            devices: vec![
                gpu(
                    "/dev/dri/renderD128",
                    Some("0000:00:02.0"),
                    Some("Intel Graphics"),
                    intel_va,
                ),
                gpu(
                    "/dev/dri/renderD129",
                    Some("0000:01:00.0"),
                    None,
                    VaCapabilities::default(),
                ),
            ],
        };
        let by_node = inventory
            .resolve(&GpuSelector::RenderNode("/dev/dri/renderD129".into()))
            .unwrap();
        assert_eq!(by_node.render_node, PathBuf::from("/dev/dri/renderD129"));
        let by_pci = inventory
            .resolve(&GpuSelector::PciAddress("0000:00:02.0".into()))
            .unwrap();
        assert_eq!(by_pci.name.as_deref(), Some("Intel Graphics"));

        let missing = inventory
            .resolve(&GpuSelector::RenderNode("/dev/dri/renderD130".into()))
            .unwrap_err();
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        assert!(missing.to_string().contains("/dev/dri/renderD128"));
    }

    #[test]
    fn playback_config_carries_factory_names_and_output_modes() {
        let mut vaapi = VaCapabilities::default();
        vaapi.apply_factory("vajpegdec", "jpegdec", VaPostprocOutput::default);
        vaapi.apply_factory("vapostproc", "postproc", || VaPostprocOutput {
            dmabuf: false,
            dmabuf_formats: Vec::new(),
            system_bgra: true,
        });
        let inventory = GpuInventory {
            devices: vec![gpu(
                "/dev/dri/renderD128",
                Some("0000:00:02.0"),
                Some("Intel Graphics"),
                vaapi,
            )],
        };
        let config = inventory.playback_config(Some("/dev/dri/renderD128".into()));
        assert_eq!(
            config.selected_render_node.as_deref(),
            Some(Path::new("/dev/dri/renderD128"))
        );
        assert_eq!(config.capabilities.len(), 1);
        let capabilities = &config.capabilities[0];
        assert_eq!(capabilities.gpu_name.as_deref(), Some("Intel Graphics"));
        assert_eq!(
            capabilities.decoders.get("jpeg").map(String::as_str),
            Some("vajpegdec")
        );
        let postproc = capabilities.postproc.as_ref().unwrap();
        assert_eq!(postproc.factory, "vapostproc");
        assert!(!postproc.dmabuf_output);
        assert!(postproc.dmabuf_formats.is_empty());
        assert!(postproc.system_bgra_output);
    }

    #[test]
    fn parses_postproc_dmabuf_formats_from_src_caps() {
        gst::init().unwrap();
        let caps: gst::Caps = "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format={NV12:0x0100000000000002,AR24,NV12:0x00ffffffffffffff}"
            .parse()
            .unwrap();
        assert_eq!(
            parse_dmabuf_formats(&caps),
            vec![
                DmabufFormat {
                    format: u32::from_le_bytes(*b"NV12"),
                    modifier: 0x0100_0000_0000_0002,
                },
                DmabufFormat {
                    format: u32::from_le_bytes(*b"AR24"),
                    modifier: 0,
                },
            ]
        );
    }

    #[test]
    fn formats_gpu_inventory_with_identifiers_names_and_capabilities() {
        let mut vaapi = VaCapabilities::default();
        vaapi.apply_factory("vajpegdec", "jpegdec", VaPostprocOutput::default);
        let inventory = GpuInventory {
            devices: vec![gpu(
                "/dev/dri/renderD128",
                Some("0000:00:02.0"),
                Some("Intel Graphics"),
                vaapi,
            )],
        };
        assert_eq!(
            inventory.format(),
            "GPUs (--gpu):\n  /dev/dri/renderD128  0000:00:02.0  Intel Graphics  [VA-API: decode jpeg]\n"
        );
        assert_eq!(
            GpuInventory::default().format(),
            "GPUs (--gpu):\n  (none detected)\n"
        );
    }
}
