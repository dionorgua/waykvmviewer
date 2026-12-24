//! DRM/GPU inventory and VA-API capability discovery.
//!
//! Inventory discovery is read-only: udev supplies DRM render nodes and PCI
//! metadata, while GStreamer's VA-API element factories expose each device's
//! decoder, encoder, and postprocessing capabilities.

use crate::discovery::database_name;
use gstreamer::{self as gst, prelude::*};
use std::{
    collections::{BTreeMap, BTreeSet},
    ffi::OsStr,
    fmt, io,
    path::{Path, PathBuf},
};

/// One DRM render node and the capabilities available on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuDevice {
    pub render_node: PathBuf,
    /// PCI slot name such as `0000:00:02.0`, when the render node has a PCI parent.
    pub pci_address: Option<String>,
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
            let name = pci.as_ref().and_then(database_name);
            let vaapi = va_capabilities
                .get(&render_node)
                .cloned()
                .unwrap_or_default();
            devices.push(GpuDevice {
                render_node,
                pci_address,
                name,
                vaapi,
            });
        }
        devices.sort_by(|left, right| {
            render_node_sort_key(&left.render_node).cmp(&render_node_sort_key(&right.render_node))
        });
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
    /// Strictly resolve an explicit override before startup discovery.
    /// Automatic selection is deferred until playback selection uses the inventory.
    pub fn resolve(&self) -> io::Result<Option<GpuDevice>> {
        match self {
            Self::Auto => Ok(None),
            Self::Selected(selector) => {
                let inventory = GpuInventory::discover()?;
                inventory.resolve(selector).cloned().map(Some)
            }
        }
    }
}

/// GStreamer VA-API operations available on one render node.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct VaCapabilities {
    pub decoders: BTreeSet<String>,
    pub encoders: BTreeSet<String>,
    pub postproc: bool,
}

impl VaCapabilities {
    pub fn is_empty(&self) -> bool {
        self.decoders.is_empty() && self.encoders.is_empty() && !self.postproc
    }

    pub fn can_decode(&self, codec: &str) -> bool {
        self.decoders.contains(codec)
    }

    pub fn can_encode(&self, codec: &str) -> bool {
        self.encoders.contains(codec)
    }

    pub fn summary(&self) -> String {
        if self.is_empty() {
            return "none".into();
        }
        let mut parts = Vec::new();
        if !self.decoders.is_empty() {
            parts.push(format!("decode {}", join_set(&self.decoders)));
        }
        if !self.encoders.is_empty() {
            parts.push(format!("encode {}", join_set(&self.encoders)));
        }
        if self.postproc {
            parts.push("postproc".into());
        }
        parts.join("; ")
    }

    fn apply_operation(&mut self, operation: &str) {
        if operation == "postproc" {
            self.postproc = true;
        } else if let Some(codec) = operation.strip_suffix("dec")
            && !codec.is_empty()
        {
            self.decoders.insert(codec.to_owned());
        } else if let Some(codec) = operation
            .strip_suffix("lpenc")
            .or_else(|| operation.strip_suffix("enc"))
            && !codec.is_empty()
        {
            self.encoders.insert(codec.to_owned());
        }
    }
}

fn join_set(values: &BTreeSet<String>) -> String {
    values.iter().cloned().collect::<Vec<_>>().join(", ")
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
        apply_va_factory(&mut capabilities, name.as_str(), || {
            default_va_device_path(&factory)
        });
    }
    capabilities
}

fn apply_va_factory(
    capabilities: &mut BTreeMap<PathBuf, VaCapabilities>,
    name: &str,
    default_device_path: impl FnOnce() -> Option<PathBuf>,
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
        .apply_operation(parsed.operation);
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

fn pci_address(device: &udev::Device) -> Option<String> {
    let value = device
        .property_value("PCI_SLOT_NAME")
        .and_then(OsStr::to_str)
        .or_else(|| device.sysname().to_str())?
        .trim();
    (!value.is_empty()).then(|| value.to_ascii_lowercase())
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
            name: name.map(str::to_owned),
            vaapi,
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
        apply_va_factory(&mut capabilities, "vah264dec", || {
            Some(PathBuf::from("/dev/dri/renderD128"))
        });
        apply_va_factory(&mut capabilities, "vapostproc", || {
            Some(PathBuf::from("/dev/dri/renderD129"))
        });
        apply_va_factory(&mut capabilities, "varenderD42jpegdec", || {
            panic!("device-specific factory must not query the default device")
        });

        let render128 = capabilities.get(Path::new("/dev/dri/renderD128")).unwrap();
        assert_eq!(render128.decoders, BTreeSet::from(["h264".into()]));
        assert!(!render128.postproc);

        let render129 = capabilities.get(Path::new("/dev/dri/renderD129")).unwrap();
        assert!(render129.decoders.is_empty());
        assert!(render129.postproc);

        let render42 = capabilities.get(Path::new("/dev/dri/renderD42")).unwrap();
        assert!(render42.can_decode("jpeg"));
    }

    #[test]
    fn classifies_decode_encode_and_postproc_operations() {
        let mut capabilities = VaCapabilities::default();
        for operation in [
            "av1dec",
            "h264dec",
            "jpegdec",
            "h264enc",
            "h264lpenc",
            "jpegenc",
            "postproc",
            "vp9alphadecodebin",
        ] {
            capabilities.apply_operation(operation);
        }
        assert_eq!(
            capabilities.decoders,
            BTreeSet::from(["av1".into(), "h264".into(), "jpeg".into()])
        );
        assert_eq!(
            capabilities.encoders,
            BTreeSet::from(["h264".into(), "jpeg".into()])
        );
        assert!(capabilities.postproc);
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
        intel_va.apply_operation("h264dec");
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
    fn formats_gpu_inventory_with_identifiers_names_and_capabilities() {
        let mut vaapi = VaCapabilities::default();
        vaapi.apply_operation("jpegdec");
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
