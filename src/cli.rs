use crate::{
    gpu::HardwareSelector,
    hardware::{ControllerKind, MetadataProtocol, ScalerProtocol},
    hid_key::HidKey,
    selection::{AudioSpec, CaptureSpec, DeviceSpec, HidSpec, MetadataSpec, ScalerSpec},
};
use clap::Parser;
use std::{fmt, path::PathBuf, str::FromStr};
use wayland_video::{PlaybackPath, parse_playback_order};

/// Wayland KVM viewer.
#[derive(Debug, Clone, PartialEq, Parser)]
#[command(name = "waykvmviewer", version, about)]
pub struct Cli {
    /// List detected devices and exit.
    #[arg(short = 'l', long, help_heading = "Device Discovery")]
    pub list: bool,

    /// Include unsupported devices in --list.
    #[arg(
        short = 'a',
        long,
        requires = "list",
        help_heading = "Device Discovery"
    )]
    pub all: bool,

    /// Video capture device: auto-or-none, auto, none, VID:PID, /dev/..., follow:/dev/..., or 'list'/'help'
    #[arg(
        long,
        value_name = "SPEC",
        default_value = "auto",
        help_heading = "Device Selection"
    )]
    pub capture: CaptureArg,

    /// Capture metadata device: capture, auto-or-none, none, auto, VID:PID, /dev/..., follow:/dev/..., or 'list'/'help'
    #[arg(
        long,
        value_name = "SPEC",
        default_value = "capture",
        help_heading = "Device Selection"
    )]
    pub metadata: MetadataArg,

    /// HID controller serial device: auto-or-none, auto, none, VID:PID, /dev/..., follow:/dev/..., or 'list'/'help'
    #[arg(
        long,
        value_name = "SPEC",
        default_value = "auto",
        help_heading = "Device Selection"
    )]
    pub hid: HidArg,

    /// HID protocol override, or 'list'/'help'.
    #[arg(
        long,
        value_name = "PROTOCOL",
        default_value = "auto",
        help_heading = "Device Selection"
    )]
    pub hid_protocol: HidProtocolArg,

    /// HID serial baud rate: auto, or integer baud.
    #[arg(
        long,
        value_name = "BAUD",
        default_value = "auto",
        help_heading = "Device Selection"
    )]
    pub hid_baudrate: HidBaudArg,

    /// Extron scaler serial device: auto-or-none, auto, none, VID:PID, /dev/..., follow:/dev/..., or 'list'/'help'
    #[arg(
        long,
        value_name = "SPEC",
        default_value = "auto-or-none",
        help_heading = "Device Selection"
    )]
    pub scaler: ScalerArg,

    /// Audio source: auto, auto-or-none, none, node:NAME, VID:PID, or 'list'/'help'
    #[arg(
        long,
        value_name = "SPEC",
        default_value = "auto",
        help_heading = "Device Selection"
    )]
    pub audio: AudioArg,

    /// Scaler protocol override, or 'list'/'help'.
    #[arg(
        long,
        value_name = "PROTOCOL",
        default_value = "auto",
        help_heading = "Device Selection"
    )]
    pub scaler_protocol: ScalerProtocolArg,

    /// Scaler serial baud rate: auto, or integer baud.
    #[arg(
        long,
        value_name = "BAUD",
        default_value = "auto",
        help_heading = "Device Selection"
    )]
    pub scaler_baudrate: ScalerBaudArg,

    /// Treat all /dev/... device specs as follow:/dev/...
    #[arg(long, help_heading = "Device Selection")]
    pub follow: bool,

    /// Metadata protocol override, or 'list'/'help'.
    #[arg(
        long,
        value_name = "PROTOCOL",
        default_value = "auto",
        help_heading = "Device Selection"
    )]
    pub metadata_protocol: MetadataProtocolArg,

    /// Comma-separated capture mode rules, or 'list'/'help'.
    #[arg(
        long,
        value_name = "MODES",
        default_value = "auto",
        help_heading = "Configuration & Controls"
    )]
    pub capture_mode: CaptureModeArg,

    /// Comma-separated playback path order: offload, hardware, software, or 'list'/'help'.
    #[arg(
        long,
        value_name = "ORDER",
        default_value = "offload,hardware,software",
        help_heading = "Configuration & Controls"
    )]
    pub pipeline: PipelineArg,

    /// Hardware selector: auto, renderD..., /dev/dri/renderD..., /dev/videoN, PCI address, or 'list'/'help'.
    #[arg(
        long,
        value_name = "GPU",
        default_value = "auto",
        help_heading = "Configuration & Controls"
    )]
    pub gpu: GpuArg,

    /// Menu / prefix key: named key, single logical character, or 'list'/'help'.
    #[arg(
        short = 'k',
        long,
        value_name = "KEY",
        default_value = "ScrollLock",
        help_heading = "Configuration & Controls"
    )]
    pub menu_key: MenuKeyArg,

    /// Local shortcut layout: auto, configured layout name, or 'list'/'help'.
    #[arg(
        long,
        value_name = "LAYOUT",
        default_value = "auto",
        help_heading = "Configuration & Controls"
    )]
    pub app_layout: AppLayoutArg,

    /// OCR languages: auto, LANG[+LANG...], or 'list'/'help'.
    #[arg(
        long,
        value_name = "LANGS",
        default_value = "auto",
        help_heading = "Configuration & Controls"
    )]
    pub ocr_languages: OcrLanguagesArg,

    /// Directory for screenshots.
    #[arg(
        long,
        value_name = "DIR",
        default_value = ".",
        help_heading = "Configuration & Controls"
    )]
    pub screenshot_dir: PathBuf,

    /// Exit if initial device discovery cannot start the viewer instead of showing the wait UI.
    #[arg(long, help_heading = "Configuration & Controls")]
    pub no_wait: bool,
}

impl Cli {
    /// Converts every explicit device path to follow mode after parsing.
    pub fn apply_follow(&mut self) {
        if !self.follow {
            return;
        }
        if let ListOrSpec::Spec(spec) = &mut self.capture {
            spec.follow_paths();
        }
        if let ListOrSpec::Spec(spec) = &mut self.metadata {
            spec.follow_paths();
        }
        if let ListOrSpec::Spec(spec) = &mut self.hid {
            spec.follow_paths();
        }
        if let ListOrSpec::Spec(spec) = &mut self.scaler {
            spec.follow_paths();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineArg {
    List,
    Order(Vec<PlaybackPath>),
}

impl FromStr for PipelineArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("list") || trimmed.eq_ignore_ascii_case("help") {
            return Ok(Self::List);
        }
        parse_playback_order(trimmed)
            .map(Self::Order)
            .map_err(|error| error.to_string())
    }
}

pub fn format_pipeline_help() -> String {
    "\
Usage: --pipeline ORDER|list|help

  ORDER  Comma-separated playback paths in try order. Omitted paths are not
         appended implicitly. Default: offload,hardware,software

  offload   Present captured DMA-BUF frames directly; handled by Wayland compositor.
  hardware  Decode and/or convert with hardware acceleration.
  software  Decode and/or convert in software.
"
    .into()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuArg {
    List,
    Help,
    Auto,
    Selected(HardwareSelector),
}

impl FromStr for GpuArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("list") {
            return Ok(Self::List);
        }
        if trimmed.eq_ignore_ascii_case("help") {
            return Ok(Self::Help);
        }
        if trimmed.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        HardwareSelector::from_str(trimmed).map(Self::Selected)
    }
}

pub fn format_gpu_help() -> String {
    "\
Usage: --gpu auto|SELECTOR|list|help

  auto       Prefer the compositor display GPU, then discovered order (default).
  SELECTOR   Strict hardware override; startup fails if it is unavailable:
               renderD128
               /dev/dri/renderD128
               /dev/video12
               0000:00:02.0
  list       List hardware accelerators: VA-API GPUs with their capabilities
             and V4L2 converters.
  help       Show this help.
"
    .into()
}

#[derive(Debug, Clone, PartialEq)]
pub enum CaptureModeArg {
    List,
    Rules(Vec<CaptureModeRule>),
}

/// A device selection value or a request to list detected devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ListOrSpec<T> {
    List,
    Spec(T),
}

pub type CaptureArg = ListOrSpec<CaptureSpec>;
pub type MetadataArg = ListOrSpec<MetadataSpec>;
pub type HidArg = ListOrSpec<HidSpec>;
pub type ScalerArg = ListOrSpec<ScalerSpec>;
pub type AudioArg = ListOrSpec<AudioSpec>;

impl FromStr for ListOrSpec<CaptureSpec> {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if is_list_alias(raw) {
            Ok(Self::List)
        } else {
            CaptureSpec::from_str(raw).map(Self::Spec)
        }
    }
}

impl FromStr for ListOrSpec<DeviceSpec> {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if is_list_alias(raw) {
            Ok(Self::List)
        } else {
            DeviceSpec::from_str(raw).map(Self::Spec)
        }
    }
}

impl FromStr for ListOrSpec<MetadataSpec> {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if is_list_alias(raw) {
            Ok(Self::List)
        } else {
            MetadataSpec::from_str(raw).map(Self::Spec)
        }
    }
}

impl FromStr for ListOrSpec<HidSpec> {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if is_list_alias(raw) {
            Ok(Self::List)
        } else {
            HidSpec::from_str(raw).map(Self::Spec)
        }
    }
}

impl FromStr for ListOrSpec<ScalerSpec> {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if is_list_alias(raw) {
            Ok(Self::List)
        } else {
            ScalerSpec::from_str(raw).map(Self::Spec)
        }
    }
}

impl FromStr for ListOrSpec<AudioSpec> {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if is_list_alias(raw) {
            Ok(Self::List)
        } else {
            AudioSpec::from_str(raw).map(Self::Spec)
        }
    }
}

fn is_list_alias(raw: &str) -> bool {
    let text = raw.trim();
    text.eq_ignore_ascii_case("list") || text.eq_ignore_ascii_case("help")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataProtocolArg {
    List,
    Auto,
    Fixed(MetadataProtocol),
}

impl FromStr for MetadataProtocolArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("list") || text.eq_ignore_ascii_case("help") {
            return Ok(Self::List);
        }
        if text.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        MetadataProtocol::from_str(text).map(Self::Fixed)
    }
}

pub fn format_supported_metadata_protocols() -> String {
    MetadataProtocol::ALL
        .iter()
        .map(|protocol| format!("{}\n", protocol.name()))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidProtocolArg {
    List,
    Auto,
    Fixed(ControllerKind),
}

impl FromStr for HidProtocolArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("list") || text.eq_ignore_ascii_case("help") {
            return Ok(Self::List);
        }
        if text.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        ControllerKind::from_str(text).map(Self::Fixed)
    }
}

pub fn format_supported_hid_protocols() -> String {
    ControllerKind::ALL
        .iter()
        .map(|kind| format!("{}\n", kind.name()))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalerProtocolArg {
    List,
    Auto,
    Fixed(ScalerProtocol),
}

impl FromStr for ScalerProtocolArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("list") || text.eq_ignore_ascii_case("help") {
            return Ok(Self::List);
        }
        if text.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        ScalerProtocol::from_str(text).map(Self::Fixed)
    }
}

pub fn format_supported_scaler_protocols() -> String {
    ScalerProtocol::ALL
        .iter()
        .map(|protocol| format!("{}\n", protocol.name()))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialBaudArg {
    Auto,
    Value(u32),
}

pub type HidBaudArg = SerialBaudArg;
pub type ScalerBaudArg = SerialBaudArg;

impl FromStr for SerialBaudArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let text = raw.trim();
        if text.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        let baud = text
            .parse::<u32>()
            .ok()
            .filter(|baud| *baud > 0)
            .ok_or_else(|| {
                format!("Invalid serial baud rate {raw:?}: expected auto or a positive integer")
            })?;
        Ok(Self::Value(baud))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum CaptureModeRule {
    Auto,
    Pattern {
        format: Option<CapturePixelFormat>,
        width: FieldRule<u32>,
        height: FieldRule<u32>,
        fps: FieldRule<f64>,
    },
}

/// A numeric rule field: any value, an exact value, or an inclusive minimum.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldRule<T> {
    Any,
    Exact(T),
    AtLeast(T),
}

impl<T: PartialOrd> FieldRule<T> {
    pub fn matches(&self, actual: T) -> bool {
        match self {
            Self::Any => true,
            Self::Exact(expected) => *expected == actual,
            Self::AtLeast(minimum) => actual >= *minimum,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CapturePixelFormat {
    Nv12,
    Yuyv,
    Mjpeg,
}

impl CapturePixelFormat {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Nv12 => "NV12",
            Self::Yuyv => "YUYV",
            Self::Mjpeg => "MJPEG",
        }
    }

    pub const fn priority(self) -> u8 {
        match self {
            Self::Nv12 => 2,
            Self::Yuyv => 1,
            Self::Mjpeg => 0,
        }
    }
}

impl fmt::Display for CapturePixelFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// A logical local menu/prefix key: a physical key name or a layout character.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKey {
    Named(HidKey),
    Character(char),
}

impl MenuKey {
    pub fn character(self) -> Option<char> {
        match self {
            Self::Named(_) => None,
            Self::Character(character) => Some(character),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKeyArg {
    List,
    Key(MenuKey),
}

/// Session app layout choice, including the CLI list/help requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppLayoutArg {
    Auto,
    Named(String),
    List,
    Help,
}

impl FromStr for AppLayoutArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        if trimmed.eq_ignore_ascii_case("list") {
            return Ok(Self::List);
        }
        if trimmed.eq_ignore_ascii_case("help") {
            return Ok(Self::Help);
        }
        if trimmed.is_empty() {
            return Err("App layout name cannot be empty".into());
        }
        Ok(Self::Named(trimmed.to_owned()))
    }
}

pub fn format_app_layout_help() -> String {
    "\
Usage: --app-layout auto|LAYOUT|list|help

  auto    Prefer a configured plain US/QWERTY layout, then the first configured
          layout that can map every local shortcut label. Fall back to built-in
          US/QWERTY when no configured layout works.
  LAYOUT  Exact configured XKB layout name (see --app-layout list).
  list    Print the configured layout names, one per line.
  help    Show this help.
"
    .into()
}

/// OCR language selection or the shared list/help request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OcrLanguagesArg {
    Auto,
    List,
    Codes(Vec<String>),
}

impl FromStr for OcrLanguagesArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("auto") {
            return Ok(Self::Auto);
        }
        if trimmed.eq_ignore_ascii_case("list") || trimmed.eq_ignore_ascii_case("help") {
            return Ok(Self::List);
        }
        if trimmed.is_empty() {
            return Err("OCR language list cannot be empty".into());
        }
        let mut codes = Vec::new();
        for token in trimmed.split('+') {
            let code = token.trim().to_ascii_lowercase();
            if code.is_empty() {
                return Err("OCR language code cannot be empty".into());
            }
            if !codes.contains(&code) {
                codes.push(code);
            }
        }
        Ok(Self::Codes(codes))
    }
}

impl FromStr for CaptureModeArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("list") || trimmed.eq_ignore_ascii_case("help") {
            return Ok(Self::List);
        }
        if trimmed.is_empty() {
            return Err("Capture mode list cannot be empty".into());
        }
        let rules = trimmed
            .split(',')
            .map(CaptureModeRule::from_str)
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self::Rules(rules))
    }
}

impl FromStr for CaptureModeRule {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let token = raw.trim();
        if token.eq_ignore_ascii_case("auto") || token == "*:*@*" {
            return Ok(Self::Auto);
        }
        let Some((format_part, rest)) = token.split_once(':') else {
            return Err(format!(
                "Invalid capture mode rule {raw:?}: expected 'FORMAT:WxH@FPS' or 'auto'"
            ));
        };
        let Some((res_part, fps_part)) = rest.split_once('@') else {
            return Err(format!(
                "Invalid capture mode rule {raw:?}: expected 'FORMAT:WxH@FPS' or 'auto'"
            ));
        };
        let format = match format_part.trim().to_ascii_uppercase().as_str() {
            "*" => None,
            "NV12" => Some(CapturePixelFormat::Nv12),
            "YUYV" | "YUY2" => Some(CapturePixelFormat::Yuyv),
            "MJPEG" | "JPEG" => Some(CapturePixelFormat::Mjpeg),
            other if other.ends_with('+') => {
                return Err(format!(
                    "Invalid capture format {format_part:?} in {raw:?}: '+' applies only to width, height, and frame rate"
                ));
            }
            _ => {
                return Err(format!(
                    "Invalid capture format {format_part:?} in {raw:?}: expected NV12, YUYV, MJPEG, or *"
                ));
            }
        };
        let res_part = res_part.trim();
        let (width, height) = if res_part == "*" {
            (FieldRule::Any, FieldRule::Any)
        } else {
            let Some((w, h)) = res_part.split_once(['x', 'X']) else {
                return Err(format!(
                    "Invalid resolution {res_part:?} in {raw:?}: expected WxH (e.g. 1920x1080) or *"
                ));
            };
            let width = parse_field(w, parse_dimension).ok_or_else(|| {
                format!(
                    "Invalid width {w:?} in {raw:?}: expected a positive integer, optionally followed by '+'"
                )
            })?;
            let height = parse_field(h, parse_dimension).ok_or_else(|| {
                format!(
                    "Invalid height {h:?} in {raw:?}: expected a positive integer, optionally followed by '+'"
                )
            })?;
            (width, height)
        };
        let fps_part = fps_part.trim();
        let fps = parse_field(fps_part, parse_fps).ok_or_else(|| {
            format!(
                "Invalid frame rate {fps_part:?} in {raw:?}: expected a positive number, optionally followed by '+'"
            )
        })?;
        Ok(Self::Pattern {
            format,
            width,
            height,
            fps,
        })
    }
}

fn parse_field<T: Copy>(text: &str, parse: impl Fn(&str) -> Option<T>) -> Option<FieldRule<T>> {
    if text == "*" {
        return Some(FieldRule::Any);
    }
    match text.strip_suffix('+') {
        Some(value) => parse(value).map(FieldRule::AtLeast),
        None => parse(text).map(FieldRule::Exact),
    }
}

fn parse_dimension(text: &str) -> Option<u32> {
    text.parse::<u32>().ok().filter(|&value| value > 0)
}

fn parse_fps(text: &str) -> Option<f64> {
    text.parse::<f64>()
        .ok()
        .filter(|value| value.is_finite() && *value > 0.0)
}

pub(crate) fn format_fps_f64(fps: f64) -> String {
    let hundredths = (fps * 100.0).round() as i64;
    if hundredths % 100 == 0 {
        format!("{}", hundredths / 100)
    } else {
        format!("{:.2}", hundredths as f64 / 100.0)
    }
}

impl FromStr for MenuKeyArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("list") || trimmed.eq_ignore_ascii_case("help") {
            return Ok(Self::List);
        }
        let mut characters = trimmed.chars();
        if let (Some(character), None) = (characters.next(), characters.next()) {
            if character.is_control() {
                return Err("Menu key must be a printable character or key name".into());
            }
            return Ok(Self::Key(MenuKey::Character(character)));
        }
        let key = HidKey::from_str(trimmed)
            .map_err(|error| format!("{error} (use '--menu-key list' to see supported keys)"))?;
        if key == HidKey::Escape {
            return Err("Menu key cannot be Esc".into());
        }
        Ok(Self::Key(MenuKey::Named(key)))
    }
}

/// Supported physical key names. Single-character names (A-Z, 0-9) are
/// intentionally omitted: `--menu-key` treats a single character as a logical
/// layout character, so those names would not round-trip as physical keys.
pub fn format_supported_menu_keys() -> String {
    HidKey::ALL
        .iter()
        .copied()
        .filter(|key| *key != HidKey::Escape && key.name().chars().count() > 1)
        .map(|key| format!("{}\n", key.name()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::AudioDeviceSpec;

    #[test]
    fn defaults_match_cli_plan() {
        let cli = Cli::try_parse_from(["waykvmviewer"]).unwrap();
        assert!(!cli.list);
        assert!(!cli.all);
        assert_eq!(cli.capture, CaptureArg::Spec(CaptureSpec::Auto));
        assert_eq!(cli.metadata, MetadataArg::Spec(MetadataSpec::Capture));
        assert_eq!(cli.metadata_protocol, MetadataProtocolArg::Auto);
        assert_eq!(cli.hid, HidArg::Spec(HidSpec::Device(DeviceSpec::Auto)));
        assert_eq!(cli.hid_protocol, HidProtocolArg::Auto);
        assert_eq!(cli.hid_baudrate, HidBaudArg::Auto);
        assert_eq!(cli.scaler, ScalerArg::Spec(ScalerSpec::AutoOrNone));
        assert_eq!(cli.scaler_protocol, ScalerProtocolArg::Auto);
        assert_eq!(cli.scaler_baudrate, ScalerBaudArg::Auto);
        assert_eq!(cli.audio, AudioArg::Spec(AudioSpec::Auto));
        assert!(!cli.follow);
        assert_eq!(
            cli.capture_mode,
            CaptureModeArg::Rules(vec![CaptureModeRule::Auto])
        );
        assert_eq!(
            cli.pipeline,
            PipelineArg::Order(vec![
                PlaybackPath::Direct,
                PlaybackPath::Hardware,
                PlaybackPath::Software,
            ])
        );
        assert_eq!(cli.gpu, GpuArg::Auto);
        assert_eq!(
            cli.menu_key,
            MenuKeyArg::Key(MenuKey::Named(HidKey::ScrollLock))
        );
        assert_eq!(cli.app_layout, AppLayoutArg::Auto);
        assert_eq!(cli.screenshot_dir, PathBuf::from("."));
        assert!(!cli.no_wait);

        let cli = Cli::try_parse_from(["waykvmviewer", "--no-wait"]).unwrap();
        assert!(cli.no_wait);

        let cli = Cli::try_parse_from(["waykvmviewer", "--screenshot-dir", "/tmp/shots"]).unwrap();
        assert_eq!(cli.screenshot_dir, PathBuf::from("/tmp/shots"));
    }

    #[test]
    fn parses_metadata_protocol_overrides_and_list_aliases() {
        assert_eq!(
            MetadataProtocolArg::from_str("list").unwrap(),
            MetadataProtocolArg::List
        );
        assert_eq!(
            MetadataProtocolArg::from_str("HELP").unwrap(),
            MetadataProtocolArg::List
        );
        assert_eq!(
            MetadataProtocolArg::from_str("auto").unwrap(),
            MetadataProtocolArg::Auto
        );
        assert_eq!(
            MetadataProtocolArg::from_str("MS2130").unwrap(),
            MetadataProtocolArg::Fixed(MetadataProtocol::Ms2130)
        );
        assert_eq!(
            MetadataProtocolArg::from_str("ms2109s").unwrap(),
            MetadataProtocolArg::Fixed(MetadataProtocol::Ms2109s)
        );
        assert!(MetadataProtocolArg::from_str("ms9999").is_err());
        let listed = format_supported_metadata_protocols();
        let names: Vec<_> = listed.lines().collect();
        assert_eq!(names, vec!["ms2109", "ms2109s", "ms2130", "ms2130s"]);
    }

    #[test]
    fn parses_hid_device_specs_and_list_aliases() {
        let cli = Cli::try_parse_from(["waykvmviewer", "--hid", "none"]).unwrap();
        assert_eq!(cli.hid, HidArg::Spec(HidSpec::None));
        let cli = Cli::try_parse_from(["waykvmviewer", "--hid", "auto-or-none"]).unwrap();
        assert_eq!(cli.hid, HidArg::Spec(HidSpec::AutoOrNone));
        let cli = Cli::try_parse_from(["waykvmviewer", "--hid", "1234:5678"]).unwrap();
        assert_eq!(
            cli.hid,
            HidArg::Spec(HidSpec::Device(DeviceSpec::UsbId(crate::device::UsbId {
                vendor_id: 0x1234,
                product_id: 0x5678,
            })))
        );
        let by_id = "/dev/serial/by-id/usb-wch.cn_Openterface_Host-if00";
        let cli = Cli::try_parse_from(["waykvmviewer", "--hid", by_id]).unwrap();
        assert_eq!(
            cli.hid,
            HidArg::Spec(HidSpec::Device(DeviceSpec::Path(by_id.into())))
        );
        for alias in ["list", "HELP"] {
            let cli = Cli::try_parse_from(["waykvmviewer", "--hid", alias]).unwrap();
            assert_eq!(cli.hid, HidArg::List, "{alias}");
        }
        assert!(Cli::try_parse_from(["waykvmviewer", "--hid", "junk"]).is_err());
    }

    #[test]
    fn parses_hid_protocols_and_baud_rates() {
        assert_eq!(
            HidProtocolArg::from_str("list").unwrap(),
            HidProtocolArg::List
        );
        assert_eq!(
            HidProtocolArg::from_str("HELP").unwrap(),
            HidProtocolArg::List
        );
        assert_eq!(
            HidProtocolArg::from_str("auto").unwrap(),
            HidProtocolArg::Auto
        );
        assert_eq!(
            HidProtocolArg::from_str("KVM-GO").unwrap(),
            HidProtocolArg::Fixed(ControllerKind::KvmGo)
        );
        assert_eq!(
            HidProtocolArg::from_str("ch9329").unwrap(),
            HidProtocolArg::Fixed(ControllerKind::Ch9329)
        );
        assert!(HidProtocolArg::from_str("ch340").is_err());
        let listed = format_supported_hid_protocols();
        assert_eq!(listed.lines().collect::<Vec<_>>(), vec!["kvm-go", "ch9329"]);

        assert_eq!(HidBaudArg::from_str("auto").unwrap(), HidBaudArg::Auto);
        assert_eq!(
            HidBaudArg::from_str("115200").unwrap(),
            HidBaudArg::Value(115_200)
        );
        for invalid in ["", "0", "nope", "-1"] {
            assert!(HidBaudArg::from_str(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn parses_scaler_specs_list_aliases_and_protocols() {
        assert_eq!(
            ScalerSpec::from_str("auto-or-none").unwrap(),
            ScalerSpec::AutoOrNone
        );
        assert_eq!(ScalerSpec::from_str("auto").unwrap(), ScalerSpec::Auto);
        assert_eq!(ScalerSpec::from_str("none").unwrap(), ScalerSpec::None);
        assert_eq!(
            ScalerSpec::from_str("1234:5678").unwrap(),
            ScalerSpec::Device(DeviceSpec::UsbId(crate::device::UsbId {
                vendor_id: 0x1234,
                product_id: 0x5678,
            }))
        );
        for alias in ["list", "HELP"] {
            let cli = Cli::try_parse_from(["waykvmviewer", "--scaler", alias]).unwrap();
            assert_eq!(cli.scaler, ScalerArg::List, "{alias}");
        }

        assert_eq!(
            ScalerProtocolArg::from_str("list").unwrap(),
            ScalerProtocolArg::List
        );
        assert_eq!(
            ScalerProtocolArg::from_str("auto").unwrap(),
            ScalerProtocolArg::Auto
        );
        assert_eq!(
            ScalerProtocolArg::from_str("EXTRON-SIS").unwrap(),
            ScalerProtocolArg::Fixed(ScalerProtocol::ExtronSis)
        );
        assert!(ScalerProtocolArg::from_str("extron-other").is_err());
        assert_eq!(format_supported_scaler_protocols(), "extron-sis\n");

        assert_eq!(
            ScalerBaudArg::from_str("auto").unwrap(),
            ScalerBaudArg::Auto
        );
        assert_eq!(
            ScalerBaudArg::from_str("9600").unwrap(),
            ScalerBaudArg::Value(9_600)
        );
        assert!(ScalerBaudArg::from_str("0").is_err());
    }

    #[test]
    fn parses_capture_device_specs_and_list_aliases() {
        let cli = Cli::try_parse_from(["waykvmviewer", "--capture", "1234:AbCd"]).unwrap();
        assert_eq!(
            cli.capture,
            CaptureArg::Spec(CaptureSpec::Device(DeviceSpec::UsbId(
                crate::device::UsbId {
                    vendor_id: 0x1234,
                    product_id: 0xabcd,
                }
            )))
        );
        let cli = Cli::try_parse_from(["waykvmviewer", "--capture", "auto-or-none"]).unwrap();
        assert_eq!(cli.capture, CaptureArg::Spec(CaptureSpec::AutoOrNone));
        let cli = Cli::try_parse_from(["waykvmviewer", "--capture", "none"]).unwrap();
        assert_eq!(cli.capture, CaptureArg::Spec(CaptureSpec::None));
        for alias in ["list", "HELP"] {
            let cli = Cli::try_parse_from(["waykvmviewer", "--capture", alias]).unwrap();
            assert_eq!(cli.capture, CaptureArg::List, "{alias}");
        }
    }

    #[test]
    fn parses_audio_specs_and_list_aliases() {
        for (text, expected) in [
            ("auto", AudioSpec::Auto),
            ("auto-or-none", AudioSpec::AutoOrNone),
            ("none", AudioSpec::None),
            (
                "node:alsa_input.usb-example",
                AudioSpec::Device(AudioDeviceSpec::Node("alsa_input.usb-example".into())),
            ),
            (
                "1234:5678",
                AudioSpec::Device(AudioDeviceSpec::UsbId(crate::device::UsbId {
                    vendor_id: 0x1234,
                    product_id: 0x5678,
                })),
            ),
        ] {
            let cli = Cli::try_parse_from(["waykvmviewer", "--audio", text]).unwrap();
            assert_eq!(cli.audio, AudioArg::Spec(expected), "{text}");
        }
        for alias in ["list", "HELP"] {
            let cli = Cli::try_parse_from(["waykvmviewer", "--audio", alias]).unwrap();
            assert_eq!(cli.audio, AudioArg::List, "{alias}");
        }
        assert!(Cli::try_parse_from(["waykvmviewer", "--audio", "node:"]).is_err());
        assert!(Cli::try_parse_from(["waykvmviewer", "--audio", "nonsense"]).is_err());
        assert!(Cli::try_parse_from(["waykvmviewer", "--audio", "/dev/snd/pcmC4D0c"]).is_err());
    }

    #[test]
    fn follow_applies_to_every_explicit_device_path() {
        let mut cli = Cli::try_parse_from([
            "waykvmviewer",
            "--follow",
            "--capture",
            "/dev/video0",
            "--metadata",
            "/dev/hidraw0",
            "--hid",
            "/dev/ttyACM0",
            "--scaler",
            "/dev/ttyUSB0",
        ])
        .unwrap();
        cli.apply_follow();
        assert_eq!(
            cli.capture,
            CaptureArg::Spec(CaptureSpec::Device(DeviceSpec::Follow(
                "/dev/video0".into()
            )))
        );
        assert_eq!(
            cli.metadata,
            MetadataArg::Spec(MetadataSpec::Device(DeviceSpec::Follow(
                "/dev/hidraw0".into()
            )))
        );
        assert_eq!(
            cli.hid,
            HidArg::Spec(HidSpec::Device(DeviceSpec::Follow("/dev/ttyACM0".into())))
        );
        assert_eq!(
            cli.scaler,
            ScalerArg::Spec(ScalerSpec::Device(DeviceSpec::Follow(
                "/dev/ttyUSB0".into()
            )))
        );
    }

    #[test]
    fn follow_leaves_non_path_specs_unchanged() {
        let mut cli = Cli::try_parse_from([
            "waykvmviewer",
            "--follow",
            "--capture",
            "auto",
            "--metadata",
            "capture",
            "--hid",
            "1234:5678",
            "--scaler",
            "auto",
        ])
        .unwrap();
        cli.apply_follow();
        assert_eq!(cli.capture, CaptureArg::Spec(CaptureSpec::Auto));
        assert_eq!(cli.metadata, MetadataArg::Spec(MetadataSpec::Capture));
        assert_eq!(
            cli.hid,
            HidArg::Spec(HidSpec::Device(DeviceSpec::UsbId(crate::device::UsbId {
                vendor_id: 0x1234,
                product_id: 0x5678,
            })))
        );
        assert_eq!(cli.scaler, ScalerArg::Spec(ScalerSpec::Auto));

        let mut cli = Cli::try_parse_from(["waykvmviewer", "--capture", "/dev/video0"]).unwrap();
        cli.apply_follow();
        assert_eq!(
            cli.capture,
            CaptureArg::Spec(CaptureSpec::Device(DeviceSpec::Path("/dev/video0".into())))
        );
    }

    #[test]
    fn parses_metadata_device_specs_and_list_aliases() {
        let cli = Cli::try_parse_from(["waykvmviewer", "--metadata", "capture"]).unwrap();
        assert_eq!(cli.metadata, MetadataArg::Spec(MetadataSpec::Capture));
        let cli = Cli::try_parse_from(["waykvmviewer", "--metadata", "auto-or-none"]).unwrap();
        assert_eq!(cli.metadata, MetadataArg::Spec(MetadataSpec::AutoOrNone));
        let cli = Cli::try_parse_from(["waykvmviewer", "--metadata", "none"]).unwrap();
        assert_eq!(cli.metadata, MetadataArg::Spec(MetadataSpec::None));
        let cli = Cli::try_parse_from(["waykvmviewer", "--metadata", "1234:5678"]).unwrap();
        assert_eq!(
            cli.metadata,
            MetadataArg::Spec(MetadataSpec::Device(DeviceSpec::UsbId(
                crate::device::UsbId {
                    vendor_id: 0x1234,
                    product_id: 0x5678,
                }
            )))
        );
        for alias in ["list", "help"] {
            let cli = Cli::try_parse_from(["waykvmviewer", "--metadata", alias]).unwrap();
            assert_eq!(cli.metadata, MetadataArg::List, "{alias}");
        }
        assert!(Cli::try_parse_from(["waykvmviewer", "--metadata", "junk"]).is_err());
    }

    #[test]
    fn all_requires_device_listing() {
        let cli = Cli::try_parse_from(["waykvmviewer", "-l", "-a"]).unwrap();
        assert!(cli.list);
        assert!(cli.all);
        assert!(Cli::try_parse_from(["waykvmviewer", "--all"]).is_err());
    }

    #[test]
    fn parses_pipeline_order_and_rejects_invalid_overrides() {
        let cli =
            Cli::try_parse_from(["waykvmviewer", "--pipeline", " software, offload "]).unwrap();
        assert_eq!(
            cli.pipeline,
            PipelineArg::Order(vec![PlaybackPath::Software, PlaybackPath::Direct])
        );

        for value in ["list", "HELP"] {
            let cli = Cli::try_parse_from(["waykvmviewer", "--pipeline", value]).unwrap();
            assert_eq!(cli.pipeline, PipelineArg::List, "{value:?}");
        }
        let help = format_pipeline_help();
        assert!(help.contains("--pipeline ORDER|list|help"));
        assert!(!help.contains("  list      "));
        assert!(!help.contains("  help      "));

        for value in ["", "offload,", "offload,offload", "direct", "hardwar"] {
            assert!(
                Cli::try_parse_from(["waykvmviewer", "--pipeline", value]).is_err(),
                "{value:?}"
            );
        }
    }

    #[test]
    fn parses_gpu_selectors_and_rejects_invalid_overrides() {
        for (value, expected) in [
            ("auto", GpuArg::Auto),
            ("list", GpuArg::List),
            ("HELP", GpuArg::Help),
            (
                "renderD129",
                GpuArg::Selected(HardwareSelector::RenderNode("/dev/dri/renderD129".into())),
            ),
            (
                "/dev/dri/renderD128",
                GpuArg::Selected(HardwareSelector::RenderNode("/dev/dri/renderD128".into())),
            ),
            (
                "0000:01:00.0",
                GpuArg::Selected(HardwareSelector::PciAddress("0000:01:00.0".into())),
            ),
        ] {
            let cli = Cli::try_parse_from(["waykvmviewer", "--gpu", value]).unwrap();
            assert_eq!(cli.gpu, expected, "{value:?}");
        }
        assert!(format_gpu_help().contains("--gpu auto|SELECTOR|list|help"));
        for value in ["", "gpu0", "renderD", "0000:01:00"] {
            assert!(
                Cli::try_parse_from(["waykvmviewer", "--gpu", value]).is_err(),
                "{value:?}"
            );
        }
    }

    #[test]
    fn parses_capture_mode_rules_and_list_aliases() {
        assert_eq!(
            CaptureModeArg::from_str("list").unwrap(),
            CaptureModeArg::List
        );
        assert_eq!(
            CaptureModeArg::from_str("HELP").unwrap(),
            CaptureModeArg::List
        );
        let parsed =
            CaptureModeArg::from_str("NV12:1920x1080@60,*:1920x1080@*,MJPEG:*@59.94,*:*@*,auto")
                .unwrap();
        assert_eq!(
            parsed,
            CaptureModeArg::Rules(vec![
                CaptureModeRule::Pattern {
                    format: Some(CapturePixelFormat::Nv12),
                    width: FieldRule::Exact(1920),
                    height: FieldRule::Exact(1080),
                    fps: FieldRule::Exact(60.0),
                },
                CaptureModeRule::Pattern {
                    format: None,
                    width: FieldRule::Exact(1920),
                    height: FieldRule::Exact(1080),
                    fps: FieldRule::Any,
                },
                CaptureModeRule::Pattern {
                    format: Some(CapturePixelFormat::Mjpeg),
                    width: FieldRule::Any,
                    height: FieldRule::Any,
                    fps: FieldRule::Exact(59.94),
                },
                CaptureModeRule::Auto,
                CaptureModeRule::Auto,
            ])
        );
        assert!(CaptureModeArg::from_str("").is_err());
        assert!(CaptureModeArg::from_str("BGR:1920x1080@60").is_err());
        assert!(CaptureModeArg::from_str("NV12:1920x0@60").is_err());
        assert!(CaptureModeArg::from_str("NV12:1920x1080@0").is_err());
        assert!(CaptureModeArg::from_str("NV12:1920x1080").is_err());
    }

    #[test]
    fn parses_minimum_bounds_in_numeric_fields() {
        assert_eq!(
            CaptureModeRule::from_str("NV12:1200+x*@60").unwrap(),
            CaptureModeRule::Pattern {
                format: Some(CapturePixelFormat::Nv12),
                width: FieldRule::AtLeast(1200),
                height: FieldRule::Any,
                fps: FieldRule::Exact(60.0),
            }
        );
        assert_eq!(
            CaptureModeRule::from_str("*:1200+x1080+@25+").unwrap(),
            CaptureModeRule::Pattern {
                format: None,
                width: FieldRule::AtLeast(1200),
                height: FieldRule::AtLeast(1080),
                fps: FieldRule::AtLeast(25.0),
            }
        );
        for invalid in [
            "NV12+:1920x1080@60",
            "NV12:1200+x1080+@",
            "NV12:++x1080@60",
            "NV12:1200++x1080@60",
            "NV12:*+x1080@60",
            "NV12:1920x1080@+",
            "NV12:1920x1080@25++",
        ] {
            assert!(CaptureModeRule::from_str(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn parses_menu_key_names_and_list_aliases() {
        assert_eq!(MenuKeyArg::from_str("list").unwrap(), MenuKeyArg::List);
        assert_eq!(MenuKeyArg::from_str("HELP").unwrap(), MenuKeyArg::List);
        for (input, expected) in [
            ("ScrollLock", MenuKey::Named(HidKey::ScrollLock)),
            ("scrolllock", MenuKey::Named(HidKey::ScrollLock)),
            ("F12", MenuKey::Named(HidKey::F12)),
            ("Pause", MenuKey::Named(HidKey::Pause)),
            ("RAlt", MenuKey::Named(HidKey::RightAlt)),
            ("LCtrl", MenuKey::Named(HidKey::LeftCtrl)),
            ("0", MenuKey::Character('0')),
            ("a", MenuKey::Character('a')),
            ("ß", MenuKey::Character('ß')),
        ] {
            assert_eq!(
                MenuKeyArg::from_str(input).unwrap(),
                MenuKeyArg::Key(expected)
            );
        }
        assert!(MenuKeyArg::from_str("Esc").is_err());
        assert!(MenuKeyArg::from_str("Escape").is_err());
        assert!(MenuKeyArg::from_str("NotAKey").is_err());
    }

    #[test]
    fn parses_ocr_languages_and_shared_list_help_aliases() {
        assert_eq!(
            OcrLanguagesArg::from_str("auto").unwrap(),
            OcrLanguagesArg::Auto
        );
        assert_eq!(
            OcrLanguagesArg::from_str("LIST").unwrap(),
            OcrLanguagesArg::List
        );
        assert_eq!(
            OcrLanguagesArg::from_str("help").unwrap(),
            OcrLanguagesArg::List
        );
        assert_eq!(
            OcrLanguagesArg::from_str("eng+ukr+ENG").unwrap(),
            OcrLanguagesArg::Codes(vec!["eng".into(), "ukr".into()])
        );
        assert!(OcrLanguagesArg::from_str("").is_err());
        assert!(OcrLanguagesArg::from_str("eng+").is_err());
        let cli = Cli::try_parse_from(["waykvmviewer", "--ocr-languages", "eng+ukr"]).unwrap();
        assert_eq!(
            cli.ocr_languages,
            OcrLanguagesArg::Codes(vec!["eng".into(), "ukr".into()])
        );
    }

    #[test]
    fn parses_app_layout_option_and_character_menu_key() {
        let cli =
            Cli::try_parse_from(["waykvmviewer", "--app-layout", "German", "--menu-key", "z"])
                .unwrap();
        assert_eq!(cli.app_layout, AppLayoutArg::Named("German".into()));
        assert_eq!(cli.menu_key, MenuKeyArg::Key(MenuKey::Character('z')));

        let cli = Cli::try_parse_from(["waykvmviewer", "--app-layout", "list"]).unwrap();
        assert_eq!(cli.app_layout, AppLayoutArg::List);
    }

    #[test]
    fn parses_app_layout_auto_names_and_list_help_aliases() {
        assert_eq!(AppLayoutArg::from_str("auto").unwrap(), AppLayoutArg::Auto);
        assert_eq!(AppLayoutArg::from_str("AUTO").unwrap(), AppLayoutArg::Auto);
        assert_eq!(AppLayoutArg::from_str("list").unwrap(), AppLayoutArg::List);
        assert_eq!(AppLayoutArg::from_str("help").unwrap(), AppLayoutArg::Help);
        assert_eq!(
            AppLayoutArg::from_str("German").unwrap(),
            AppLayoutArg::Named("German".into())
        );
        assert_eq!(
            AppLayoutArg::from_str("English (US)").unwrap(),
            AppLayoutArg::Named("English (US)".into())
        );
        assert!(AppLayoutArg::from_str("  ").is_err());
        assert!(format_app_layout_help().contains("--app-layout list"));
    }

    #[test]
    fn supported_menu_keys_list_roundtrips_and_excludes_escape() {
        let listed = format_supported_menu_keys();
        let keys: Vec<_> = listed.lines().collect();
        let expected: Vec<_> = HidKey::ALL
            .iter()
            .copied()
            .filter(|key| *key != HidKey::Escape && key.name().chars().count() > 1)
            .map(HidKey::name)
            .collect();
        assert_eq!(keys, expected);
        assert!(!keys.contains(&"Esc"));
        assert!(!keys.iter().any(|name| name.chars().count() == 1));
        for name in keys {
            assert!(matches!(
                MenuKeyArg::from_str(name),
                Ok(MenuKeyArg::Key(MenuKey::Named(_)))
            ));
        }
        assert_eq!(
            MenuKeyArg::from_str("a").unwrap(),
            MenuKeyArg::Key(MenuKey::Character('a'))
        );
    }
}
