//! Shared startup/discovery report and its temporary in-window panel.
//!
//! Discovery only enumerates and matches devices. It never opens a device or
//! starts playback. The runtime receives the selected devices only after a
//! stable, valid report.

use super::{
    ControlDevices, SelectionConfig, SelectionState,
    actions::{ActionMenu, MenuItem, MenuTone},
    audio as app_audio, describe_device, effective_audio_spec, information, keyboard,
    ui_bridge::{ApplicationSide, UiEvent},
    ui_status::{OsdStatus, UiStatus},
    validate_follow_specs, wrong_subsystem_error,
};
use crate::{
    audio::{AudioSource, ResolvedAudio, discover_sources},
    device::{Device, UsbId},
    discovery::discover,
    hid_input::ButtonState,
    hid_key::HidKey,
    selection::{
        AudioSpec, CaptureSpec, DeviceRole, DeviceSpec, HidSelection, HidSpec, MetadataSelection,
        MetadataSpec, ScalerSelection, ScalerSpec, Selector,
    },
};
use std::{
    collections::BTreeSet,
    io,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

const SCAN_INTERVAL: Duration = Duration::from_secs(1);
const STABLE_DURATION: Duration = Duration::from_secs(2);
const MAX_VISIBLE_DEVICES: usize = 3;
const STATUS_WIDTH: usize = 9;
const MESSAGE_WIDTH: usize = 96;
const PANEL_TITLE: &str = "Device discovery";
const PANEL_FOOTER: &str = "Use --capture, --metadata, --hid, --scaler, or --audio for explicit selection. Press Esc to quit.";
const FAILURE_LABEL: &str = "Device discovery";
const NO_DEVICES: &str = "(none detected)";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiscoveryState {
    Ok,
    Ambiguous,
    Fail,
    Off,
    Skip,
    Wait,
}

impl DiscoveryState {
    fn label(self) -> &'static str {
        match self {
            Self::Ok => "OK",
            Self::Ambiguous => "AMBIGUOUS",
            Self::Fail => "FAIL",
            Self::Off => "OFF",
            Self::Skip => "SKIP",
            Self::Wait => "WAIT",
        }
    }

    fn tone(self) -> MenuTone {
        match self {
            Self::Ok => MenuTone::Good,
            Self::Ambiguous | Self::Fail => MenuTone::Unavailable,
            Self::Off | Self::Skip | Self::Wait => MenuTone::Unsupported,
        }
    }

    fn is_failure(self) -> bool {
        matches!(self, Self::Ambiguous | Self::Fail)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiscoveryDevice {
    pub(super) usb_id: Option<UsbId>,
    pub(super) path: Option<PathBuf>,
    pub(super) name: Option<String>,
}

impl DiscoveryDevice {
    fn from_device(device: &Device) -> Self {
        Self {
            usb_id: device.usb_id(),
            path: Some(device.devnode.clone()),
            name: device.name.clone(),
        }
    }

    fn from_audio(source: &AudioSource) -> Self {
        Self {
            usb_id: source.usb_id(),
            path: None,
            name: source
                .description
                .clone()
                .or_else(|| Some(source.node_name.clone())),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiscoveryRow {
    pub(super) label: String,
    pub(super) option: String,
    pub(super) state: DiscoveryState,
    pub(super) devices: Vec<DiscoveryDevice>,
    pub(super) message: Option<String>,
    kind: Option<io::ErrorKind>,
    selected: Option<Device>,
}

impl DiscoveryRow {
    fn new(
        label: &str,
        option: String,
        state: DiscoveryState,
        devices: Vec<DiscoveryDevice>,
        message: Option<String>,
        kind: Option<io::ErrorKind>,
        selected: Option<Device>,
    ) -> Self {
        Self {
            label: label.into(),
            option,
            state,
            devices,
            message,
            kind,
            selected,
        }
    }

    fn message(
        label: &str,
        option: &str,
        state: DiscoveryState,
        message: impl Into<String>,
    ) -> Self {
        Self::new(
            label,
            option.into(),
            state,
            Vec::new(),
            Some(message.into()),
            None,
            None,
        )
    }

    fn with_devices(
        label: &str,
        option: &str,
        state: DiscoveryState,
        devices: Vec<DiscoveryDevice>,
        message: impl Into<String>,
    ) -> Self {
        Self::new(
            label,
            option.into(),
            state,
            devices,
            Some(message.into()),
            None,
            None,
        )
    }

    fn found(label: &str, option: &str, devices: Vec<DiscoveryDevice>) -> Self {
        Self::new(
            label,
            option.into(),
            DiscoveryState::Ok,
            devices,
            None,
            None,
            None,
        )
    }

    fn selected(label: &str, option: &str, device: &Device) -> Self {
        Self::new(
            label,
            option.into(),
            DiscoveryState::Ok,
            vec![DiscoveryDevice::from_device(device)],
            None,
            None,
            Some(device.clone()),
        )
    }

    fn failed(
        label: &str,
        option: &str,
        devices: Vec<DiscoveryDevice>,
        kind: io::ErrorKind,
        message: impl Into<String>,
    ) -> Self {
        Self::new(
            label,
            option.into(),
            DiscoveryState::Fail,
            devices,
            Some(message.into()),
            Some(kind),
            None,
        )
    }

    fn ambiguous(
        label: &str,
        option: &str,
        devices: Vec<DiscoveryDevice>,
        message: impl Into<String>,
    ) -> Self {
        Self::new(
            label,
            option.into(),
            DiscoveryState::Ambiguous,
            devices,
            Some(message.into()),
            Some(io::ErrorKind::InvalidData),
            None,
        )
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct DiscoveryReport {
    pub(super) rows: Vec<DiscoveryRow>,
}

impl DiscoveryReport {
    pub(super) fn failure(error: &io::Error) -> Self {
        Self {
            rows: vec![DiscoveryRow::failed(
                FAILURE_LABEL,
                "",
                Vec::new(),
                error.kind(),
                error.to_string(),
            )],
        }
    }

    fn is_ready(&self) -> bool {
        self.rows.iter().all(|row| !row.state.is_failure())
    }

    fn first_failure(&self) -> Option<io::Error> {
        // Preserve startup dependency order even though the panel lists HID
        // before audio to match `--list`.
        const PRIORITY: &[&str] = &[
            "Video capture",
            "Capture metadata",
            "Audio",
            "Scaler",
            "HID controller",
        ];
        let row = PRIORITY
            .iter()
            .find_map(|label| {
                self.rows
                    .iter()
                    .find(|row| row.label == *label && row.state.is_failure())
            })
            .or_else(|| self.rows.iter().find(|row| row.state.is_failure()))?;
        Some(io::Error::new(
            row.kind.unwrap_or(io::ErrorKind::Other),
            row.message
                .clone()
                .unwrap_or_else(|| format!("{} failed", row.label)),
        ))
    }
}

#[derive(Debug)]
pub(super) struct DiscoveryStartup {
    pub(super) devices: ControlDevices,
    pub(super) selection: SelectionState,
    pub(super) audio: Option<ResolvedAudio>,
}

#[derive(Default)]
pub(super) struct UiHandoff {
    app_layout: Option<super::app_layout::AppLayout>,
    focused: BTreeSet<keyboard::KeyboardId>,
}

impl UiHandoff {
    fn observe_keyboard(&mut self, event: keyboard::KeyboardEvent) {
        match event {
            keyboard::KeyboardEvent::Enter(id) => {
                self.focused.insert(id);
            }
            keyboard::KeyboardEvent::Leave(id) => {
                self.focused.remove(&id);
            }
            keyboard::KeyboardEvent::Overflow => self.focused.clear(),
            keyboard::KeyboardEvent::Key { .. } => {}
        }
    }

    pub(super) fn apply(self, keyboard: &mut keyboard::Keyboard) -> Result<(), String> {
        if let Some(layout) = self.app_layout {
            log::info!("Local shortcut layout: {}", layout.name());
            keyboard.set_app_layout(layout)?;
        }
        let now = Instant::now();
        for id in self.focused {
            let _ = keyboard.handle(keyboard::KeyboardEvent::Enter(id), now);
        }
        Ok(())
    }
}

pub(super) struct DiscoveryReady {
    devices: ControlDevices,
    audio: Option<ResolvedAudio>,
}

pub(super) struct DiscoveryOutcome {
    pub(super) report: DiscoveryReport,
    pub(super) ready: Option<DiscoveryReady>,
}

impl DiscoveryOutcome {
    pub(super) fn discovery_failure(error: io::Error) -> Self {
        Self {
            report: DiscoveryReport::failure(&error),
            ready: None,
        }
    }

    pub(super) fn error(&self) -> Option<io::Error> {
        self.report.first_failure()
    }
}

pub(super) struct DiscoverySession {
    selection: SelectionConfig,
    metadata_spec: MetadataSpec,
    selectors: SelectionState,
}

impl DiscoverySession {
    pub(super) fn new(selection: SelectionConfig) -> Self {
        let metadata_spec = match (&selection.capture, &selection.metadata) {
            (CaptureSpec::None, MetadataSpec::Capture) => MetadataSpec::None,
            (_, spec) => spec.clone(),
        };
        let selectors = SelectionState {
            capture: selection.capture.selector(),
            metadata: MetadataSelection::new(&metadata_spec, None, selection.metadata_protocol),
            hid: HidSelection::new(
                &selection.hid,
                selection.hid_protocol,
                selection.hid_baud_rate,
            ),
            scaler: ScalerSelection::new(
                &selection.scaler,
                selection.scaler_protocol,
                selection.scaler_baud_rate,
            ),
        };
        Self {
            selection,
            metadata_spec,
            selectors,
        }
    }

    pub(super) fn probe(&mut self, devices: &[Device]) -> io::Result<DiscoveryOutcome> {
        validate_follow_specs(devices, &self.selection)?;

        let selectors = &mut self.selectors;
        let (capture_row, capture) =
            capture_row(&self.selection.capture, &mut selectors.capture, devices);
        let capture_state = capture_row.state;
        let capture_ids = capture_row
            .devices
            .iter()
            .filter_map(|device| device.usb_id)
            .collect::<Vec<_>>();

        selectors.metadata.set_capture(capture.as_ref());
        let (metadata_row, metadata) = metadata_row(
            &self.selection,
            &self.metadata_spec,
            capture.as_ref(),
            devices,
            &mut selectors.metadata,
        );

        let (audio_row, audio) = audio_row(
            &self.selection,
            capture.as_ref(),
            capture_state,
            &capture_ids,
            discover_sources,
        );

        let (scaler_row, scaler) = scaler_row(&self.selection, devices, &mut selectors.scaler);
        let (hid_row, hid) = hid_row(&self.selection, devices, &mut selectors.hid);

        let report = DiscoveryReport {
            rows: vec![capture_row, metadata_row, hid_row, audio_row, scaler_row],
        };
        let ready = report.is_ready().then_some(DiscoveryReady {
            devices: ControlDevices {
                capture,
                metadata,
                hid,
                scaler,
            },
            audio,
        });
        Ok(DiscoveryOutcome { report, ready })
    }

    pub(super) fn into_startup(self, ready: DiscoveryReady) -> io::Result<DiscoveryStartup> {
        let selection = SelectionState {
            capture: self
                .selectors
                .capture
                .bind(ready.devices.capture.as_ref())?,
            metadata: self
                .selectors
                .metadata
                .bind(ready.devices.metadata.as_ref())?,
            hid: self.selectors.hid.bind(ready.devices.hid.as_ref())?,
            scaler: self.selectors.scaler.bind(ready.devices.scaler.as_ref())?,
        };
        Ok(DiscoveryStartup {
            devices: ready.devices,
            selection,
            audio: ready.audio,
        })
    }
}

#[cfg(test)]
fn probe(devices: &[Device], selection: &SelectionConfig) -> io::Result<DiscoveryOutcome> {
    DiscoverySession::new(selection.clone()).probe(devices)
}

const CAPTURE_ROLE: CandidateRole = CandidateRole::new(
    "Video capture",
    "video capture",
    "--capture",
    DeviceRole::Capture,
);
const METADATA_ROLE: CandidateRole = CandidateRole::new(
    "Capture metadata",
    "capture metadata",
    "--metadata",
    DeviceRole::Metadata,
);
const SCALER_ROLE: CandidateRole =
    CandidateRole::new("Scaler", "scaler", "--scaler", DeviceRole::Scaler);
const HID_ROLE: CandidateRole =
    CandidateRole::new("HID controller", "HID controller", "--hid", DeviceRole::Hid);

#[derive(Clone, Copy)]
struct CandidateRole {
    label: &'static str,
    ambiguous_role: &'static str,
    option_name: &'static str,
    device_role: DeviceRole,
}

impl CandidateRole {
    const fn new(
        label: &'static str,
        ambiguous_role: &'static str,
        option_name: &'static str,
        device_role: DeviceRole,
    ) -> Self {
        Self {
            label,
            ambiguous_role,
            option_name,
            device_role,
        }
    }

    fn option(&self, value: impl std::fmt::Display) -> String {
        format!("{} {value}", self.option_name)
    }

    fn resolve(
        &self,
        option: String,
        candidates: &[&Device],
        required: bool,
        devices: &[Device],
        missing: impl FnOnce() -> (io::ErrorKind, String),
    ) -> (DiscoveryRow, Option<Device>) {
        match candidates {
            [device] => {
                let selected = (*device).clone();
                (
                    DiscoveryRow::selected(self.label, &option, device),
                    Some(selected),
                )
            }
            [] if !required => (
                DiscoveryRow::message(
                    self.label,
                    &option,
                    DiscoveryState::Skip,
                    "No matching device found; optional.",
                ),
                None,
            ),
            [] => {
                let (kind, message) = missing();
                (
                    DiscoveryRow::failed(
                        self.label,
                        &option,
                        detected_candidates(self.device_role, devices),
                        kind,
                        message,
                    ),
                    None,
                )
            }
            _ => (
                DiscoveryRow::ambiguous(
                    self.label,
                    &option,
                    candidates
                        .iter()
                        .map(|device| DiscoveryDevice::from_device(device))
                        .collect(),
                    ambiguous_message(self.ambiguous_role, self.option_name),
                ),
                None,
            ),
        }
    }
}

fn capture_row(
    spec: &CaptureSpec,
    selector: &mut Selector,
    devices: &[Device],
) -> (DiscoveryRow, Option<Device>) {
    let option = CAPTURE_ROLE.option(spec);
    if matches!(spec, CaptureSpec::None) {
        return (
            DiscoveryRow::message(
                CAPTURE_ROLE.label,
                &option,
                DiscoveryState::Off,
                "Disabled by --capture none.",
            ),
            None,
        );
    }
    let candidates = selector.candidates(devices);
    let required = selector.is_required();
    CAPTURE_ROLE.resolve(option, &candidates, required, devices, || match spec {
        CaptureSpec::Device(spec) => {
            if let Some(error) = wrong_subsystem_error(DeviceRole::Capture, spec, devices) {
                (error.kind(), error.to_string())
            } else {
                (
                    io::ErrorKind::NotFound,
                    "No matching video capture endpoint. Use --capture to select one or --capture none to disable.".into(),
                )
            }
        }
        _ => (
            io::ErrorKind::NotFound,
            "No matching video capture endpoint found. Connect one or use --capture none to disable.".into(),
        ),
    })
}

fn metadata_row(
    selection: &SelectionConfig,
    metadata_spec: &MetadataSpec,
    capture: Option<&Device>,
    devices: &[Device],
    selector: &mut MetadataSelection,
) -> (DiscoveryRow, Option<Device>) {
    let option = METADATA_ROLE.option(&selection.metadata);
    if matches!(selection.metadata, MetadataSpec::None) {
        return (
            DiscoveryRow::message(
                METADATA_ROLE.label,
                &option,
                DiscoveryState::Off,
                "Disabled by --metadata none.",
            ),
            None,
        );
    }
    if matches!(metadata_spec, MetadataSpec::None) {
        return (
            DiscoveryRow::message(
                METADATA_ROLE.label,
                &option,
                DiscoveryState::Off,
                "Disabled by --capture none.",
            ),
            None,
        );
    }
    if matches!(metadata_spec, MetadataSpec::Capture) && capture.is_none() {
        return (
            DiscoveryRow::with_devices(
                METADATA_ROLE.label,
                &option,
                DiscoveryState::Wait,
                detected_candidates(DeviceRole::Metadata, devices),
                "Waiting for video capture.",
            ),
            None,
        );
    }
    if selector.is_disabled() {
        return (
            DiscoveryRow::message(
                METADATA_ROLE.label,
                &option,
                DiscoveryState::Off,
                "Disabled.",
            ),
            None,
        );
    }
    let candidates = selector.candidates(devices);
    let required = selector.is_required();
    METADATA_ROLE.resolve(option, &candidates, required, devices, || {
        match &selection.metadata {
            MetadataSpec::Device(spec) => {
                if let Some(error) = wrong_subsystem_error(DeviceRole::Metadata, spec, devices) {
                    (error.kind(), error.to_string())
                } else if selection.metadata_protocol.is_none()
                    && let Some(device) = selector.first_unsupported_match(devices)
                {
                    (
                        io::ErrorKind::Unsupported,
                        format!(
                            "Unsupported capture metadata endpoint: {}; use --metadata-protocol or --metadata none to disable metadata.",
                            describe_device(device)
                        ),
                    )
                } else {
                    (
                        io::ErrorKind::NotFound,
                        "No matching capture metadata endpoint. Use --metadata to select one or --metadata none to disable.".into(),
                    )
                }
            }
            MetadataSpec::Capture => (
                io::ErrorKind::NotFound,
                match capture {
                    Some(capture) => format!(
                        "No supported capture metadata endpoint for capture {}. Use --metadata to select one or --metadata none to disable.",
                        describe_device(capture)
                    ),
                    None => "No matching capture metadata endpoint. Use --metadata to select one or --metadata none to disable.".into(),
                },
            ),
            _ => (
                io::ErrorKind::NotFound,
                "No matching capture metadata endpoint. Use --metadata to select one or --metadata none to disable.".into(),
            ),
        }
    })
}

fn audio_row(
    selection: &SelectionConfig,
    capture: Option<&Device>,
    capture_state: DiscoveryState,
    capture_ids: &[UsbId],
    discover_sources: impl FnOnce() -> io::Result<Vec<AudioSource>>,
) -> (DiscoveryRow, Option<ResolvedAudio>) {
    let option = format!("--audio {}", selection.audio);
    let effective = effective_audio_spec(selection, capture);
    if matches!(effective, AudioSpec::None) {
        let message = if matches!(selection.audio, AudioSpec::None) {
            "Disabled by --audio none."
        } else if matches!(selection.capture, CaptureSpec::None) {
            "Disabled by --capture none."
        } else {
            "Disabled because no capture was selected."
        };
        return (
            DiscoveryRow::message("Audio", &option, DiscoveryState::Off, message),
            None,
        );
    }
    let optional = matches!(effective, AudioSpec::AutoOrNone);
    if matches!(effective, AudioSpec::Auto | AudioSpec::AutoOrNone) && capture.is_none() {
        if capture_state.is_failure() {
            let devices: Vec<DiscoveryDevice> = if capture_ids.is_empty() {
                Vec::new()
            } else {
                discover_sources()
                    .map(|sources| {
                        app_audio::sources_for_captures(capture_ids, &sources)
                            .iter()
                            .map(DiscoveryDevice::from_audio)
                            .collect()
                    })
                    .unwrap_or_default()
            };
            return (
                DiscoveryRow::with_devices(
                    "Audio",
                    &option,
                    DiscoveryState::Wait,
                    devices,
                    "Waiting for video capture.",
                ),
                None,
            );
        }
        if optional {
            return (
                DiscoveryRow::message(
                    "Audio",
                    &option,
                    DiscoveryState::Skip,
                    "No matching audio source found; optional.",
                ),
                None,
            );
        }
        return (
            DiscoveryRow::failed(
                "Audio",
                &option,
                Vec::new(),
                io::ErrorKind::NotFound,
                "No video capture is available for audio auto.",
            ),
            None,
        );
    }
    let sources = match discover_sources() {
        Ok(sources) => sources,
        Err(_error) if optional => {
            return (
                DiscoveryRow::message(
                    "Audio",
                    &option,
                    DiscoveryState::Skip,
                    "Audio unavailable; optional.",
                ),
                None,
            );
        }
        Err(error) => {
            let kind = error.kind();
            return (
                DiscoveryRow::failed("Audio", &option, Vec::new(), kind, error.to_string()),
                None,
            );
        }
    };
    match app_audio::resolve(&effective, capture, &sources) {
        Ok(Some(resolved)) => (
            DiscoveryRow::found(
                "Audio",
                &option,
                vec![DiscoveryDevice::from_audio(&resolved.source)],
            ),
            Some(resolved),
        ),
        Ok(None) if optional => (
            DiscoveryRow::message(
                "Audio",
                &option,
                DiscoveryState::Skip,
                "No matching audio source found; optional.",
            ),
            None,
        ),
        Ok(None) => (
            DiscoveryRow::failed(
                "Audio",
                &option,
                Vec::new(),
                io::ErrorKind::NotFound,
                "No matching audio source found.",
            ),
            None,
        ),
        Err(error) => {
            let devices = app_audio::matching_sources(&effective, capture, &sources)
                .iter()
                .map(DiscoveryDevice::from_audio)
                .collect();
            if error.kind() == io::ErrorKind::InvalidData {
                (
                    DiscoveryRow::ambiguous(
                        "Audio",
                        &option,
                        devices,
                        ambiguous_message("audio source", "--audio"),
                    ),
                    None,
                )
            } else {
                let kind = error.kind();
                (
                    DiscoveryRow::failed("Audio", &option, devices, kind, error.to_string()),
                    None,
                )
            }
        }
    }
}

fn scaler_row(
    selection: &SelectionConfig,
    devices: &[Device],
    selector: &mut ScalerSelection,
) -> (DiscoveryRow, Option<Device>) {
    let option = SCALER_ROLE.option(&selection.scaler);
    if matches!(selection.scaler, ScalerSpec::None) {
        return (
            DiscoveryRow::message(
                SCALER_ROLE.label,
                &option,
                DiscoveryState::Off,
                "Disabled by --scaler none.",
            ),
            None,
        );
    }
    let candidates = selector.candidates(devices);
    let required = selector.is_required();
    SCALER_ROLE.resolve(option, &candidates, required, devices, || {
        match &selection.scaler {
            ScalerSpec::Device(spec) => {
                if let Some(error) = wrong_subsystem_error(DeviceRole::Scaler, spec, devices) {
                    (error.kind(), error.to_string())
                } else if selection.scaler_protocol.is_none()
                    && let Some(device) = selector.first_unsupported_match(devices)
                {
                    (
                        io::ErrorKind::Unsupported,
                        format!(
                            "Unsupported Extron scaler endpoint: {}; use --scaler-protocol or --scaler none to disable the scaler.",
                            describe_device(device)
                        ),
                    )
                } else {
                    (
                        io::ErrorKind::NotFound,
                        "No matching Extron scaler endpoint. Use --scaler to select one or --scaler none to disable.".into(),
                    )
                }
            }
            _ => (
                io::ErrorKind::NotFound,
                "No matching Extron scaler endpoint found. Connect one or use --scaler none to disable.".into(),
            ),
        }
    })
}

fn hid_row(
    selection: &SelectionConfig,
    devices: &[Device],
    selector: &mut HidSelection,
) -> (DiscoveryRow, Option<Device>) {
    let option = HID_ROLE.option(&selection.hid);
    if matches!(selection.hid, HidSpec::None) {
        return (
            DiscoveryRow::message(
                HID_ROLE.label,
                &option,
                DiscoveryState::Off,
                "Disabled by --hid none.",
            ),
            None,
        );
    }
    let candidates = selector.candidates(devices);
    let required = selector.is_required();
    HID_ROLE.resolve(option, &candidates, required, devices, || {
        match &selection.hid {
            HidSpec::Device(spec) => {
                if let Some(error) = wrong_subsystem_error(DeviceRole::Hid, spec, devices) {
                    (error.kind(), error.to_string())
                } else if selection.hid_protocol.is_none()
                    && let Some(device) = selector.first_unsupported_match(devices)
                {
                    (
                        io::ErrorKind::Unsupported,
                        format!(
                            "Unsupported HID controller endpoint: {}; use --hid-protocol or --hid none to disable HID.",
                            describe_device(device)
                        ),
                    )
                } else {
                    (
                        io::ErrorKind::NotFound,
                        "No matching HID controller endpoint. Use --hid to select one or --hid none to disable HID.".into(),
                    )
                }
            }
            _ => (
                io::ErrorKind::NotFound,
                "No matching HID controller endpoint found. Connect one or use --hid none to disable HID.".into(),
            ),
        }
    })
}

fn ambiguous_message(role: &str, option: &str) -> String {
    format!("Ambiguous {role}; use {option} to select one.")
}

fn detected_candidates(role: DeviceRole, devices: &[Device]) -> Vec<DiscoveryDevice> {
    Selector::new(role, DeviceSpec::Auto)
        .candidates(devices)
        .into_iter()
        .map(DiscoveryDevice::from_device)
        .collect()
}

pub(super) fn status(report: &DiscoveryReport) -> UiStatus {
    UiStatus {
        video_problem: None,
        osd: OsdStatus {
            visible: false,
            ..Default::default()
        },
        menu: Some(Arc::new(menu(report))),
        ..Default::default()
    }
}

fn menu(report: &DiscoveryReport) -> ActionMenu {
    let mut items = Vec::new();
    for row in &report.rows {
        items.push(MenuItem::TonedText {
            text: title_line(row),
            tone: row.state.tone(),
        });
        if row.devices.is_empty() {
            if row.label == FAILURE_LABEL {
                if let Some(message) = &row.message {
                    for line in information::wrapped_lines(message, 4, MESSAGE_WIDTH) {
                        items.push(MenuItem::TonedText {
                            text: indent(&line),
                            tone: MenuTone::Text,
                        });
                    }
                }
            } else {
                items.push(MenuItem::TonedText {
                    text: indent(NO_DEVICES),
                    tone: MenuTone::Text,
                });
            }
        } else {
            for device in row.devices.iter().take(MAX_VISIBLE_DEVICES) {
                items.push(MenuItem::TonedText {
                    text: indent(&device_line(device)),
                    tone: MenuTone::Text,
                });
            }
            if row.devices.len() > MAX_VISIBLE_DEVICES {
                items.push(MenuItem::TonedText {
                    text: indent(&format!(
                        "+{} more; run --list",
                        row.devices.len() - MAX_VISIBLE_DEVICES
                    )),
                    tone: MenuTone::Text,
                });
            }
        }
        items.push(MenuItem::Text(String::new()));
    }
    items.push(MenuItem::Text(PANEL_FOOTER.into()));
    ActionMenu {
        title: PANEL_TITLE.into(),
        body: String::new(),
        items,
    }
}

fn title_line(row: &DiscoveryRow) -> String {
    let option = if row.option.is_empty() {
        String::new()
    } else {
        format!("  {}", row.option)
    };
    clean_line(
        format!(
            "{:<width$} {:<18}{}",
            row.state.label(),
            row.label,
            option,
            width = STATUS_WIDTH
        )
        .trim_end(),
    )
}

fn device_line(device: &DiscoveryDevice) -> String {
    let usb = device
        .usb_id
        .map(|id| format!("0x{:04x}:0x{:04x}", id.vendor_id, id.product_id));
    let path = device.path.as_ref().map(|path| path.display().to_string());
    let name = device.name.clone();
    let parts: Vec<_> = [usb, path, name]
        .into_iter()
        .flatten()
        .filter(|part| !part.is_empty())
        .collect();
    clean_line(parts.join("  "))
}

fn indent(text: &str) -> String {
    format!("      {text}")
}

fn clean_line(text: impl AsRef<str>) -> String {
    text.as_ref()
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(information::TEXT_WIDTH)
        .collect()
}

pub(super) fn run_ui(
    control: &mut ApplicationSide,
    mut session: DiscoverySession,
    initial_report: DiscoveryReport,
) -> io::Result<Option<(DiscoveryStartup, UiHandoff)>> {
    let mut displayed = initial_report;
    control.present(status(&displayed), None);
    let mut next_scan = Instant::now() + SCAN_INTERVAL;
    let mut stable: Option<(DiscoveryReport, Instant)> = None;
    let mut handoff = UiHandoff::default();

    loop {
        if control.is_closing() {
            return Ok(None);
        }
        while let Some(event) = control.poll_event() {
            match event {
                UiEvent::Closing => return Ok(None),
                UiEvent::AppLayout(layout) => handoff.app_layout = Some(layout),
                UiEvent::Keyboard(event) => match event {
                    keyboard::KeyboardEvent::Key {
                        key: HidKey::Escape,
                        state: ButtonState::Pressed,
                        ..
                    } => return Ok(None),
                    keyboard::KeyboardEvent::Enter(_)
                    | keyboard::KeyboardEvent::Leave(_)
                    | keyboard::KeyboardEvent::Overflow => {
                        handoff.observe_keyboard(event);
                    }
                    keyboard::KeyboardEvent::Key { .. } => {}
                },
                _ => {}
            }
        }
        if control.is_closing() {
            return Ok(None);
        }
        let now = Instant::now();
        if now < next_scan {
            control.wait(Some(next_scan.saturating_duration_since(now)))?;
            continue;
        }
        next_scan = now + SCAN_INTERVAL;
        let outcome = match discover() {
            Ok(devices) => session.probe(&devices)?,
            Err(error) => DiscoveryOutcome::discovery_failure(error),
        };
        let DiscoveryOutcome { report, ready } = outcome;
        if report != displayed {
            displayed = report.clone();
            control.present(status(&displayed), None);
        }
        if let Some(ready) = ready {
            if let Some((previous, since)) = &stable
                && previous == &report
            {
                if now.saturating_duration_since(*since) >= STABLE_DURATION {
                    return Ok(Some((session.into_startup(ready)?, handoff)));
                }
            } else {
                stable = Some((report, now));
            }
        } else {
            stable = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::inventory;
    use super::*;
    use crate::{
        application::{
            app_layout::{self, AppLayoutChoice},
            keyboard::{Effect, Keyboard, KeyboardId},
        },
        audio::{AudioDevice, AudioSource},
        cli::MenuKey,
        device::Subsystem,
        text_input::local_test_keymap,
    };

    fn audio_source(node_name: &str, usb_id: UsbId, description: &str) -> AudioSource {
        AudioSource {
            node_name: node_name.into(),
            description: Some(description.into()),
            channels: Some(2),
            is_monitor: false,
            is_virtual: false,
            device: Some(AudioDevice {
                vendor_id: Some(format!("{:04x}", usb_id.vendor_id)),
                product_id: Some(format!("{:04x}", usb_id.product_id)),
                serial: None,
                bus: Some("usb".into()),
                bus_path: None,
            }),
        }
    }

    fn selection() -> SelectionConfig {
        SelectionConfig {
            capture: CaptureSpec::Auto,
            metadata: MetadataSpec::Capture,
            hid: HidSpec::Device(DeviceSpec::Auto),
            scaler: ScalerSpec::AutoOrNone,
            audio: AudioSpec::None,
            ..Default::default()
        }
    }

    fn row<'a>(report: &'a DiscoveryReport, label: &str) -> &'a DiscoveryRow {
        report
            .rows
            .iter()
            .find(|row| row.label == label)
            .unwrap_or_else(|| panic!("missing row {label}"))
    }

    #[test]
    fn discovery_accepts_complete_inventory() {
        let devices = inventory();
        let selection = selection();
        let outcome = probe(&devices, &selection).unwrap();
        assert!(outcome.ready.is_some());
        assert!(outcome.error().is_none());
        assert_eq!(
            row(&outcome.report, "Video capture").state,
            DiscoveryState::Ok
        );
        assert_eq!(
            row(&outcome.report, "Capture metadata").state,
            DiscoveryState::Ok
        );
        assert_eq!(row(&outcome.report, "Audio").state, DiscoveryState::Off);
        assert_eq!(row(&outcome.report, "Scaler").state, DiscoveryState::Skip);
        assert_eq!(
            row(&outcome.report, "HID controller").state,
            DiscoveryState::Ok
        );
        let labels: Vec<_> = outcome
            .report
            .rows
            .iter()
            .map(|row| row.label.as_str())
            .collect();
        assert_eq!(
            labels,
            [
                "Video capture",
                "Capture metadata",
                "HID controller",
                "Audio",
                "Scaler"
            ]
        );
    }

    #[test]
    fn discovery_session_supports_consecutive_successful_rescans() {
        let full = inventory();
        let mut devices = full.clone();
        devices.retain(|device| device.subsystem != Subsystem::Hidraw);
        let mut session = DiscoverySession::new(selection());

        let initial = session.probe(&devices).unwrap();
        assert!(initial.ready.is_none());

        let first = session.probe(&full).unwrap();
        assert!(first.ready.is_some());
        assert!(first.error().is_none());

        // Waiting discovery rescans after the first successful probe to confirm
        // stability; the session must still own its selectors.
        let second = session.probe(&full).unwrap();
        assert!(second.ready.is_some());
        let startup = session.into_startup(second.ready.unwrap()).unwrap();
        assert!(startup.devices.capture.is_some());
        assert!(startup.devices.hid.is_some());
    }

    #[test]
    fn discovery_handoff_binds_automatic_and_optional_devices() {
        let mut original = inventory();
        let mut scaler = original[0].clone();
        scaler.devnode = "/dev/ttyUSB10".into();
        scaler.usb.as_mut().unwrap().id = UsbId {
            vendor_id: 0x1ce2,
            product_id: 0x0002,
        };
        original.push(scaler);
        for optional in [false, true] {
            let config = SelectionConfig {
                capture: if optional {
                    CaptureSpec::AutoOrNone
                } else {
                    CaptureSpec::Auto
                },
                metadata: if optional {
                    MetadataSpec::AutoOrNone
                } else {
                    MetadataSpec::Capture
                },
                hid: if optional {
                    HidSpec::AutoOrNone
                } else {
                    HidSpec::Device(DeviceSpec::Auto)
                },
                scaler: if optional {
                    ScalerSpec::AutoOrNone
                } else {
                    ScalerSpec::Auto
                },
                ..selection()
            };
            let mut session = DiscoverySession::new(config);
            let outcome = session.probe(&original).unwrap();
            let mut startup = session.into_startup(outcome.ready.unwrap()).unwrap();
            let mut different = original.clone();
            for device in &mut different {
                device.usb.as_mut().unwrap().id = match device.subsystem {
                    Subsystem::Video4Linux | Subsystem::Hidraw => UsbId {
                        vendor_id: 0x534d,
                        product_id: 0x2109,
                    },
                    _ => UsbId {
                        vendor_id: 0x1a86,
                        product_id: 0x55d3,
                    },
                };
            }
            assert!(startup.selection.capture.candidates(&different).is_empty());
            assert!(startup.selection.metadata.candidates(&different).is_empty());
            assert!(startup.selection.hid.candidates(&different).is_empty());
            assert!(startup.selection.scaler.candidates(&different).is_empty());

            let mut returned = original.clone();
            for (index, device) in returned.iter_mut().enumerate() {
                device.devnode = format!("/dev/renumbered{index}").into();
                device.usb.as_mut().unwrap().syspath = format!("/sys/other-port{index}").into();
            }
            for candidates in [
                startup.selection.capture.candidates(&returned),
                startup.selection.metadata.candidates(&returned),
                startup.selection.hid.candidates(&returned),
                startup.selection.scaler.candidates(&returned),
            ] {
                assert_eq!(candidates.len(), 1);
                assert!(
                    candidates[0]
                        .devnode
                        .to_str()
                        .unwrap()
                        .contains("renumbered")
                );
            }
            assert_eq!(
                startup.selection.hid.protocol(),
                Some(crate::hardware::ControllerKind::KvmGo)
            );
            assert_eq!(startup.selection.hid.baud_rate(), Some(115_200));
            assert_eq!(
                startup.selection.metadata.protocol(),
                Some(crate::hardware::MetadataProtocol::Ms2130s)
            );
        }
    }

    #[test]
    fn automatic_selection_remains_flexible_until_the_discovery_handoff() {
        let mut devices = inventory();
        let mut session = DiscoverySession::new(selection());
        assert!(session.probe(&devices).unwrap().ready.is_some());
        for device in &mut devices {
            device.usb.as_mut().unwrap().id = match device.subsystem {
                Subsystem::Tty => UsbId {
                    vendor_id: 0x1a86,
                    product_id: 0x55d3,
                },
                _ => UsbId {
                    vendor_id: 0x534d,
                    product_id: 0x2109,
                },
            };
        }
        let outcome = session.probe(&devices).unwrap();
        let mut startup = session.into_startup(outcome.ready.unwrap()).unwrap();
        assert!(
            startup
                .selection
                .capture
                .candidates(&inventory())
                .is_empty()
        );
        assert!(startup.selection.hid.candidates(&inventory()).is_empty());
        assert_eq!(
            startup.selection.hid.protocol(),
            Some(crate::hardware::ControllerKind::Ch9329)
        );
        assert_eq!(startup.selection.hid.baud_rate(), Some(9_600));
    }

    #[test]
    fn absent_optional_capture_also_omits_paired_metadata() {
        let mut session = DiscoverySession::new(SelectionConfig {
            capture: CaptureSpec::AutoOrNone,
            metadata: MetadataSpec::Capture,
            hid: HidSpec::None,
            audio: AudioSpec::None,
            ..Default::default()
        });
        let outcome = session.probe(&[]).unwrap();
        let startup = session.into_startup(outcome.ready.unwrap()).unwrap();
        assert!(startup.selection.capture.is_disabled());
        assert!(startup.selection.metadata.is_disabled());
    }

    #[test]
    fn optional_audio_binding_uses_the_discovery_result() {
        let selection = SelectionConfig {
            audio: AudioSpec::AutoOrNone,
            ..selection()
        };
        let devices = inventory();
        let capture = &devices[2];
        let source = audio_source("original", capture.usb_id().unwrap(), "KVM audio");
        for sources in [Vec::new(), vec![source]] {
            let expected = !sources.is_empty();
            let (_, resolved) =
                audio_row(&selection, Some(capture), DiscoveryState::Ok, &[], || {
                    Ok(sources)
                });
            assert_eq!(resolved.is_some(), expected);
            if let Some(resolved) = resolved {
                assert!(
                    matches!(resolved.matcher, crate::audio::AudioMatcher::Usb(id) if Some(id) == capture.usb_id())
                );
            } else {
                // No backend or inventory watcher is created for an omitted role.
                assert!(app_audio::Control::start(None).unwrap().is_none());
            }
        }
    }

    #[test]
    fn discovery_reports_missing_capture_first() {
        let mut devices = inventory();
        devices.retain(|device| device.subsystem != Subsystem::Video4Linux);
        let outcome = probe(&devices, &selection()).unwrap();
        assert!(outcome.ready.is_none());
        let error = outcome.error().unwrap();
        let report = outcome.report;
        assert_eq!(row(&report, "Video capture").state, DiscoveryState::Fail);
        assert_eq!(row(&report, "Capture metadata").state, DiscoveryState::Wait);
        assert_eq!(row(&report, "Audio").state, DiscoveryState::Off);
        assert_eq!(row(&report, "Scaler").state, DiscoveryState::Skip);
        assert_eq!(row(&report, "HID controller").state, DiscoveryState::Ok);
        assert!(error.to_string().contains("video capture"));
    }

    #[test]
    fn ambiguous_capture_still_lists_detected_metadata_devices() {
        let mut devices = inventory();
        let mut second_capture = devices[2].clone();
        second_capture.devnode = "/dev/video6".into();
        second_capture.usb.as_mut().unwrap().id = UsbId {
            vendor_id: 0x534d,
            product_id: 0x2109,
        };
        let mut second_metadata = devices[1].clone();
        second_metadata.devnode = "/dev/hidraw14".into();
        second_metadata.usb.as_mut().unwrap().id = UsbId {
            vendor_id: 0x534d,
            product_id: 0x2109,
        };
        devices.push(second_capture);
        devices.push(second_metadata);

        let outcome = probe(&devices, &selection()).unwrap();
        let capture = row(&outcome.report, "Video capture");
        assert_eq!(capture.state, DiscoveryState::Ambiguous);
        assert_eq!(capture.devices.len(), 2);
        let metadata = row(&outcome.report, "Capture metadata");
        assert_eq!(metadata.state, DiscoveryState::Wait);
        assert_eq!(metadata.devices.len(), 2);
        assert!(metadata.devices.iter().any(|device| {
            device.path.as_deref() == Some(std::path::Path::new("/dev/hidraw14"))
        }));
        assert!(metadata.devices.iter().any(|device| {
            device.path.as_deref() == Some(std::path::Path::new("/dev/hidraw42"))
        }));
    }

    #[test]
    fn explicit_missing_capture_lists_detected_devices() {
        let devices = inventory();
        let mut selection = selection();
        selection.capture = CaptureSpec::Device(DeviceSpec::Path("/dev/video99".into()));
        let outcome = probe(&devices, &selection).unwrap();
        let capture = row(&outcome.report, "Video capture");
        assert_eq!(capture.state, DiscoveryState::Fail);
        assert_eq!(capture.option, "--capture /dev/video99");
        assert_eq!(capture.devices.len(), 1);
        assert_eq!(
            capture.devices[0].path.as_deref(),
            Some(std::path::Path::new("/dev/video24"))
        );
        assert!(capture.message.as_deref().unwrap().contains("/dev/video99"));
    }

    #[test]
    fn ambiguous_capture_reports_all_candidates_with_generic_guidance() {
        let mut devices = inventory();
        let mut duplicate = devices[2].clone();
        duplicate.devnode = "/dev/video25".into();
        devices.push(duplicate);
        let outcome = probe(&devices, &selection()).unwrap();
        let capture = row(&outcome.report, "Video capture");
        assert_eq!(capture.state, DiscoveryState::Ambiguous);
        assert_eq!(capture.devices.len(), 2);
        assert_eq!(
            capture.message.as_deref(),
            Some("Ambiguous video capture; use --capture to select one.")
        );
        assert_eq!(outcome.error().unwrap().kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn all_optional_roles_can_start_without_devices() {
        let selection = SelectionConfig {
            capture: CaptureSpec::AutoOrNone,
            metadata: MetadataSpec::AutoOrNone,
            hid: HidSpec::AutoOrNone,
            scaler: ScalerSpec::AutoOrNone,
            audio: AudioSpec::AutoOrNone,
            audio_explicit: true,
            ..Default::default()
        };
        let mut session = DiscoverySession::new(selection);
        let outcome = session.probe(&[]).unwrap();
        assert!(outcome.ready.is_some());
        for label in [
            "Video capture",
            "Capture metadata",
            "Audio",
            "Scaler",
            "HID controller",
        ] {
            assert_eq!(
                row(&outcome.report, label).state,
                DiscoveryState::Skip,
                "{label}"
            );
        }
        let mut startup = session.into_startup(outcome.ready.unwrap()).unwrap();
        let devices = inventory();
        assert!(startup.selection.capture.is_disabled());
        assert!(startup.selection.metadata.is_disabled());
        assert!(startup.selection.hid.is_disabled());
        assert!(startup.selection.scaler.is_disabled());
        assert!(startup.selection.capture.candidates(&devices).is_empty());
        assert!(startup.selection.metadata.candidates(&devices).is_empty());
        assert!(startup.selection.hid.candidates(&devices).is_empty());
        assert!(startup.selection.scaler.candidates(&devices).is_empty());
        assert!(startup.audio.is_none());
    }

    #[test]
    fn audio_wait_lists_sources_tied_to_detected_captures() {
        let mut selection = selection();
        selection.audio = AudioSpec::Auto;
        selection.audio_explicit = true;
        let capture_ids = [
            UsbId {
                vendor_id: 0x345f,
                product_id: 0x2132,
            },
            UsbId {
                vendor_id: 0x534d,
                product_id: 0x2109,
            },
        ];
        let sources = vec![
            audio_source("node:tied_one", capture_ids[0], "Tied One"),
            audio_source("node:tied_two", capture_ids[1], "Tied Two"),
            audio_source(
                "node:unrelated",
                UsbId {
                    vendor_id: 0x1ce2,
                    product_id: 0x0002,
                },
                "Unrelated",
            ),
        ];
        let (row, _) = audio_row(&selection, None, DiscoveryState::Fail, &capture_ids, || {
            Ok(sources)
        });
        assert_eq!(row.state, DiscoveryState::Wait);
        assert_eq!(row.devices.len(), 2);
        assert!(
            row.devices
                .iter()
                .any(|device| device.name.as_deref() == Some("Tied One"))
        );
        assert!(
            row.devices
                .iter()
                .any(|device| device.name.as_deref() == Some("Tied Two"))
        );
        assert!(
            !row.devices
                .iter()
                .any(|device| device.name.as_deref() == Some("Unrelated"))
        );

        // Optional audio does not probe PipeWire once capture resolved to none.
        let mut optional = selection.clone();
        optional.audio = AudioSpec::AutoOrNone;
        let (row, _) = audio_row(&optional, None, DiscoveryState::Skip, &[], || {
            panic!("optional audio should not probe without capture")
        });
        assert_eq!(row.state, DiscoveryState::Skip);
        assert!(row.devices.is_empty());
    }

    #[test]
    fn discovery_menu_uses_short_device_lists() {
        let outcome = probe(&[], &selection()).unwrap();
        let menu = menu(&outcome.report);
        let texts: Vec<_> = menu
            .items
            .iter()
            .filter_map(|item| match item {
                MenuItem::TonedText { text, .. } | MenuItem::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|text| text.contains("(none detected)")));
        assert!(!texts.iter().any(|text| text.contains("No matching")));
    }

    #[test]
    fn discovery_menu_caps_candidates_and_uses_expected_format() {
        let mut devices = inventory();
        for index in 0..4 {
            let mut duplicate = devices[2].clone();
            duplicate.devnode = format!("/dev/video{}", 30 + index).into();
            devices.push(duplicate);
        }
        let outcome = probe(&devices, &selection()).unwrap();
        let report = outcome.report;
        let capture = row(&report, "Video capture");
        assert_eq!(capture.state, DiscoveryState::Ambiguous);
        assert_eq!(capture.devices.len(), 5);
        let menu = menu(&report);
        assert_eq!(menu.title, "Device discovery");
        let texts: Vec<_> = menu
            .items
            .iter()
            .filter_map(|item| match item {
                MenuItem::TonedText { text, tone } => Some((text.clone(), *tone)),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|(text, _)| text.starts_with("AMBIGUOUS ")));
        assert!(texts.iter().any(|(text, _)| text.starts_with("WAIT ")));
        assert!(
            texts
                .iter()
                .any(|(text, _)| text.contains("+2 more; run --list"))
        );
        assert_eq!(
            menu.items.last(),
            Some(&MenuItem::Text(PANEL_FOOTER.into()))
        );
        let status = status(&report);
        assert!(status.video_problem.is_none());
        assert!(!status.osd.visible);
        assert!(status.menu.is_some());
    }

    #[test]
    fn discovery_session_retains_follow_identity_across_failed_rescans() {
        let mut devices = inventory();
        let mut selection = selection();
        selection.capture = CaptureSpec::Device(DeviceSpec::Follow("/dev/video24".into()));
        selection.metadata = MetadataSpec::None;
        selection.hid = HidSpec::Device(DeviceSpec::Path("/dev/hidraw99".into()));
        selection.scaler = ScalerSpec::None;
        let mut session = DiscoverySession::new(selection);

        let first = session.probe(&devices).unwrap();
        assert!(first.ready.is_none());
        assert_eq!(
            row(&first.report, "Video capture").state,
            DiscoveryState::Ok
        );
        assert_eq!(
            row(&first.report, "HID controller").state,
            DiscoveryState::Fail
        );

        let capture = devices
            .iter_mut()
            .find(|device| device.devnode == std::path::Path::new("/dev/video24"))
            .unwrap();
        capture.devnode = "/dev/video25".into();

        let second = session.probe(&devices).unwrap();
        assert_eq!(
            row(&second.report, "Video capture").state,
            DiscoveryState::Ok
        );
        assert_eq!(
            row(&second.report, "Video capture").devices[0]
                .path
                .as_deref(),
            Some(std::path::Path::new("/dev/video25"))
        );
    }

    #[test]
    fn duplicate_follow_and_usb_selectors_block_the_first_probe_until_resolved() {
        let inventory = inventory();
        let mut scaler = inventory[0].clone();
        scaler.devnode = "/dev/ttyUSB10".into();
        scaler.usb.as_mut().unwrap().id = UsbId {
            vendor_id: 0x1ce2,
            product_id: 0x0002,
        };
        for (role, label, original) in [
            (DeviceRole::Capture, "Video capture", &inventory[2]),
            (DeviceRole::Metadata, "Capture metadata", &inventory[1]),
            (DeviceRole::Hid, "HID controller", &inventory[0]),
            (DeviceRole::Scaler, "Scaler", &scaler),
        ] {
            for spec in [
                DeviceSpec::Follow(original.devnode.clone()),
                DeviceSpec::UsbId(original.usb_id().unwrap()),
            ] {
                let mut config = SelectionConfig {
                    capture: CaptureSpec::None,
                    metadata: MetadataSpec::None,
                    hid: HidSpec::None,
                    scaler: ScalerSpec::None,
                    audio: AudioSpec::None,
                    ..Default::default()
                };
                match role {
                    DeviceRole::Capture => config.capture = CaptureSpec::Device(spec),
                    DeviceRole::Metadata => config.metadata = MetadataSpec::Device(spec),
                    DeviceRole::Hid => config.hid = HidSpec::Device(spec),
                    DeviceRole::Scaler => config.scaler = ScalerSpec::Device(spec),
                }
                let mut duplicate = original.clone();
                duplicate.devnode = "/dev/duplicate".into();
                duplicate.usb.as_mut().unwrap().syspath = "/sys/other-port".into();
                let devices = [original.clone(), duplicate];
                let mut session = DiscoverySession::new(config);
                // Both the initial fast path and repeated waiting probes must
                // reject the duplicate USB identity, even with an explicit path.
                for _ in 0..2 {
                    let outcome = session.probe(&devices).unwrap();
                    assert!(outcome.ready.is_none(), "{label}");
                    assert_eq!(row(&outcome.report, label).state, DiscoveryState::Ambiguous);
                    assert_eq!(row(&outcome.report, label).devices.len(), 2);
                    assert_eq!(outcome.error().unwrap().kind(), io::ErrorKind::InvalidData);
                }
                // The originally named path can disappear: the resolved USB
                // type remains selected and the remaining unit can be used.
                let outcome = session.probe(&devices[1..]).unwrap();
                assert_eq!(row(&outcome.report, label).state, DiscoveryState::Ok);
                assert!(outcome.ready.is_some());
            }
        }
    }

    #[test]
    fn ui_handoff_tracks_current_focus_without_history() {
        let mut handoff = UiHandoff::default();
        for event in [
            keyboard::KeyboardEvent::Enter(KeyboardId(1)),
            keyboard::KeyboardEvent::Enter(KeyboardId(2)),
            keyboard::KeyboardEvent::Enter(KeyboardId(3)),
            keyboard::KeyboardEvent::Leave(KeyboardId(1)),
        ] {
            handoff.observe_keyboard(event);
        }
        assert_eq!(
            handoff.focused,
            BTreeSet::from([KeyboardId(2), KeyboardId(3)])
        );

        handoff.observe_keyboard(keyboard::KeyboardEvent::Enter(KeyboardId(4)));
        handoff.observe_keyboard(keyboard::KeyboardEvent::Overflow);
        assert!(handoff.focused.is_empty());

        handoff.observe_keyboard(keyboard::KeyboardEvent::Enter(KeyboardId(5)));
        let mut keyboard = Keyboard::new(MenuKey::Named(HidKey::ScrollLock));
        handoff.apply(&mut keyboard).unwrap();
        assert!(keyboard
            .handle(
                keyboard::KeyboardEvent::Key {
                    keyboard: KeyboardId(5),
                    key: HidKey::F,
                    state: ButtonState::Pressed,
                },
                Instant::now(),
            )
            .iter()
            .any(|effect| matches!(effect, Effect::Forward { keyboard, .. } if *keyboard == KeyboardId(5))));
        assert!(
            keyboard
                .handle(
                    keyboard::KeyboardEvent::Key {
                        keyboard: KeyboardId(2),
                        key: HidKey::F,
                        state: ButtonState::Pressed,
                    },
                    Instant::now(),
                )
                .is_empty()
        );
    }

    #[test]
    fn ui_handoff_preserves_focus_and_selected_layout() {
        let keymap = local_test_keymap("de", "", "");
        let layout = app_layout::select(
            &keymap,
            AppLayoutChoice::Auto,
            &app_layout::required_characters(None),
        )
        .unwrap()
        .layout;
        let id = KeyboardId(7);
        let mut keyboard = Keyboard::new(MenuKey::Character('z'));
        assert_eq!(keyboard.prefix(), HidKey::Z);

        let mut handoff = UiHandoff {
            app_layout: Some(layout),
            ..Default::default()
        };
        handoff.observe_keyboard(keyboard::KeyboardEvent::Enter(id));
        handoff.apply(&mut keyboard).unwrap();

        assert_eq!(keyboard.prefix(), HidKey::Y);
        assert_eq!(
            keyboard.handle(
                keyboard::KeyboardEvent::Key {
                    keyboard: id,
                    key: HidKey::F,
                    state: ButtonState::Pressed,
                },
                Instant::now(),
            ),
            vec![Effect::Forward {
                keyboard: id,
                key: HidKey::F,
                state: ButtonState::Pressed,
            }]
        );
    }
}
