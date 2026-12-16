//! Device selection specs and inventory-backed candidate resolution.

use crate::{
    device::{Device, Subsystem, UsbId},
    hardware::{
        Ch9329HidTransport, ControllerKind, ExtronScaler, MetadataProtocol, Ms21xxMetadata,
        ScalerProtocol, V4lCapture,
    },
};
use std::{
    fmt, io,
    path::{Path, PathBuf},
    str::FromStr,
};

/// One CLI device-selection specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DeviceSpec {
    Auto,
    UsbId(UsbId),
    Path(PathBuf),
    Follow(PathBuf),
}

impl fmt::Display for DeviceSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => formatter.write_str("auto"),
            Self::UsbId(id) => write!(formatter, "0x{:04x}:0x{:04x}", id.vendor_id, id.product_id),
            Self::Path(path) => write!(formatter, "{}", path.display()),
            Self::Follow(path) => write!(formatter, "follow:{}", path.display()),
        }
    }
}

impl FromStr for DeviceSpec {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        if text.is_empty() {
            return Err("Device spec cannot be empty".into());
        }
        if text
            .get(..7)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("follow:"))
        {
            let path = parse_device_path(&text[7..], raw)?;
            return Ok(Self::Follow(path));
        }
        if text.starts_with('/') {
            return parse_device_path(text, raw).map(Self::Path);
        }
        if let Some((vendor, product)) = text.split_once(':') {
            let vendor_id = parse_hex_id(vendor)
                .ok_or_else(|| format!("Invalid vendor ID {vendor:?} in device spec {raw:?}"))?;
            let product_id = parse_hex_id(product)
                .ok_or_else(|| format!("Invalid product ID {product:?} in device spec {raw:?}"))?;
            return Ok(Self::UsbId(UsbId {
                vendor_id,
                product_id,
            }));
        }
        Err(format!(
            "Invalid device spec {raw:?}: expected auto, VID:PID, /dev/..., or follow:/dev/..."
        ))
    }
}

fn parse_device_path(value: &str, raw: &str) -> Result<PathBuf, String> {
    let value = value.trim();
    if !value.starts_with("/dev/") {
        return Err(format!(
            "Invalid device path {value:?} in device spec {raw:?}: expected /dev/..."
        ));
    }
    Ok(PathBuf::from(value))
}

fn parse_hex_id(value: &str) -> Option<u16> {
    let value = value.trim();
    let value = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    (!value.is_empty())
        .then(|| u16::from_str_radix(value, 16).ok())
        .flatten()
}

/// Matches inventory devnodes directly or through a user-supplied symlink.
pub(crate) fn path_matches(devnode: &Path, requested: &Path) -> bool {
    devnode == requested
        || std::fs::canonicalize(requested).is_ok_and(|canonical| canonical == devnode)
}

impl DeviceSpec {
    /// Converts a sticky path spec into a follow spec; other specs are unchanged.
    pub(crate) fn follow_paths(&mut self) {
        if let Self::Path(path) = self {
            *self = Self::Follow(path.clone());
        }
    }
}

/// One CLI capture-selection specification. `auto-or-none` may start without
/// a capture endpoint, `none` disables capture, and explicit device specs
/// remain required.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum CaptureSpec {
    #[default]
    Auto,
    AutoOrNone,
    None,
    Device(DeviceSpec),
}

impl fmt::Display for CaptureSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => formatter.write_str("auto"),
            Self::AutoOrNone => formatter.write_str("auto-or-none"),
            Self::None => formatter.write_str("none"),
            Self::Device(spec) => spec.fmt(formatter),
        }
    }
}

impl FromStr for CaptureSpec {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("auto") {
            Ok(Self::Auto)
        } else if text.eq_ignore_ascii_case("auto-or-none") {
            Ok(Self::AutoOrNone)
        } else if text.eq_ignore_ascii_case("none") {
            Ok(Self::None)
        } else {
            DeviceSpec::from_str(raw).map(Self::Device)
        }
    }
}

impl CaptureSpec {
    pub(crate) fn selector(&self) -> Selector {
        match self {
            Self::Auto => Selector::new(DeviceRole::Capture, DeviceSpec::Auto),
            Self::AutoOrNone => Selector::optional(DeviceRole::Capture, DeviceSpec::Auto),
            Self::None => Selector::disabled(DeviceRole::Capture),
            Self::Device(spec) => Selector::new(DeviceRole::Capture, spec.clone()),
        }
    }

    pub(crate) fn follow_paths(&mut self) {
        if let Self::Device(spec) = self {
            spec.follow_paths();
        }
    }
}

/// One CLI metadata-selection specification. `capture` pairs with the
/// selected capture device; everything else follows the shared device syntax.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum MetadataSpec {
    #[default]
    Capture,
    AutoOrNone,
    None,
    Device(DeviceSpec),
}

impl fmt::Display for MetadataSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Capture => formatter.write_str("capture"),
            Self::AutoOrNone => formatter.write_str("auto-or-none"),
            Self::None => formatter.write_str("none"),
            Self::Device(spec) => spec.fmt(formatter),
        }
    }
}

impl FromStr for MetadataSpec {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("capture") {
            Ok(Self::Capture)
        } else if text.eq_ignore_ascii_case("auto-or-none") {
            Ok(Self::AutoOrNone)
        } else if text.eq_ignore_ascii_case("none") {
            Ok(Self::None)
        } else {
            DeviceSpec::from_str(raw).map(Self::Device)
        }
    }
}

impl MetadataSpec {
    pub(crate) fn follow_paths(&mut self) {
        if let Self::Device(spec) = self {
            spec.follow_paths();
        }
    }
}

/// One CLI HID-selection specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HidSpec {
    AutoOrNone,
    None,
    Device(DeviceSpec),
}

impl Default for HidSpec {
    fn default() -> Self {
        Self::Device(DeviceSpec::Auto)
    }
}

impl fmt::Display for HidSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AutoOrNone => formatter.write_str("auto-or-none"),
            Self::None => formatter.write_str("none"),
            Self::Device(spec) => spec.fmt(formatter),
        }
    }
}

impl FromStr for HidSpec {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("auto-or-none") {
            Ok(Self::AutoOrNone)
        } else if text.eq_ignore_ascii_case("none") {
            Ok(Self::None)
        } else {
            DeviceSpec::from_str(raw).map(Self::Device)
        }
    }
}

impl HidSpec {
    pub(crate) fn follow_paths(&mut self) {
        if let Self::Device(spec) = self {
            spec.follow_paths();
        }
    }
}

/// One CLI scaler-selection specification.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ScalerSpec {
    #[default]
    AutoOrNone,
    Auto,
    None,
    Device(DeviceSpec),
}

impl fmt::Display for ScalerSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AutoOrNone => formatter.write_str("auto-or-none"),
            Self::Auto => formatter.write_str("auto"),
            Self::None => formatter.write_str("none"),
            Self::Device(spec) => spec.fmt(formatter),
        }
    }
}

impl FromStr for ScalerSpec {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("auto-or-none") {
            Ok(Self::AutoOrNone)
        } else if text.eq_ignore_ascii_case("auto") {
            Ok(Self::Auto)
        } else if text.eq_ignore_ascii_case("none") {
            Ok(Self::None)
        } else {
            DeviceSpec::from_str(raw).map(Self::Device)
        }
    }
}

impl ScalerSpec {
    pub(crate) fn follow_paths(&mut self) {
        if let Self::Device(spec) = self {
            spec.follow_paths();
        }
    }
}

/// One explicit audio-source selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioDeviceSpec {
    /// Exact PipeWire/Pulse source node name.
    Node(String),
    /// Unique audio source on a USB device.
    UsbId(UsbId),
}

impl fmt::Display for AudioDeviceSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Node(name) => write!(formatter, "node:{name}"),
            Self::UsbId(id) => write!(formatter, "0x{:04x}:0x{:04x}", id.vendor_id, id.product_id),
        }
    }
}

impl FromStr for AudioDeviceSpec {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if let Some(name) = text.strip_prefix("node:") {
            if name.is_empty() {
                return Err("Audio node selector cannot be empty".into());
            }
            return Ok(Self::Node(name.into()));
        }
        if text.starts_with('/') {
            return Err(format!(
                "Audio source {raw:?} is a device path; use node:<name> or VID:PID"
            ));
        }
        match DeviceSpec::from_str(text)? {
            DeviceSpec::UsbId(id) => Ok(Self::UsbId(id)),
            DeviceSpec::Path(_) => Err(
                "Audio source selectors do not accept /dev/... paths; use node:<name> or VID:PID"
                    .into(),
            ),
            DeviceSpec::Follow(path) => Err(format!(
                "follow:{} is not supported for audio; use a node or USB selector",
                path.display()
            )),
            DeviceSpec::Auto => Err("Use auto without a device selector".into()),
        }
    }
}

/// One CLI audio-selection specification.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AudioSpec {
    #[default]
    Auto,
    AutoOrNone,
    None,
    Device(AudioDeviceSpec),
}

impl fmt::Display for AudioSpec {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => formatter.write_str("auto"),
            Self::AutoOrNone => formatter.write_str("auto-or-none"),
            Self::None => formatter.write_str("none"),
            Self::Device(spec) => spec.fmt(formatter),
        }
    }
}

impl FromStr for AudioSpec {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("auto") {
            Ok(Self::Auto)
        } else if text.eq_ignore_ascii_case("auto-or-none") {
            Ok(Self::AutoOrNone)
        } else if text.eq_ignore_ascii_case("none") {
            Ok(Self::None)
        } else {
            AudioDeviceSpec::from_str(raw).map(Self::Device)
        }
    }
}

/// A role that owns one or more endpoint kinds on a physical USB device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(
    dead_code,
    reason = "roles are wired incrementally; the selector is shared"
)]
pub(crate) enum DeviceRole {
    Capture,
    Metadata,
    Hid,
    Scaler,
}

impl DeviceRole {
    pub(crate) fn subsystem(self) -> Subsystem {
        match self {
            Self::Capture => Subsystem::Video4Linux,
            Self::Metadata => Subsystem::Hidraw,
            Self::Hid | Self::Scaler => Subsystem::Tty,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Capture => "video capture",
            Self::Metadata => "capture metadata",
            Self::Hid => "HID controller",
            Self::Scaler => "Extron scaler",
        }
    }

    fn auto_candidates(self, devices: &[Device]) -> Vec<&Device> {
        match self {
            Self::Capture => V4lCapture::find(devices),
            Self::Metadata => Ms21xxMetadata::find(devices),
            Self::Hid => Ch9329HidTransport::find(devices),
            Self::Scaler => ExtronScaler::find(devices),
        }
    }

    fn all(self, devices: &[Device]) -> Vec<&Device> {
        devices
            .iter()
            .filter(|device| device.subsystem == self.subsystem())
            .collect()
    }
}

/// Resolves one role's inventory candidates, retaining follow state.
#[derive(Debug)]
pub(crate) struct Selector {
    role: DeviceRole,
    spec: DeviceSpec,
    supported_only: bool,
    optional: bool,
    disabled: bool,
    followed: Option<UsbId>,
}

impl Selector {
    /// Finalizes discovery into a session binding. Only explicit sticky paths
    /// retain a locator; automatic and follow selections retain the USB type.
    pub(crate) fn bind(mut self, device: Option<&Device>) -> io::Result<Self> {
        let Some(device) = device else {
            return Ok(Self::disabled(self.role));
        };
        if !matches!(self.spec, DeviceSpec::Path(_)) {
            self.spec = DeviceSpec::UsbId(device.usb_id().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("Cannot bind {} without a USB identity", self.role.label()),
                )
            })?);
        }
        // Compatibility matching belongs to discovery. Reconnection uses only
        // the binding and the backend configuration already chosen at startup.
        self.supported_only = false;
        self.optional = false;
        self.followed = None;
        Ok(self)
    }

    pub(crate) fn new(role: DeviceRole, spec: DeviceSpec) -> Self {
        Self {
            role,
            spec,
            supported_only: false,
            optional: false,
            disabled: false,
            followed: None,
        }
    }

    /// Selects one match when present while allowing zero matches.
    pub(crate) fn optional(role: DeviceRole, spec: DeviceSpec) -> Self {
        Self {
            role,
            spec,
            supported_only: false,
            optional: true,
            disabled: false,
            followed: None,
        }
    }

    /// Disables the role with no candidates and no recovery matches.
    pub(crate) fn disabled(role: DeviceRole) -> Self {
        Self {
            role,
            spec: DeviceSpec::Auto,
            supported_only: false,
            optional: true,
            disabled: true,
            followed: None,
        }
    }

    /// Restricts explicit specs to the role's supported-device matcher.
    pub(crate) fn supported(role: DeviceRole, spec: DeviceSpec) -> Self {
        Self {
            role,
            spec,
            supported_only: true,
            optional: false,
            disabled: false,
            followed: None,
        }
    }

    pub(crate) fn is_required(&self) -> bool {
        !self.optional
    }

    pub(crate) fn is_disabled(&self) -> bool {
        self.disabled
    }

    pub(crate) fn candidates<'a>(&mut self, devices: &'a [Device]) -> Vec<&'a Device> {
        if self.disabled {
            return Vec::new();
        }
        let base = if self.supported_only || matches!(self.spec, DeviceSpec::Auto) {
            self.role.auto_candidates(devices)
        } else {
            self.role.all(devices)
        };
        self.match_base(base)
    }

    /// Resolves the same spec against every endpoint in the role subsystem,
    /// bypassing the supported-device filter. Used only for diagnostics.
    pub(crate) fn candidates_ignoring_support<'a>(
        &mut self,
        devices: &'a [Device],
    ) -> Vec<&'a Device> {
        if self.disabled {
            return Vec::new();
        }
        self.match_base(self.role.all(devices))
    }

    fn match_base<'a>(&mut self, base: Vec<&'a Device>) -> Vec<&'a Device> {
        match &self.spec {
            DeviceSpec::Auto => base,
            DeviceSpec::UsbId(id) => base
                .into_iter()
                .filter(|device| device.usb_id() == Some(*id))
                .collect(),
            DeviceSpec::Path(path) => base
                .into_iter()
                .filter(|device| path_matches(&device.devnode, path))
                .collect(),
            DeviceSpec::Follow(path) => {
                let id = if let Some(id) = self.followed {
                    id
                } else {
                    let matches = base
                        .iter()
                        .copied()
                        .filter(|device| path_matches(&device.devnode, path))
                        .collect::<Vec<_>>();
                    let [device] = matches.as_slice() else {
                        return matches;
                    };
                    let Some(id) = device.usb_id() else {
                        return Vec::new();
                    };
                    self.followed = Some(id);
                    id
                };
                // Check the resolved identity on the first scan too: naming a
                // path cannot disambiguate a binding shared by multiple units.
                base.into_iter()
                    .filter(|device| device.usb_id() == Some(id))
                    .collect()
            }
        }
    }
}

/// Metadata candidates for either paired capture identity or an explicit spec.
#[derive(Debug)]
pub(crate) struct MetadataSelection {
    endpoint: MetadataEndpoint,
    protocol: Option<MetadataProtocol>,
}

#[derive(Debug)]
enum MetadataEndpoint {
    Capture(Option<UsbId>),
    AutoOrNone,
    Explicit(Selector),
    Disabled,
}

impl MetadataSelection {
    pub(crate) fn bind(self, device: Option<&Device>) -> io::Result<Self> {
        let Some(device) = device else {
            return Ok(Self::new(&MetadataSpec::None, None, None));
        };
        let protocol = self
            .protocol
            .or_else(|| Ms21xxMetadata::protocol_for(device))
            .ok_or_else(|| binding_protocol_error(DeviceRole::Metadata, device))?;
        let selector = match self.endpoint {
            MetadataEndpoint::Explicit(selector) => selector,
            _ => Selector::new(DeviceRole::Metadata, DeviceSpec::Auto),
        };
        Ok(Self {
            endpoint: MetadataEndpoint::Explicit(selector.bind(Some(device))?),
            protocol: Some(protocol),
        })
    }

    pub(crate) fn new(
        spec: &MetadataSpec,
        capture: Option<&Device>,
        protocol: Option<MetadataProtocol>,
    ) -> Self {
        let endpoint = match spec {
            MetadataSpec::Capture => MetadataEndpoint::Capture(capture.and_then(Device::usb_id)),
            MetadataSpec::AutoOrNone => MetadataEndpoint::AutoOrNone,
            MetadataSpec::None => MetadataEndpoint::Disabled,
            MetadataSpec::Device(spec) => {
                let selector = if protocol.is_some() {
                    Selector::new(DeviceRole::Metadata, spec.clone())
                } else {
                    Selector::supported(DeviceRole::Metadata, spec.clone())
                };
                MetadataEndpoint::Explicit(selector)
            }
        };
        Self { endpoint, protocol }
    }

    /// Updates capture pairing while retaining any explicit selector/follow state.
    pub(crate) fn set_capture(&mut self, capture: Option<&Device>) {
        if matches!(self.endpoint, MetadataEndpoint::Capture(_)) {
            self.endpoint = MetadataEndpoint::Capture(capture.and_then(Device::usb_id));
        }
    }

    pub(crate) fn candidates<'a>(&mut self, devices: &'a [Device]) -> Vec<&'a Device> {
        match &mut self.endpoint {
            MetadataEndpoint::Capture(Some(id)) => {
                let base = if self.protocol.is_some() {
                    DeviceRole::Metadata.all(devices)
                } else {
                    Ms21xxMetadata::find(devices)
                };
                base.into_iter()
                    .filter(|device| device.usb_id() == Some(*id))
                    .collect()
            }
            MetadataEndpoint::Capture(None) => Vec::new(),
            MetadataEndpoint::AutoOrNone => DeviceRole::Metadata.auto_candidates(devices),
            MetadataEndpoint::Explicit(selector) => selector.candidates(devices),
            MetadataEndpoint::Disabled => Vec::new(),
        }
    }

    pub(crate) fn is_required(&self) -> bool {
        matches!(
            self.endpoint,
            MetadataEndpoint::Capture(Some(_)) | MetadataEndpoint::Explicit(_)
        )
    }

    pub(crate) fn is_disabled(&self) -> bool {
        matches!(self.endpoint, MetadataEndpoint::Disabled)
    }

    pub(crate) fn protocol(&self) -> Option<MetadataProtocol> {
        match self.endpoint {
            MetadataEndpoint::Disabled => None,
            _ => self.protocol,
        }
    }

    /// Finds a matching endpoint that the supported-device filter rejected.
    /// Only meaningful when no protocol override is set.
    pub(crate) fn first_unsupported_match<'a>(
        &mut self,
        devices: &'a [Device],
    ) -> Option<&'a Device> {
        if self.protocol.is_some() {
            return None;
        }
        match &mut self.endpoint {
            MetadataEndpoint::Capture(Some(id)) => DeviceRole::Metadata
                .all(devices)
                .into_iter()
                .find(|device| device.usb_id() == Some(*id)),
            MetadataEndpoint::Capture(None) => None,
            MetadataEndpoint::Explicit(selector) => selector
                .candidates_ignoring_support(devices)
                .into_iter()
                .next(),
            MetadataEndpoint::AutoOrNone | MetadataEndpoint::Disabled => None,
        }
    }
}

/// HID candidates and any forced backend configuration.
#[derive(Debug)]
pub(crate) struct HidSelection {
    endpoint: HidEndpoint,
    protocol: Option<ControllerKind>,
    baud_rate: Option<u32>,
}

#[derive(Debug)]
enum HidEndpoint {
    AutoOrNone,
    Device(Selector),
    Disabled,
}

impl HidSelection {
    pub(crate) fn bind(self, device: Option<&Device>) -> io::Result<Self> {
        let Some(device) = device else {
            return Ok(Self::new(&HidSpec::None, None, None));
        };
        let protocol = self
            .protocol
            .or_else(|| {
                device
                    .usb_id()
                    .and_then(Ch9329HidTransport::controller_kind)
            })
            .ok_or_else(|| binding_protocol_error(DeviceRole::Hid, device))?;
        let selector = match self.endpoint {
            HidEndpoint::Device(selector) => selector,
            _ => Selector::new(DeviceRole::Hid, DeviceSpec::Auto),
        };
        Ok(Self {
            endpoint: HidEndpoint::Device(selector.bind(Some(device))?),
            protocol: Some(protocol),
            baud_rate: Some(self.baud_rate.unwrap_or(protocol.baud_rate())),
        })
    }

    pub(crate) fn new(
        spec: &HidSpec,
        protocol: Option<ControllerKind>,
        baud_rate: Option<u32>,
    ) -> Self {
        let endpoint = match spec {
            HidSpec::AutoOrNone => HidEndpoint::AutoOrNone,
            HidSpec::None => HidEndpoint::Disabled,
            HidSpec::Device(spec) => {
                let selector = if protocol.is_some() {
                    Selector::new(DeviceRole::Hid, spec.clone())
                } else {
                    Selector::supported(DeviceRole::Hid, spec.clone())
                };
                HidEndpoint::Device(selector)
            }
        };
        Self {
            endpoint,
            protocol,
            baud_rate,
        }
    }

    pub(crate) fn candidates<'a>(&mut self, devices: &'a [Device]) -> Vec<&'a Device> {
        match &mut self.endpoint {
            HidEndpoint::AutoOrNone => DeviceRole::Hid.auto_candidates(devices),
            HidEndpoint::Device(selector) => selector.candidates(devices),
            HidEndpoint::Disabled => Vec::new(),
        }
    }

    pub(crate) fn first_unsupported_match<'a>(
        &mut self,
        devices: &'a [Device],
    ) -> Option<&'a Device> {
        if self.protocol.is_some() {
            return None;
        }
        match &mut self.endpoint {
            HidEndpoint::Device(selector) => selector
                .candidates_ignoring_support(devices)
                .into_iter()
                .next(),
            HidEndpoint::AutoOrNone | HidEndpoint::Disabled => None,
        }
    }

    pub(crate) fn protocol(&self) -> Option<ControllerKind> {
        match self.endpoint {
            HidEndpoint::Disabled => None,
            HidEndpoint::AutoOrNone | HidEndpoint::Device(_) => self.protocol,
        }
    }

    pub(crate) fn baud_rate(&self) -> Option<u32> {
        match self.endpoint {
            HidEndpoint::Disabled => None,
            HidEndpoint::AutoOrNone | HidEndpoint::Device(_) => self.baud_rate,
        }
    }

    pub(crate) fn is_required(&self) -> bool {
        matches!(self.endpoint, HidEndpoint::Device(_))
    }

    #[cfg(test)]
    pub(crate) fn is_disabled(&self) -> bool {
        matches!(self.endpoint, HidEndpoint::Disabled)
    }
}

/// Scaler candidates with optional/required/disabled policy and backend overrides.
#[derive(Debug)]
pub(crate) struct ScalerSelection {
    endpoint: ScalerEndpoint,
    protocol: Option<ScalerProtocol>,
    baud_rate: Option<u32>,
}

#[derive(Debug)]
enum ScalerEndpoint {
    AutoOrNone,
    Auto,
    Device(Selector),
    Disabled,
}

impl ScalerSelection {
    pub(crate) fn bind(self, device: Option<&Device>) -> io::Result<Self> {
        let Some(device) = device else {
            return Ok(Self::new(&ScalerSpec::None, None, None));
        };
        let protocol = self
            .protocol
            .or_else(|| ExtronScaler::protocol_for(device))
            .ok_or_else(|| binding_protocol_error(DeviceRole::Scaler, device))?;
        let selector = match self.endpoint {
            ScalerEndpoint::Device(selector) => selector,
            _ => Selector::new(DeviceRole::Scaler, DeviceSpec::Auto),
        };
        Ok(Self {
            endpoint: ScalerEndpoint::Device(selector.bind(Some(device))?),
            protocol: Some(protocol),
            baud_rate: Some(self.baud_rate.unwrap_or(protocol.baud_rate())),
        })
    }

    pub(crate) fn new(
        spec: &ScalerSpec,
        protocol: Option<ScalerProtocol>,
        baud_rate: Option<u32>,
    ) -> Self {
        let endpoint = match spec {
            ScalerSpec::AutoOrNone => ScalerEndpoint::AutoOrNone,
            ScalerSpec::Auto => ScalerEndpoint::Auto,
            ScalerSpec::None => ScalerEndpoint::Disabled,
            ScalerSpec::Device(spec) => {
                let selector = if protocol.is_some() {
                    Selector::new(DeviceRole::Scaler, spec.clone())
                } else {
                    Selector::supported(DeviceRole::Scaler, spec.clone())
                };
                ScalerEndpoint::Device(selector)
            }
        };
        Self {
            endpoint,
            protocol,
            baud_rate,
        }
    }

    pub(crate) fn candidates<'a>(&mut self, devices: &'a [Device]) -> Vec<&'a Device> {
        match &mut self.endpoint {
            ScalerEndpoint::AutoOrNone | ScalerEndpoint::Auto => {
                DeviceRole::Scaler.auto_candidates(devices)
            }
            ScalerEndpoint::Device(selector) => selector.candidates(devices),
            ScalerEndpoint::Disabled => Vec::new(),
        }
    }

    pub(crate) fn first_unsupported_match<'a>(
        &mut self,
        devices: &'a [Device],
    ) -> Option<&'a Device> {
        if self.protocol.is_some() {
            return None;
        }
        match &mut self.endpoint {
            ScalerEndpoint::Device(selector) => selector
                .candidates_ignoring_support(devices)
                .into_iter()
                .next(),
            _ => None,
        }
    }

    pub(crate) fn is_required(&self) -> bool {
        matches!(
            self.endpoint,
            ScalerEndpoint::Auto | ScalerEndpoint::Device(_)
        )
    }

    pub(crate) fn is_disabled(&self) -> bool {
        matches!(self.endpoint, ScalerEndpoint::Disabled)
    }

    pub(crate) fn protocol(&self) -> Option<ScalerProtocol> {
        if self.is_disabled() {
            None
        } else {
            self.protocol
        }
    }

    pub(crate) fn baud_rate(&self) -> Option<u32> {
        if self.is_disabled() {
            None
        } else {
            self.baud_rate
        }
    }
}

fn binding_protocol_error(role: DeviceRole, device: &Device) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "Cannot bind {} protocol for {}",
            role.label(),
            device.devnode.display()
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        CaptureSpec, DeviceRole, DeviceSpec, HidSelection, HidSpec, MetadataSelection,
        MetadataSpec, ScalerSelection, ScalerSpec, Selector,
    };
    use crate::device::{Device, Subsystem, UsbId, UsbIdentity};
    use crate::hardware::{ControllerKind, MetadataProtocol, ScalerProtocol};
    use std::{path::PathBuf, str::FromStr};

    fn device(path: &str, subsystem: Subsystem, vendor_id: u16, product_id: u16) -> Device {
        Device {
            subsystem,
            devnode: path.into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id,
                    product_id,
                },
                syspath: format!("/sys/devices/test-{path}").into(),
                link_speed_kbps: None,
            }),
            name: None,
        }
    }

    fn non_usb_device(path: &str) -> Device {
        Device {
            subsystem: Subsystem::Tty,
            devnode: path.into(),
            usb: None,
            name: None,
        }
    }

    fn inventory() -> Vec<Device> {
        vec![
            device("/dev/video0", Subsystem::Video4Linux, 0x345f, 0x2132),
            device("/dev/video1", Subsystem::Video4Linux, 0x1234, 0x5678),
            device("/dev/hidraw0", Subsystem::Hidraw, 0x345f, 0x2132),
            device("/dev/ttyACM0", Subsystem::Tty, 0x1a86, 0xfe0c),
        ]
    }

    #[test]
    fn session_binding_preserves_usb_type_or_explicit_path() {
        for role in [
            DeviceRole::Capture,
            DeviceRole::Metadata,
            DeviceRole::Hid,
            DeviceRole::Scaler,
        ] {
            let original = device("/dev/original", role.subsystem(), 0x1234, 0x5678);
            for spec in [
                DeviceSpec::Auto,
                DeviceSpec::UsbId(original.usb_id().unwrap()),
                DeviceSpec::Follow(original.devnode.clone()),
                DeviceSpec::Path(original.devnode.clone()),
            ] {
                let sticky = matches!(spec, DeviceSpec::Path(_));
                let mut bound = Selector::new(role, spec).bind(Some(&original)).unwrap();
                assert!(bound.candidates(&[]).is_empty());
                let mut replacement = original.clone();
                replacement.devnode = "/dev/renumbered".into();
                replacement.usb.as_mut().unwrap().syspath = "/sys/different-port".into();
                assert_eq!(bound.candidates(&[replacement]).len(), usize::from(!sticky));

                let different = device("/dev/original", role.subsystem(), 0xabcd, 0xef01);
                assert_eq!(bound.candidates(&[different]).len(), usize::from(sticky));

                let mut second = original.clone();
                second.devnode = "/dev/second".into();
                let duplicates = [original.clone(), second];
                assert_eq!(
                    bound.candidates(&duplicates).len(),
                    if sticky { 1 } else { 2 }
                );
            }
        }
    }

    #[test]
    fn sticky_backend_configuration_is_resolved_once_and_overrides_are_preserved() {
        let hid_device = device("/dev/controller", Subsystem::Tty, 0x1a86, 0xfe0c);
        let metadata_device = device("/dev/metadata", Subsystem::Hidraw, 0x345f, 0x2132);
        let scaler_device = device("/dev/scaler", Subsystem::Tty, 0x1ce2, 0x0002);
        for forced in [false, true] {
            let hid_protocol = forced.then_some(ControllerKind::Ch9329);
            let metadata_protocol = forced.then_some(MetadataProtocol::Ms2109);
            let scaler_protocol = forced.then_some(ScalerProtocol::ExtronSis);
            let baud = forced.then_some(57_600);
            let mut hid = HidSelection::new(
                &HidSpec::Device(DeviceSpec::Path(hid_device.devnode.clone())),
                hid_protocol,
                baud,
            )
            .bind(Some(&hid_device))
            .unwrap();
            let mut metadata = MetadataSelection::new(
                &MetadataSpec::Device(DeviceSpec::Path(metadata_device.devnode.clone())),
                None,
                metadata_protocol,
            )
            .bind(Some(&metadata_device))
            .unwrap();
            let mut scaler = ScalerSelection::new(
                &ScalerSpec::Device(DeviceSpec::Path(scaler_device.devnode.clone())),
                scaler_protocol,
                baud,
            )
            .bind(Some(&scaler_device))
            .unwrap();
            // Reusing an explicit path does not choose another backend profile.
            assert_eq!(
                hid.candidates(&[device("/dev/controller", Subsystem::Tty, 0x1234, 0x5678)])
                    .len(),
                1
            );
            assert_eq!(
                metadata
                    .candidates(&[device("/dev/metadata", Subsystem::Hidraw, 0x1234, 0x5678)])
                    .len(),
                1
            );
            assert_eq!(
                scaler
                    .candidates(&[device("/dev/scaler", Subsystem::Tty, 0x1234, 0x5678)])
                    .len(),
                1
            );
            assert_eq!(
                hid.candidates(&[non_usb_device("/dev/controller")]).len(),
                1
            );
            assert_eq!(scaler.candidates(&[non_usb_device("/dev/scaler")]).len(), 1);
            assert_eq!(
                hid.protocol(),
                Some(hid_protocol.unwrap_or(ControllerKind::KvmGo))
            );
            assert_eq!(hid.baud_rate(), Some(baud.unwrap_or(115_200)));
            assert_eq!(
                metadata.protocol(),
                Some(metadata_protocol.unwrap_or(MetadataProtocol::Ms2130s))
            );
            assert_eq!(scaler.protocol(), Some(ScalerProtocol::ExtronSis));
            assert_eq!(scaler.baud_rate(), Some(baud.unwrap_or(9_600)));
        }
        let non_usb = non_usb_device("/dev/ttyS0");
        let bound = HidSelection::new(
            &HidSpec::Device(DeviceSpec::Path(non_usb.devnode.clone())),
            Some(ControllerKind::Ch9329),
            None,
        )
        .bind(Some(&non_usb))
        .unwrap();
        assert_eq!(bound.protocol(), Some(ControllerKind::Ch9329));
        assert_eq!(bound.baud_rate(), Some(9_600));
    }

    #[test]
    fn parses_supported_spec_forms() {
        for (text, expected) in [
            ("auto", DeviceSpec::Auto),
            ("AUTO", DeviceSpec::Auto),
            (
                "345f:2132",
                DeviceSpec::UsbId(UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                }),
            ),
            (
                "0x345F:0x2132",
                DeviceSpec::UsbId(UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                }),
            ),
            ("/dev/video0", DeviceSpec::Path("/dev/video0".into())),
            (
                "follow:/dev/video0",
                DeviceSpec::Follow("/dev/video0".into()),
            ),
            (
                "Follow:/dev/video0",
                DeviceSpec::Follow("/dev/video0".into()),
            ),
        ] {
            assert_eq!(DeviceSpec::from_str(text).unwrap(), expected, "{text}");
        }
    }

    #[test]
    fn rejects_unknown_or_malformed_specs() {
        for text in [
            "",
            "none",
            "auto-or-none",
            "video0",
            "345f",
            "xyz:2132",
            "345f:xyz",
            "follow:video0",
            "follow:",
        ] {
            assert!(DeviceSpec::from_str(text).is_err(), "{text}");
        }
    }

    #[test]
    fn parses_capture_specs_and_marks_auto_or_none_optional() {
        for (text, expected) in [
            ("auto", CaptureSpec::Auto),
            ("AUTO", CaptureSpec::Auto),
            ("auto-or-none", CaptureSpec::AutoOrNone),
            ("AUTO-OR-NONE", CaptureSpec::AutoOrNone),
            ("none", CaptureSpec::None),
            ("NONE", CaptureSpec::None),
            (
                "1234:5678",
                CaptureSpec::Device(DeviceSpec::UsbId(UsbId {
                    vendor_id: 0x1234,
                    product_id: 0x5678,
                })),
            ),
            (
                "follow:/dev/video0",
                CaptureSpec::Device(DeviceSpec::Follow("/dev/video0".into())),
            ),
        ] {
            assert_eq!(CaptureSpec::from_str(text).unwrap(), expected, "{text}");
        }
        assert!(CaptureSpec::from_str("").is_err());
        assert!(CaptureSpec::Auto.selector().is_required());
        assert!(!CaptureSpec::AutoOrNone.selector().is_required());
        assert!(CaptureSpec::None.selector().is_disabled());
        assert!(!CaptureSpec::None.selector().is_required());
        assert!(
            CaptureSpec::Device(DeviceSpec::Auto)
                .selector()
                .is_required()
        );
    }

    #[test]
    fn parses_metadata_specs_and_capture_pairing() {
        for (text, expected) in [
            ("capture", MetadataSpec::Capture),
            ("CAPTURE", MetadataSpec::Capture),
            ("none", MetadataSpec::None),
            ("NONE", MetadataSpec::None),
            ("auto-or-none", MetadataSpec::AutoOrNone),
            ("AUTO-OR-NONE", MetadataSpec::AutoOrNone),
            ("auto", MetadataSpec::Device(DeviceSpec::Auto)),
            (
                "1234:5678",
                MetadataSpec::Device(DeviceSpec::UsbId(UsbId {
                    vendor_id: 0x1234,
                    product_id: 0x5678,
                })),
            ),
            (
                "follow:/dev/hidraw0",
                MetadataSpec::Device(DeviceSpec::Follow("/dev/hidraw0".into())),
            ),
        ] {
            assert_eq!(MetadataSpec::from_str(text).unwrap(), expected, "{text}");
        }
        assert!(MetadataSpec::from_str("").is_err());
    }

    #[test]
    fn disabled_metadata_has_no_candidates_or_protocol() {
        let devices = inventory();
        let capture = devices[0].clone();
        let mut selection = MetadataSelection::new(
            &MetadataSpec::None,
            Some(&capture),
            Some(crate::hardware::MetadataProtocol::Ms2130),
        );
        assert!(selection.candidates(&devices).is_empty());
        assert_eq!(selection.protocol(), None);
        assert!(selection.first_unsupported_match(&devices).is_none());
    }

    #[test]
    fn hid_specs_and_disabled_selection() {
        assert_eq!(HidSpec::from_str("none").unwrap(), HidSpec::None);
        assert_eq!(
            HidSpec::from_str("auto").unwrap(),
            HidSpec::Device(DeviceSpec::Auto)
        );
        let devices = inventory();
        let mut selection =
            HidSelection::new(&HidSpec::None, Some(ControllerKind::Ch9329), Some(115_200));
        assert!(selection.is_disabled());
        assert!(selection.candidates(&devices).is_empty());
        assert_eq!(selection.protocol(), None);
        assert_eq!(selection.baud_rate(), None);
    }

    #[test]
    fn metadata_auto_or_none_is_optional_auto() {
        let mut devices = inventory();
        let capture = devices[0].clone();
        let mut optional = MetadataSelection::new(&MetadataSpec::AutoOrNone, Some(&capture), None);
        assert_eq!(optional.candidates(&devices).len(), 1);
        assert!(!optional.is_required());
        devices.retain(|device| device.subsystem != Subsystem::Hidraw);
        assert!(optional.candidates(&devices).is_empty());
    }

    #[test]
    fn hid_auto_or_none_is_optional_auto() {
        let mut devices = inventory();
        let mut optional = HidSelection::new(&HidSpec::AutoOrNone, None, None);
        assert_eq!(optional.candidates(&devices).len(), 1);
        assert!(!optional.is_required());
        devices.retain(|device| device.subsystem != Subsystem::Tty);
        assert!(optional.candidates(&devices).is_empty());
    }

    #[test]
    fn hid_protocol_override_allows_an_unsupported_tty() {
        let mut devices = inventory();
        devices.push(device("/dev/ttyUSB9", Subsystem::Tty, 0x1234, 0x5678));
        let spec = HidSpec::from_str("/dev/ttyUSB9").unwrap();

        let mut supported_only = HidSelection::new(&spec, None, None);
        assert!(supported_only.candidates(&devices).is_empty());

        let mut forced = HidSelection::new(&spec, Some(ControllerKind::Ch9329), Some(9_600));
        assert_eq!(
            forced.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/ttyUSB9")
        );
        assert_eq!(forced.protocol(), Some(ControllerKind::Ch9329));
        assert_eq!(forced.baud_rate(), Some(9_600));
    }

    #[test]
    fn hid_protocol_override_allows_a_non_usb_tty() {
        let mut devices = inventory();
        devices.push(non_usb_device("/dev/ttyS0"));
        let spec = HidSpec::from_str("/dev/ttyS0").unwrap();

        let mut supported_only = HidSelection::new(&spec, None, None);
        assert!(supported_only.candidates(&devices).is_empty());

        let mut forced = HidSelection::new(&spec, Some(ControllerKind::Ch9329), Some(9_600));
        assert_eq!(
            forced.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/ttyS0")
        );
        assert_eq!(forced.protocol(), Some(ControllerKind::Ch9329));
        assert_eq!(forced.baud_rate(), Some(9_600));

        let mut automatic =
            HidSelection::new(&HidSpec::AutoOrNone, Some(ControllerKind::Ch9329), None);
        assert!(
            automatic
                .candidates(&devices)
                .iter()
                .all(|device| device.usb_id().is_some())
        );
    }

    #[test]
    fn scaler_protocol_override_allows_a_non_usb_tty() {
        let mut devices = inventory();
        devices.push(non_usb_device("/dev/ttyS0"));
        let spec = ScalerSpec::from_str("/dev/ttyS0").unwrap();

        let mut supported_only = ScalerSelection::new(&spec, None, None);
        assert!(supported_only.candidates(&devices).is_empty());

        let mut forced = ScalerSelection::new(&spec, Some(ScalerProtocol::ExtronSis), Some(9_600));
        assert_eq!(
            forced.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/ttyS0")
        );
        assert_eq!(forced.protocol(), Some(ScalerProtocol::ExtronSis));
    }

    #[test]
    fn follow_does_not_select_a_non_usb_tty() {
        let devices = [non_usb_device("/dev/ttyS0")];
        let mut selector = Selector::new(
            DeviceRole::Hid,
            DeviceSpec::Follow(PathBuf::from("/dev/ttyS0")),
        );
        assert!(selector.candidates(&devices).is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn path_specs_resolve_device_symlinks() {
        use std::os::unix::fs::symlink;

        let root =
            std::env::temp_dir().join(format!("waykvmviewer-symlink-{}", std::process::id()));
        let target = root.join("ttyACM0");
        let alias = root.join("usb-host-if00");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&target, []).unwrap();
        symlink(&target, &alias).unwrap();

        let devices = [Device {
            subsystem: Subsystem::Tty,
            devnode: target.clone(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x1a86,
                    product_id: 0xfe0c,
                },
                syspath: "/sys/devices/test-usb".into(),
                link_speed_kbps: None,
            }),
            name: None,
        }];

        let mut path = Selector::new(DeviceRole::Hid, DeviceSpec::Path(alias.clone()));
        assert_eq!(path.candidates(&devices)[0].devnode, target);

        let mut follow = Selector::new(DeviceRole::Hid, DeviceSpec::Follow(alias));
        assert_eq!(follow.candidates(&devices)[0].devnode, target);

        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn capture_pairing_requires_a_supported_metadata_endpoint() {
        let mut devices = inventory();
        devices.push(device("/dev/hidraw1", Subsystem::Hidraw, 0x1234, 0x5678));
        let capture = devices[0].clone();
        let mut paired = MetadataSelection::new(&MetadataSpec::Capture, Some(&capture), None);
        let candidates = paired.candidates(&devices);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].devnode, PathBuf::from("/dev/hidraw0"));

        let unsupported_capture = devices[1].clone();
        let mut paired =
            MetadataSelection::new(&MetadataSpec::Capture, Some(&unsupported_capture), None);
        assert!(paired.candidates(&devices).is_empty());

        let mut explicit = MetadataSelection::new(
            &MetadataSpec::Device(DeviceSpec::from_str("1234:5678").unwrap()),
            Some(&capture),
            None,
        );
        assert!(explicit.candidates(&devices).is_empty());
    }

    #[test]
    fn capture_pairing_waits_for_a_capture_endpoint() {
        let devices = inventory();
        let mut pending = MetadataSelection::new(&MetadataSpec::Capture, None, None);
        assert!(!pending.is_required());
        assert!(pending.candidates(&devices).is_empty());

        pending.set_capture(Some(&devices[0]));
        assert!(pending.is_required());
        assert_eq!(
            pending.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/hidraw0")
        );
    }

    #[test]
    fn protocol_override_allows_unsupported_explicit_and_paired_endpoints() {
        use crate::hardware::MetadataProtocol;

        let mut devices = inventory();
        devices.push(device("/dev/hidraw1", Subsystem::Hidraw, 0x1234, 0x5678));
        let capture = devices[0].clone();
        let unsupported_capture = devices[1].clone();

        let mut explicit = MetadataSelection::new(
            &MetadataSpec::Device(DeviceSpec::from_str("/dev/hidraw1").unwrap()),
            Some(&capture),
            Some(MetadataProtocol::Ms2130),
        );
        assert_eq!(
            explicit.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/hidraw1")
        );
        assert_eq!(explicit.protocol(), Some(MetadataProtocol::Ms2130));

        let mut paired = MetadataSelection::new(
            &MetadataSpec::Capture,
            Some(&unsupported_capture),
            Some(MetadataProtocol::Ms2130),
        );
        assert_eq!(
            paired.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/hidraw1")
        );
    }

    #[test]
    fn capture_pairing_tracks_discovery_until_binding() {
        let mut devices = inventory();
        devices.push(device("/dev/hidraw99", Subsystem::Hidraw, 0x345f, 0x2130));
        let capture = devices[0].clone();
        let mut selection = MetadataSelection::new(&MetadataSpec::Capture, Some(&capture), None);
        assert_eq!(
            selection.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/hidraw0")
        );

        let replacement = device("/dev/video99", Subsystem::Video4Linux, 0x345f, 0x2130);
        selection.set_capture(Some(&replacement));
        assert_eq!(
            selection.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/hidraw99")
        );
    }

    #[test]
    fn scaler_specs_and_required_or_optional_selection() {
        assert_eq!(
            ScalerSpec::from_str("auto-or-none").unwrap(),
            ScalerSpec::AutoOrNone
        );
        assert_eq!(ScalerSpec::from_str("auto").unwrap(), ScalerSpec::Auto);
        assert_eq!(ScalerSpec::from_str("none").unwrap(), ScalerSpec::None);

        let devices = inventory();
        let mut optional = ScalerSelection::new(&ScalerSpec::AutoOrNone, None, None);
        assert!(optional.candidates(&devices).is_empty());
        assert!(!optional.is_required());
        let mut required = ScalerSelection::new(&ScalerSpec::Auto, None, None);
        assert!(required.candidates(&devices).is_empty());
        assert!(required.is_required());
        let mut disabled = ScalerSelection::new(&ScalerSpec::None, None, None);
        assert!(disabled.is_disabled());
        assert!(disabled.candidates(&devices).is_empty());
    }

    #[test]
    fn scaler_protocol_override_allows_an_unsupported_tty() {
        let mut devices = inventory();
        devices.push(device("/dev/ttyUSB9", Subsystem::Tty, 0x1234, 0x5678));
        let spec = ScalerSpec::from_str("/dev/ttyUSB9").unwrap();

        let mut supported_only = ScalerSelection::new(&spec, None, None);
        assert!(supported_only.candidates(&devices).is_empty());
        assert!(supported_only.is_required());

        let mut forced = ScalerSelection::new(&spec, Some(ScalerProtocol::ExtronSis), Some(9_600));
        assert_eq!(
            forced.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/ttyUSB9")
        );
        assert_eq!(forced.protocol(), Some(ScalerProtocol::ExtronSis));
        assert_eq!(forced.baud_rate(), Some(9_600));
    }

    #[test]
    fn auto_uses_role_support_and_explicit_specs_can_select_other_ids() {
        let devices = inventory();
        let mut auto = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let candidates = auto.candidates(&devices);
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].devnode, PathBuf::from("/dev/video0"));

        let explicit = DeviceSpec::from_str("1234:5678").unwrap();
        let mut selector = Selector::new(DeviceRole::Capture, explicit);
        assert_eq!(
            selector.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/video1")
        );

        // The wrong subsystem never matches even with the right USB ID.
        let mut metadata = Selector::new(
            DeviceRole::Metadata,
            DeviceSpec::from_str("/dev/video0").unwrap(),
        );
        assert!(metadata.candidates(&devices).is_empty());
    }

    #[test]
    fn follow_resolves_the_initial_path_then_uses_its_usb_id() {
        let mut devices = inventory();
        let mut selector = Selector::new(
            DeviceRole::Capture,
            DeviceSpec::Follow("/dev/video0".into()),
        );
        assert_eq!(
            selector.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/video0")
        );

        // The node is renumbered but the same USB identity is still present.
        devices[0].devnode = "/dev/video9".into();
        assert_eq!(
            selector.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/video9")
        );
    }

    #[test]
    fn sticky_paths_do_not_follow_a_renumbered_node() {
        let mut devices = inventory();
        let mut selector =
            Selector::new(DeviceRole::Capture, DeviceSpec::Path("/dev/video0".into()));
        assert_eq!(
            selector.candidates(&devices)[0].devnode,
            PathBuf::from("/dev/video0")
        );

        devices[0].devnode = "/dev/video9".into();
        assert!(selector.candidates(&devices).is_empty());
    }
}
