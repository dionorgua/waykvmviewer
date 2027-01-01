//! Hardware accelerator inventory used by the `--gpu` selector.
//!
//! Inventory discovery is read-only. udev supplies DRM render nodes, PCI
//! metadata, and V4L2 product labels. GStreamer VA-API element factories expose
//! each GPU's decoder, encoder, and postprocessing capabilities. Registered
//! V4L2 converter elements identify converter devices without querying their
//! formats or I/O modes during discovery.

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
    DRM_FORMAT_MOD_INVALID, DmabufFormat, HardwarePipelineBackend, HardwarePipelineCapabilities,
    HardwarePlaybackConfig, PostprocPipelineCapabilities,
};

/// One discovered hardware accelerator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HardwareDevice {
    VaApi {
        render_node: PathBuf,
        /// PCI slot name such as `0000:00:02.0`, when the render node has a PCI parent.
        pci_address: Option<String>,
        /// PCI vendor ID when the render node has a PCI parent (for example 0x8086 Intel).
        vendor_id: Option<u16>,
        /// Human-readable vendor/model name from the local PCI database, when available.
        name: Option<String>,
        vaapi: VaCapabilities,
    },
    V4l2Convert {
        device: PathBuf,
        label: Option<String>,
        /// Registered converter element factory tied to this device.
        factory: String,
    },
}

impl HardwareDevice {
    pub fn device(&self) -> &Path {
        match self {
            Self::VaApi { render_node, .. } => render_node,
            Self::V4l2Convert { device, .. } => device,
        }
    }

    pub fn display_name(&self) -> &str {
        match self {
            Self::VaApi { name, .. } => name.as_deref().unwrap_or("Unnamed GPU"),
            Self::V4l2Convert { label, .. } => label.as_deref().unwrap_or("V4L2 converter"),
        }
    }
}

/// Discovered hardware accelerators, with VA-API entries followed by V4L2
/// converters.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HardwareInventory {
    pub devices: Vec<HardwareDevice>,
}

impl HardwareInventory {
    /// Enumerate DRM render nodes with VA-API capabilities and registered V4L2
    /// converter devices. Each provider is best effort: failure to discover one
    /// kind does not hide the other.
    pub fn discover() -> Self {
        let mut devices = discover_va_devices();
        devices.extend(discover_v4l2_converters());
        Self { devices }
    }

    /// Resolve one strict hardware selector against this inventory.
    pub fn resolve(&self, selector: &HardwareSelector) -> io::Result<&HardwareDevice> {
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
                    "No hardware accelerator matches {selector}; available hardware: {}",
                    self.available_selectors()
                ),
            )),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Hardware selector {selector} is ambiguous"),
            )),
        }
    }

    /// Build the capability view consumed by Player pipeline generation.
    pub fn playback_config(&self, selected_device: Option<PathBuf>) -> HardwarePlaybackConfig {
        HardwarePlaybackConfig {
            selected_device,
            compositor_formats: None,
            capabilities: self
                .devices
                .iter()
                .map(|device| match device {
                    HardwareDevice::VaApi {
                        render_node,
                        name,
                        vaapi,
                        ..
                    } => HardwarePipelineCapabilities {
                        device: render_node.clone(),
                        label: name.clone(),
                        backend: HardwarePipelineBackend::VaApi {
                            device_numbers: drm_node_device_numbers(render_node),
                            decoders: vaapi.decoders.clone(),
                            encoders: vaapi.encoders.clone(),
                            postproc: vaapi.postproc.as_ref().map(|postproc| {
                                PostprocPipelineCapabilities {
                                    factory: postproc.name.clone(),
                                    dmabuf_output: postproc.dmabuf_output,
                                    dmabuf_formats: postproc.dmabuf_formats.clone(),
                                    system_bgra_output: postproc.system_bgra_output,
                                }
                            }),
                        },
                    },
                    HardwareDevice::V4l2Convert {
                        device,
                        label,
                        factory,
                    } => HardwarePipelineCapabilities {
                        device: device.clone(),
                        label: label.clone(),
                        backend: HardwarePipelineBackend::V4l2Convert {
                            factory: factory.clone(),
                        },
                    },
                })
                .collect(),
        }
    }

    /// Format the `--gpu list` inventory view.
    pub fn format(&self) -> String {
        let mut output = String::from("Hardware accelerators (--gpu):\n");
        if self.devices.is_empty() {
            output.push_str("  (none detected)\n");
            return output;
        }
        for device in &self.devices {
            match device {
                HardwareDevice::VaApi {
                    render_node,
                    pci_address,
                    name,
                    vaapi,
                    ..
                } => output.push_str(&format!(
                    "  {}  {}  {}  [VA-API: {}]\n",
                    render_node.display(),
                    pci_address.as_deref().unwrap_or("(no PCI address)"),
                    name.as_deref().unwrap_or("Unnamed GPU"),
                    vaapi.summary(),
                )),
                HardwareDevice::V4l2Convert { device, label, .. } => output.push_str(&format!(
                    "  {}  {}  [V4L2 convert]\n",
                    device.display(),
                    label.as_deref().unwrap_or("V4L2 converter"),
                )),
            }
        }
        output
    }

    fn available_selectors(&self) -> String {
        if self.devices.is_empty() {
            return "(none detected)".into();
        }
        self.devices
            .iter()
            .map(|device| match device {
                HardwareDevice::VaApi {
                    render_node,
                    pci_address,
                    ..
                } => match pci_address {
                    Some(pci) => format!("{} ({pci})", render_node.display()),
                    None => render_node.display().to_string(),
                },
                HardwareDevice::V4l2Convert { device, .. } => device.display().to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }
}

/// Explicit hardware selector accepted by `--gpu`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HardwareSelector {
    RenderNode(PathBuf),
    V4l2Device(PathBuf),
    PciAddress(String),
}

impl HardwareSelector {
    fn matches(&self, device: &HardwareDevice) -> bool {
        match (self, device) {
            (Self::RenderNode(path), HardwareDevice::VaApi { render_node, .. }) => {
                paths_match(path, render_node)
            }
            (Self::V4l2Device(path), HardwareDevice::V4l2Convert { device, .. }) => {
                paths_match(path, device)
            }
            (
                Self::PciAddress(address),
                HardwareDevice::VaApi {
                    pci_address: Some(candidate),
                    ..
                },
            ) => candidate.eq_ignore_ascii_case(address),
            _ => false,
        }
    }
}

impl fmt::Display for HardwareSelector {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RenderNode(path) | Self::V4l2Device(path) => {
                write!(formatter, "{}", path.display())
            }
            Self::PciAddress(address) => formatter.write_str(address),
        }
    }
}

impl std::str::FromStr for HardwareSelector {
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
        if let Some(name) = value.strip_prefix("/dev/")
            && is_video_node_name(name)
        {
            return Ok(Self::V4l2Device(PathBuf::from("/dev").join(name)));
        }
        if is_pci_address(value) {
            return Ok(Self::PciAddress(value.to_ascii_lowercase()));
        }
        Err(format!(
            "Invalid hardware selector {raw:?}; expected renderD..., /dev/dri/renderD..., /dev/videoN, or a PCI address such as 0000:00:02.0"
        ))
    }
}

/// Hardware selection policy supplied by the CLI.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum HardwareSelection {
    #[default]
    Auto,
    Selected(HardwareSelector),
}

impl HardwareSelection {
    /// Resolve selection into Player pipeline capabilities.
    /// Explicit overrides are strict; automatic discovery is best effort.
    pub fn playback_config(&self) -> io::Result<HardwarePlaybackConfig> {
        match self {
            Self::Auto => {
                let inventory = HardwareInventory::discover();
                log::info!(
                    "Hardware selection: auto ({} device(s), hardware order = discovered order)",
                    inventory.devices.len()
                );
                Ok(inventory.playback_config(None))
            }
            Self::Selected(selector) => {
                let inventory = HardwareInventory::discover();
                let device = inventory.resolve(selector)?;
                log::info!(
                    "Selected hardware override: {} ({})",
                    device.device().display(),
                    device.display_name()
                );
                Ok(inventory.playback_config(Some(device.device().to_path_buf())))
            }
        }
    }
}

fn discover_va_devices() -> Vec<HardwareDevice> {
    match try_discover_va_devices() {
        Ok(devices) => devices,
        Err(error) => {
            log::warn!("Cannot discover VA-API hardware; leaving it unavailable: {error}");
            Vec::new()
        }
    }
}

fn try_discover_va_devices() -> io::Result<Vec<HardwareDevice>> {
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
        devices.push(HardwareDevice::VaApi {
            render_node,
            pci_address,
            vendor_id,
            name,
            vaapi,
        });
    }
    devices.sort_by(|left, right| {
        render_node_sort_key(left.device()).cmp(&render_node_sort_key(right.device()))
    });
    for device in &devices {
        let HardwareDevice::VaApi {
            render_node,
            pci_address,
            name,
            vaapi,
            ..
        } = device
        else {
            continue;
        };
        log::info!(
            "VA-API hardware detected: {} [{}] {} (VA-API: {})",
            render_node.display(),
            pci_address.as_deref().unwrap_or("no PCI address"),
            name.as_deref().unwrap_or("Unnamed GPU"),
            vaapi.summary(),
        );
        let postproc = vaapi.postproc.as_ref().map_or_else(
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
            "VA-API details: {} decoders={:?} encoders={:?} postproc={postproc}",
            render_node.display(),
            vaapi.decoders,
            vaapi.encoders,
        );
        log::trace!(
            "VA-API full details: {} vaapi={vaapi:?}",
            render_node.display(),
        );
    }
    Ok(devices)
}

fn discover_v4l2_converters() -> Vec<HardwareDevice> {
    if let Err(error) = gst::init() {
        log::warn!("Cannot initialize GStreamer for V4L2 converter discovery: {error}");
        return Vec::new();
    }
    let labels = match v4l2_labels() {
        Ok(labels) => labels,
        Err(error) => {
            log::debug!("Cannot read V4L2 labels from udev: {error}");
            BTreeMap::new()
        }
    };
    if let Err(error) = gst::Plugin::load_by_name("video4linux2") {
        log::debug!("Cannot load the GStreamer video4linux2 plugin: {error}");
        return Vec::new();
    }
    let mut converters = BTreeMap::new();
    let registry = gst::Registry::get();
    for feature in registry.features_by_plugin("video4linux2") {
        let Ok(factory) = feature.downcast::<gst::ElementFactory>() else {
            continue;
        };
        if !is_v4l2_convert_factory(&factory) {
            continue;
        }
        let Some(device) = v4l2_convert_device_path(&factory) else {
            log::debug!(
                "V4L2 converter factory {} has no usable device property",
                factory.name(),
            );
            continue;
        };
        let device = canonical_device_path(&device);
        converters
            .entry(device)
            .or_insert_with(|| factory.name().to_string());
    }
    let mut devices: Vec<_> = converters
        .into_iter()
        .map(|(device, factory)| {
            let label = labels.get(&device).cloned();
            log::info!(
                "V4L2 converter detected: {} {}",
                device.display(),
                label.as_deref().unwrap_or("(unnamed)"),
            );
            log::debug!(
                "V4L2 converter details: {} factory={factory}",
                device.display(),
            );
            HardwareDevice::V4l2Convert {
                device,
                label,
                factory,
            }
        })
        .collect();
    devices.sort_by(|left, right| {
        video_node_sort_key(left.device()).cmp(&video_node_sort_key(right.device()))
    });
    devices
}

fn is_v4l2_convert_factory(factory: &gst::ElementFactory) -> bool {
    factory
        .plugin()
        .is_some_and(|plugin| plugin.plugin_name() == "video4linux2")
        && factory.klass().split('/').any(|class| class == "Converter")
}

fn v4l2_convert_device_path(factory: &gst::ElementFactory) -> Option<PathBuf> {
    let element = factory.create().build().ok()?;
    element.find_property("device")?;
    let device = element.property::<String>("device");
    let name = device.strip_prefix("/dev/")?;
    is_video_node_name(name).then(|| PathBuf::from(device))
}

fn v4l2_labels() -> io::Result<BTreeMap<PathBuf, String>> {
    let mut enumerator = udev::Enumerator::new()?;
    enumerator.match_subsystem("video4linux")?;
    let mut labels = BTreeMap::new();
    for device in enumerator.scan_devices()? {
        let Some(node) = device.devnode() else {
            continue;
        };
        let label = device
            .property_value("ID_V4L_PRODUCT")
            .and_then(OsStr::to_str)
            .filter(|label| !label.trim().is_empty())
            .map(str::to_owned);
        if let Some(label) = label {
            labels.insert(canonical_device_path(node), label);
        }
    }
    Ok(labels)
}

fn canonical_device_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn paths_match(left: &Path, right: &Path) -> bool {
    canonical_device_path(left) == canonical_device_path(right)
}

fn video_node_number(name: &str) -> Option<u32> {
    let digits = name.strip_prefix("video")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn is_video_node_name(name: &str) -> bool {
    video_node_number(name).is_some()
}

fn video_node_sort_key(path: &Path) -> (u32, PathBuf) {
    let number = path
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(video_node_number)
        .unwrap_or(u32::MAX);
    (number, path.to_path_buf())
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
    ) -> HardwareDevice {
        HardwareDevice::VaApi {
            render_node: render_node.into(),
            pci_address: pci.map(str::to_owned),
            vendor_id: None,
            name: name.map(str::to_owned),
            vaapi,
        }
    }

    fn converter(device: &str, label: Option<&str>, factory: &str) -> HardwareDevice {
        HardwareDevice::V4l2Convert {
            device: device.into(),
            label: label.map(str::to_owned),
            factory: factory.into(),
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
                HardwareSelector::from_str(raw).unwrap(),
                HardwareSelector::RenderNode("/dev/dri/renderD128".into()),
                "{raw:?}"
            );
        }
        assert_eq!(
            HardwareSelector::from_str("0000:0A:00.0").unwrap(),
            HardwareSelector::PciAddress("0000:0a:00.0".into())
        );
        assert_eq!(
            HardwareSelector::from_str(" /dev/video12 ").unwrap(),
            HardwareSelector::V4l2Device("/dev/video12".into())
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
            assert!(HardwareSelector::from_str(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn resolves_strict_gpu_selectors_and_reports_missing_devices() {
        let mut intel_va = VaCapabilities::default();
        intel_va.apply_factory("vah264dec", "h264dec", VaPostprocOutput::default);
        let inventory = HardwareInventory {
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
                converter("/dev/video12", Some("bcm2835-codec-isp"), "v4l2convert"),
            ],
        };
        let by_node = inventory
            .resolve(&HardwareSelector::RenderNode("/dev/dri/renderD129".into()))
            .unwrap();
        assert_eq!(by_node.device(), Path::new("/dev/dri/renderD129"));
        let by_pci = inventory
            .resolve(&HardwareSelector::PciAddress("0000:00:02.0".into()))
            .unwrap();
        assert_eq!(by_pci.display_name(), "Intel Graphics");
        let converter = inventory
            .resolve(&HardwareSelector::V4l2Device("/dev/video12".into()))
            .unwrap();
        assert_eq!(converter.device(), Path::new("/dev/video12"));
        assert_eq!(converter.display_name(), "bcm2835-codec-isp");
        assert!(matches!(
            converter,
            HardwareDevice::V4l2Convert { factory, .. } if factory == "v4l2convert"
        ));

        let missing = inventory
            .resolve(&HardwareSelector::RenderNode("/dev/dri/renderD130".into()))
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
        let inventory = HardwareInventory {
            devices: vec![
                gpu(
                    "/dev/dri/renderD128",
                    Some("0000:00:02.0"),
                    Some("Intel Graphics"),
                    vaapi,
                ),
                converter("/dev/video12", Some("bcm2835-codec-isp"), "v4l2convert"),
            ],
        };
        let config = inventory.playback_config(Some("/dev/dri/renderD128".into()));
        assert_eq!(
            config.selected_device.as_deref(),
            Some(Path::new("/dev/dri/renderD128"))
        );
        assert_eq!(config.capabilities.len(), 2);
        assert!(matches!(
            &config.capabilities[1].backend,
            HardwarePipelineBackend::V4l2Convert { factory } if factory == "v4l2convert"
        ));
        let capabilities = &config.capabilities[0];
        assert_eq!(capabilities.label.as_deref(), Some("Intel Graphics"));
        let HardwarePipelineBackend::VaApi {
            decoders, postproc, ..
        } = &capabilities.backend
        else {
            panic!("expected VA-API capabilities");
        };
        assert_eq!(decoders.get("jpeg").map(String::as_str), Some("vajpegdec"));
        let postproc = postproc.as_ref().unwrap();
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
        let inventory = HardwareInventory {
            devices: vec![
                gpu(
                    "/dev/dri/renderD128",
                    Some("0000:00:02.0"),
                    Some("Intel Graphics"),
                    vaapi,
                ),
                converter("/dev/video12", Some("bcm2835-codec-isp"), "v4l2convert"),
            ],
        };
        assert_eq!(
            inventory.format(),
            "Hardware accelerators (--gpu):\n  /dev/dri/renderD128  0000:00:02.0  Intel Graphics  [VA-API: decode jpeg]\n  /dev/video12  bcm2835-codec-isp  [V4L2 convert]\n"
        );
        assert_eq!(
            HardwareInventory::default().format(),
            "Hardware accelerators (--gpu):\n  (none detected)\n"
        );
    }
}
