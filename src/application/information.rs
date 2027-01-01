//! Backend-keyed information rows and panel visibility policy.
//!
//! The model is notification-driven: owners submit settled states and lifecycle
//! transitions submit `Ignore`. Device paths are display data and never affect
//! acknowledgement or visibility.

use super::{
    actions::{Action, ActionBinding, ActionMenu, Command, MenuItem, MenuTone},
    keyboard::{Keyboard, MenuPanel},
    shortcut::AppKey,
    ui_status::AudioStatus,
};
use crate::{
    device::{Device, UsbId},
    hardware::{
        DeviceFailure, ScalerMonitorState, SignalState, VideoMetadata, VideoMetadataState,
        VideoMetadataStatus,
    },
    hid_output_queue::ManagerState,
};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};
use wayland_video::{CaptureFormat, PlaybackFailure, PlaybackPath, PlaybackState, PlaybackStatus};

/// Discovered endpoints used to label the information rows.
#[derive(Default)]
pub(super) struct Information {
    pub capture: Option<Device>,
    pub capture_usb_speed_kbps: Option<u32>,
    pub metadata: Option<Device>,
    pub hid: Option<Device>,
}

/// Stable identity of one configured backend. The device node is not identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) enum Backend {
    VideoCapture,
    VideoMetadata,
    Hid,
    Audio,
    /// Kept last: this row may grow warning lines without moving another row.
    Scaler,
}

impl Backend {
    #[cfg(test)]
    pub(crate) const ALL: &'static [Self] = &[
        Self::VideoCapture,
        Self::VideoMetadata,
        Self::Hid,
        Self::Audio,
        Self::Scaler,
    ];

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::VideoCapture => "Video capture",
            Self::VideoMetadata => "Video metadata",
            Self::Hid => "HID controller",
            Self::Scaler => "Scaler",
            Self::Audio => "Audio",
        }
    }

    /// Fixed number of text lines allocated below the title. Empty slots are
    /// always rendered so rows never jump.
    pub(crate) const fn text_lines(self) -> usize {
        match self {
            // Capture, USB/Pipeline, and an always-present GPU detail slot.
            Self::VideoCapture => 3,
            Self::VideoMetadata | Self::Hid | Self::Audio => 1,
            // Two warning slots are reserved even while healthy. They also act
            // as the usual gap before the footer.
            Self::Scaler => 4,
        }
    }

    /// Number of trailing information slots kept visible on non-OK rows.
    pub(crate) const fn reserved_problem_slots(self) -> usize {
        match self {
            // Keep the GPU detail line visible while diagnostics use the rest.
            Self::VideoCapture => 1,
            Self::VideoMetadata | Self::Hid | Self::Audio | Self::Scaler => 0,
        }
    }
}

/// A settled presentation state. `Problem` keeps the shared failure names used
/// by every backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UiState {
    /// The owner is opening or starting and has not settled yet. Rendered red,
    /// but it does not open the panel.
    Connecting,
    Ok,
    Problem(DeviceFailure),
}

impl UiState {
    pub(crate) fn is_ok(self) -> bool {
        matches!(self, Self::Ok)
    }

    fn is_problem(self) -> bool {
        matches!(self, Self::Problem(_))
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Connecting => "CONN",
            Self::Ok => "OK",
            Self::Problem(DeviceFailure::NotConnected) => "N/C",
            Self::Problem(DeviceFailure::PermissionDenied) => "PERM",
            Self::Problem(DeviceFailure::Busy) => "BUSY",
            Self::Problem(DeviceFailure::Failed) => "FAIL",
        }
    }

    /// Automatic triggers are deliberately narrow for now. `Busy` and `Failed`
    /// appear when the panel is already visible or manually opened.
    fn auto_triggers(self) -> bool {
        matches!(
            self,
            Self::Problem(DeviceFailure::NotConnected | DeviceFailure::PermissionDenied)
        )
    }
}

impl From<DeviceFailure> for UiState {
    fn from(failure: DeviceFailure) -> Self {
        Self::Problem(failure)
    }
}

/// Owner update after lifecycle transitions have been filtered. `Ignore` keeps
/// the previous settled state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StatusUpdate {
    Settled(UiState),
    Ignore,
}

fn failure_or_default(failure: Option<DeviceFailure>) -> UiState {
    UiState::from(failure.unwrap_or(DeviceFailure::Failed))
}

/// Capture has no separate error notification; the playback snapshot is the
/// settled owner state. Start/stop transitions keep the previous line.
pub(crate) fn capture_update(playback: Option<&PlaybackStatus>) -> StatusUpdate {
    let Some(playback) = playback else {
        return StatusUpdate::Settled(UiState::Connecting);
    };
    if let Some(failure) = &playback.failure {
        return StatusUpdate::Settled(UiState::Problem(failure.into()));
    }
    match playback.state {
        PlaybackState::WaitingForFirstFrame | PlaybackState::Playing => {
            StatusUpdate::Settled(UiState::Ok)
        }
        PlaybackState::Starting => StatusUpdate::Settled(UiState::Connecting),
        PlaybackState::Stopping | PlaybackState::Stopped => StatusUpdate::Ignore,
    }
}

pub(crate) fn playback_reason(failure: &PlaybackFailure) -> String {
    failure.message().to_owned()
}

pub(crate) fn metadata_update(
    state: VideoMetadataState,
    last_failure: Option<DeviceFailure>,
) -> StatusUpdate {
    match state {
        VideoMetadataState::Ready => StatusUpdate::Settled(UiState::Ok),
        VideoMetadataState::Failed => StatusUpdate::Settled(failure_or_default(last_failure)),
        VideoMetadataState::Opening => StatusUpdate::Settled(UiState::Connecting),
        VideoMetadataState::Closed | VideoMetadataState::Stopped => StatusUpdate::Ignore,
    }
}

pub(crate) fn hid_update(state: ManagerState, last_failure: Option<DeviceFailure>) -> StatusUpdate {
    match state {
        ManagerState::Ready | ManagerState::WaitingForTarget => StatusUpdate::Settled(UiState::Ok),
        ManagerState::Failed => StatusUpdate::Settled(failure_or_default(last_failure)),
        ManagerState::Opening => StatusUpdate::Settled(UiState::Connecting),
        ManagerState::Closed
        | ManagerState::Closing
        | ManagerState::Rebooting
        | ManagerState::Stopping
        | ManagerState::Stopped => StatusUpdate::Ignore,
    }
}

pub(crate) fn scaler_update(
    state: ScalerMonitorState,
    last_failure: Option<DeviceFailure>,
) -> StatusUpdate {
    match state {
        ScalerMonitorState::Ready => StatusUpdate::Settled(UiState::Ok),
        ScalerMonitorState::Failed => StatusUpdate::Settled(failure_or_default(last_failure)),
        ScalerMonitorState::Opening => StatusUpdate::Settled(UiState::Connecting),
        ScalerMonitorState::Closed | ScalerMonitorState::Stopping | ScalerMonitorState::Stopped => {
            StatusUpdate::Ignore
        }
    }
}

pub(crate) fn audio_update(status: AudioStatus) -> StatusUpdate {
    match status {
        AudioStatus::Waiting | AudioStatus::Playing | AudioStatus::Paused => {
            StatusUpdate::Settled(UiState::Ok)
        }
        AudioStatus::Unavailable => StatusUpdate::Settled(UiState::Problem(DeviceFailure::Failed)),
    }
}

pub(crate) fn capture_info(
    playback: Option<&PlaybackStatus>,
    usb_speed_kbps: Option<u32>,
    preferred_usb_kbps: Option<u32>,
    compositor_gpu: Option<&str>,
) -> [Option<String>; 3] {
    let capture_available = playback.is_some_and(|status| {
        matches!(
            status.state,
            PlaybackState::WaitingForFirstFrame | PlaybackState::Playing
        ) && status.failure.is_none()
    });
    let mode = playback
        .filter(|_| capture_available)
        .and_then(capture_mode)
        .unwrap_or_else(|| "Unavailable".into());
    let path = playback
        .filter(|_| capture_available)
        .and_then(|status| status.path)
        .map_or("Unavailable", playback_path);
    let compositor_gpu = truncate_device_name(compositor_gpu.unwrap_or("unknown"));
    let detail = if capture_available {
        match playback.and_then(|status| status.path) {
            Some(PlaybackPath::Hardware) => playback
                .and_then(|status| status.hardware.as_ref())
                .map(hardware_info)
                .unwrap_or_else(|| format!("GPU: {compositor_gpu}")),
            Some(PlaybackPath::Direct) => {
                format!("Offload:DMA-BUF  GPU: {compositor_gpu}")
            }
            Some(PlaybackPath::Software) => {
                format!("Software:copy  GPU: {compositor_gpu}")
            }
            None => format!("GPU: {compositor_gpu}"),
        }
    } else {
        format!("GPU: {compositor_gpu}")
    };
    [
        Some(format!("Capture: {mode}")),
        Some(format!(
            "USB: {}  Pipeline: {path}",
            usb_speed_label(usb_speed_kbps, preferred_usb_kbps)
        )),
        Some(detail),
    ]
}

fn hardware_info(hardware: &wayland_video::HardwarePlayback) -> String {
    let name = hardware
        .label
        .as_deref()
        .map(str::to_owned)
        .unwrap_or_else(|| hardware.device.display().to_string());
    format!(
        "{}:{}  Device: {}",
        hardware.backend.label(),
        hardware.output.ui_label(),
        truncate_device_name(&name),
    )
}

fn truncate_device_name(name: &str) -> String {
    if name.chars().count() <= DEVICE_NAME_CHARS {
        return name.to_owned();
    }
    let mut truncated: String = name.chars().take(DEVICE_NAME_CHARS - 1).collect();
    truncated.push('…');
    truncated
}

/// Adds the expected link generation when the current link is slower than the
/// device's preferred rate.
fn usb_speed_label(speed_kbps: Option<u32>, preferred_kbps: Option<u32>) -> String {
    let speed = usb_speed(speed_kbps);
    match (speed_kbps.filter(|speed| *speed > 0), preferred_kbps) {
        (Some(speed_kbps), Some(preferred)) if speed_kbps < preferred => {
            let expected = if preferred >= 5_000_000 {
                "USB 3"
            } else {
                "USB 2"
            };
            format!("{speed} (expects {expected})")
        }
        _ => speed,
    }
}

/// Shared advisory text for a link below the device's preferred rate.
pub(crate) fn usb_note(speed_kbps: Option<u32>, preferred_kbps: Option<u32>) -> Option<String> {
    let speed = speed_kbps.filter(|speed| *speed > 0)?;
    let preferred = preferred_kbps.filter(|preferred| *preferred > 0)?;
    if speed >= preferred {
        return None;
    }
    let connection = if preferred >= 5_000_000 {
        "USB 3"
    } else {
        "USB 2"
    };
    Some(format!(
        "This device works best through {connection}. Preferred link: {} Mbit/s; detected: {} Mbit/s. Video formats or frame rates may be limited.",
        f64::from(preferred) / 1000.0,
        f64::from(speed) / 1000.0
    ))
}

pub(crate) fn metadata_info(status: &VideoMetadataStatus) -> [Option<String>; 2] {
    if status.state != VideoMetadataState::Ready {
        return [None, None];
    }
    let Some(reading) = &status.latest else {
        return [None, None];
    };
    let timing = metadata_timing(reading);
    let text = match reading.signal {
        SignalState::Present => timing.unwrap_or_else(|| "Unknown timing".into()),
        SignalState::Absent => "No signal".into(),
        SignalState::Unsupported => timing.map_or_else(
            || "Signal detection unsupported".into(),
            |timing| format!("{timing} (signal unsupported)"),
        ),
    };
    [Some(text), None]
}

fn metadata_timing(reading: &VideoMetadata) -> Option<String> {
    let mut parts = Vec::new();
    if reading.width != 0 && reading.height != 0 {
        parts.push(format!("{}x{}", reading.width, reading.height));
    }
    if reading.fps.is_finite() && reading.fps > 0.0 {
        parts.push(format!("{:.2} Hz", reading.fps));
    }
    if reading.pixel_clock_mhz.is_finite() && reading.pixel_clock_mhz > 0.0 {
        parts.push(format!("{:.2} MHz", reading.pixel_clock_mhz));
    }
    (!parts.is_empty()).then(|| parts.join(", "))
}

pub(crate) fn audio_info(status: Option<AudioStatus>) -> [Option<String>; 2] {
    [status.map(|status| audio_state_label(status).into()), None]
}

pub(crate) fn hid_info(state: ManagerState) -> [Option<String>; 2] {
    let target = match state {
        ManagerState::Ready => Some("Target enumerated".into()),
        ManagerState::WaitingForTarget => Some("Waiting for target".into()),
        _ => None,
    };
    [target, None]
}

fn usb_speed(speed_kbps: Option<u32>) -> String {
    match speed_kbps.filter(|speed| *speed > 0) {
        Some(speed) if speed >= 1_000_000 => format!("{} Gbit/s", f64::from(speed) / 1_000_000.0),
        Some(speed) => format!("{} Mbit/s", f64::from(speed) / 1000.0),
        None => "Unknown".into(),
    }
}

fn capture_mode(status: &PlaybackStatus) -> Option<String> {
    let (width, height) = status.capture_dimensions?;
    let (numerator, denominator) = status.capture_frame_rate?;
    if numerator <= 0 || denominator <= 0 {
        return None;
    }
    let rate = if denominator == 1 {
        numerator.to_string()
    } else {
        format!("{numerator}/{denominator}")
    };
    let format = match status.capture_format? {
        CaptureFormat::Nv12 => "NV12",
        CaptureFormat::Yuyv => "YUYV",
        CaptureFormat::Mjpeg => "MJPEG",
    };
    Some(format!("{width}x{height}, {rate} fps, {format}"))
}

fn playback_path(path: PlaybackPath) -> &'static str {
    match path {
        PlaybackPath::Direct => "Offload",
        PlaybackPath::Hardware => "Hardware",
        PlaybackPath::Software => "Software",
    }
}

fn audio_state_label(status: AudioStatus) -> &'static str {
    match status {
        AudioStatus::Playing => "Playing",
        AudioStatus::Waiting => "Waiting for buffers",
        AudioStatus::Paused => "Paused",
        AudioStatus::Unavailable => "Unavailable",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DeviceIdentity {
    /// Endpoint path. Audio sources have no device node and leave this empty.
    pub(crate) path: Option<PathBuf>,
    pub(crate) usb_id: Option<UsbId>,
    /// Backend-provided model name, then discovery name fallback.
    pub(crate) name: Option<String>,
}

impl DeviceIdentity {
    pub(crate) fn from_device(device: &Device, name: Option<String>) -> Self {
        Self {
            path: Some(device.devnode.clone()),
            usb_id: device.usb_id(),
            name: name.or_else(|| device.name.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StatusLine {
    pub(crate) backend: Backend,
    /// Current owner-selected identity, for display only.
    pub(crate) device: Option<DeviceIdentity>,
    pub(crate) state: UiState,
    /// Last note-worthy problem, retained through connecting transitions.
    problem: Option<UiState>,
    /// Whole-title-line color.
    pub(crate) tone: MenuTone,
    /// Normal-case information, one string per fixed text slot.
    pub(crate) info: Vec<Option<String>>,
    /// Short owner-provided failure diagnostic, shown under the row.
    pub(crate) detail: Option<String>,
    /// Latest discovery result. `None` until discovery has reported presence.
    presence: Option<bool>,
}

impl StatusLine {
    pub(crate) fn label(&self) -> &'static str {
        self.backend.label()
    }
}

/// One status line per configured backend plus the panel visibility policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DeviceStatus {
    lines: BTreeMap<Backend, StatusLine>,
    acknowledged: BTreeSet<Backend>,
    visible: bool,
    manual_pinned: bool,
    /// Shared USB-link advisory shown below the rows while relevant.
    usb_note: Option<String>,
}

impl DeviceStatus {
    pub(crate) fn new(backends: impl IntoIterator<Item = Backend>) -> Self {
        let mut status = Self::default();
        for backend in backends {
            status.track(backend);
        }
        status
    }

    /// Adds a line without changing visibility. Existing lines are preserved.
    pub(crate) fn track(&mut self, backend: Backend) {
        self.lines.entry(backend).or_insert(StatusLine {
            backend,
            device: None,
            state: UiState::Ok,
            problem: None,
            tone: MenuTone::Good,
            info: Vec::new(),
            detail: None,
            presence: None,
        });
    }

    pub(crate) fn lines(&self) -> impl Iterator<Item = &StatusLine> {
        self.lines.values()
    }

    #[cfg(test)]
    pub(crate) fn line(&self, backend: Backend) -> Option<&StatusLine> {
        self.lines.get(&backend)
    }

    pub(crate) fn is_visible(&self) -> bool {
        self.visible
    }

    #[cfg(test)]
    pub(crate) fn is_manual_pinned(&self) -> bool {
        self.manual_pinned
    }

    /// Updates display data only. A path/name change never opens, closes, or
    /// re-acknowledges the panel.
    pub(crate) fn set_device(&mut self, backend: Backend, device: Option<DeviceIdentity>) {
        if let Some(line) = self.lines.get_mut(&backend) {
            line.device = device;
        }
    }

    pub(crate) fn set_usb_note(&mut self, note: Option<String>) {
        self.usb_note = note;
    }

    /// Sets the normal-case text slots. Problem rows render `detail` instead,
    /// but the slots stay allocated.
    pub(crate) fn set_info(
        &mut self,
        backend: Backend,
        info: impl IntoIterator<Item = Option<String>>,
    ) {
        if let Some(line) = self.lines.get_mut(&backend) {
            line.info = info.into_iter().collect();
        }
    }

    /// Applies a warning tone only while the row is otherwise OK. Problem rows
    /// stay red.
    pub(crate) fn set_tone(&mut self, backend: Backend, tone: MenuTone) {
        if let Some(line) = self.lines.get_mut(&backend)
            && line.state.is_ok()
        {
            line.tone = tone;
        }
    }

    /// Applies one settled owner update. Untracked backends are ignored, and an
    /// owner update cannot override discovery-reported absence.
    pub(crate) fn update(&mut self, backend: Backend, update: StatusUpdate) {
        self.update_with_reason(backend, update, None);
    }

    /// Like `update`, optionally retaining the owner's diagnostic for display.
    pub(crate) fn update_with_reason(
        &mut self,
        backend: Backend,
        update: StatusUpdate,
        reason: Option<String>,
    ) {
        let StatusUpdate::Settled(state) = update else {
            return;
        };
        let Some(line) = self.lines.get(&backend) else {
            return;
        };
        if line.presence == Some(false) {
            return;
        }
        self.settle(backend, state);
        if let Some(line) = self.lines.get_mut(&backend)
            && state.is_problem()
        {
            line.detail = display_reason(state, reason);
        }
    }

    /// Applies a discovery presence result. Absence becomes `NotConnected`
    /// regardless of the latest I/O error; presence waits for the owner to
    /// settle instead of assuming success.
    pub(crate) fn set_presence(&mut self, backend: Backend, present: bool) {
        let Some(line) = self.lines.get_mut(&backend) else {
            return;
        };
        if line.presence == Some(present) {
            return;
        }
        line.presence = Some(present);
        if !present {
            self.settle(backend, UiState::Problem(DeviceFailure::NotConnected));
        }
    }

    fn settle(&mut self, backend: Backend, state: UiState) {
        let Some(line) = self.lines.get_mut(&backend) else {
            return;
        };
        line.state = state;
        match state {
            // Keep the last diagnostic visible while an owner reconnects.
            UiState::Connecting => {}
            UiState::Ok => {
                line.problem = None;
                line.detail = None;
            }
            UiState::Problem(_) => {
                line.problem = Some(state);
                line.detail = None;
            }
        }
        line.tone = match state {
            UiState::Ok => MenuTone::Good,
            UiState::Connecting | UiState::Problem(_) => MenuTone::Unavailable,
        };

        if state.is_ok() {
            self.acknowledged.remove(&backend);
            if !self.manual_pinned && self.all_ok() {
                self.visible = false;
            }
        } else if !self.visible && state.auto_triggers() && !self.acknowledged.contains(&backend) {
            self.visible = true;
        }
    }

    pub(crate) fn all_ok(&self) -> bool {
        self.lines.values().all(|line| line.state.is_ok())
    }

    pub(crate) fn problems(&self) -> impl Iterator<Item = &StatusLine> {
        self.lines.values().filter(|line| line.state.is_problem())
    }

    /// Manual opening pins the panel until it is dismissed. It still rebuilds
    /// from current lines while visible.
    pub(crate) fn open_manual(&mut self) {
        self.manual_pinned = true;
        self.visible = true;
    }

    /// Closing acknowledges every currently problematic backend, so a retry
    /// loop that never reaches `Ok` does not immediately reopen the panel.
    pub(crate) fn dismiss(&mut self) {
        self.visible = false;
        self.manual_pinned = false;
        let problems: Vec<_> = self.problems().map(|line| line.backend).collect();
        self.acknowledged.extend(problems);
    }
}

/// Persistent text panel backed by the information model. The keyboard owns
/// menu identity and dismissal; this adapter only mirrors visibility.
pub(super) struct Panel {
    menu: MenuPanel,
    shown: bool,
}

impl Panel {
    pub(super) fn new() -> Self {
        Self {
            menu: MenuPanel::new(information_menu()),
            shown: false,
        }
    }

    /// Shows or hides the panel from model visibility. A menu replacement or
    /// Escape closes the keyboard menu, which dismisses the model here.
    pub(super) fn sync(&mut self, status: &mut DeviceStatus, keyboard: &mut Keyboard) {
        if !status.is_visible() {
            if self.shown {
                if self.menu.is_visible(keyboard.menu().as_ref()) {
                    keyboard.hide_menu(&self.menu.definition);
                }
                self.shown = false;
            }
            return;
        }
        if self.shown && !self.menu.is_visible(keyboard.menu().as_ref()) {
            status.dismiss();
            self.shown = false;
            return;
        }
        if !self.shown {
            self.menu.request();
            self.shown = true;
        }
        self.menu.show_requested(keyboard);
    }

    /// Replaces only the rendered copy's body, keeping the keyboard's stable
    /// panel identity for dismissal and replacement checks.
    pub(super) fn present(&self, menu: Arc<ActionMenu>, status: &DeviceStatus) -> Arc<ActionMenu> {
        if !self.menu.is_visible(Some(&menu)) {
            return menu;
        }
        let mut menu = menu;
        let definition = Arc::make_mut(&mut menu);
        definition.body.clear();
        definition.items = menu_items(status);
        menu
    }
}

pub(super) const TEXT_WIDTH: usize = 120;
const DEVICE_NAME_CHARS: usize = 40;
const PANEL_FOOTER: &str = "H to open permissions help   Esc or Menu to close.";
const NOTES_HEADING: &str = "Notes:";
const NOTE_LINES: usize = 4;
const NOTE_WIDTH: usize = 56;
pub(super) const PERMISSIONS_URL: &str =
    "https://github.com/dionorgua/waykvmviewer/blob/main/docs/PERMISSIONS.md";
const PERMISSION_NOTE: &str =
    "Permission denied: see docs/PERMISSIONS.md for permission setup, then reconnect.";
const NOT_CONNECTED_NOTE: &str = "Device not found: check the cable and USB port, then reconnect.";
const BUSY_NOTE: &str = "Device is busy: close the other application using it.";

fn permission_denied(status: &DeviceStatus) -> bool {
    status
        .lines()
        .any(|line| line.problem == Some(UiState::Problem(DeviceFailure::PermissionDenied)))
}

fn permission_guide_item() -> MenuItem {
    MenuItem::Action(ActionBinding::new(
        AppKey::H,
        "Open permissions help",
        Action::Command(Command::OpenPermissionsGuide),
    ))
}

fn information_menu() -> ActionMenu {
    ActionMenu {
        title: "Information".into(),
        body: String::new(),
        items: vec![permission_guide_item()],
    }
}

fn menu_items(status: &DeviceStatus) -> Vec<MenuItem> {
    let mut items = Vec::new();
    let mut scaler_present = false;
    for line in status.lines() {
        scaler_present |= line.backend == Backend::Scaler;
        items.push(MenuItem::TonedText {
            text: title_line(line),
            tone: line.tone,
        });
        for text in text_lines(line) {
            items.push(MenuItem::TonedText {
                text: if text.is_empty() {
                    String::new()
                } else {
                    format!("     {text}")
                },
                tone: MenuTone::Text,
            });
        }
    }
    let notes = notes_for(status);
    if notes.is_empty() {
        if !scaler_present {
            // The scaler's reserved blank slots normally separate the footer.
            items.push(MenuItem::Text(String::new()));
        }
    } else {
        // Notes replace the reserved bottom spacing so they sit directly above
        // the footer with one blank line on each side.
        while matches!(
            items.last(),
            Some(MenuItem::TonedText { text, .. } | MenuItem::Text(text)) if text.is_empty()
        ) {
            items.pop();
        }
        items.push(MenuItem::Text(String::new()));
        items.push(MenuItem::Text(NOTES_HEADING.into()));
        for note in notes {
            for line in wrapped_lines(note, NOTE_LINES, NOTE_WIDTH) {
                items.push(MenuItem::TonedText {
                    text: format!("     {line}"),
                    tone: MenuTone::Text,
                });
            }
        }
        items.push(MenuItem::Text(String::new()));
    }
    items.push(MenuItem::Text(PANEL_FOOTER.into()));
    items
}

fn notes_for(status: &DeviceStatus) -> Vec<&str> {
    let mut notes = Vec::new();
    let has = |state| status.lines().any(|line| line.problem == Some(state));
    if permission_denied(status) {
        notes.push(PERMISSION_NOTE);
    }
    if has(UiState::Problem(DeviceFailure::NotConnected)) {
        notes.push(NOT_CONNECTED_NOTE);
    }
    if has(UiState::Problem(DeviceFailure::Busy)) {
        notes.push(BUSY_NOTE);
    }
    if let Some(note) = status.usb_note.as_deref() {
        notes.push(note);
    }
    notes
}

fn title_line(line: &StatusLine) -> String {
    let mut title = format!("{:<4} {:<15}", line.state.label(), line.label());
    if let Some(device) = &line.device {
        if let Some(name) = &device.name {
            title.push_str("  ");
            title.push_str(name);
        }
        if let Some(path) = &device.path {
            title.push_str("  ");
            title.push_str(&path.display().to_string());
        }
        if let Some(usb_id) = device.usb_id {
            title.push_str(&format!(
                " ({:04x}:{:04x})",
                usb_id.vendor_id, usb_id.product_id
            ));
        }
    }
    sanitize_title(title.trim_end())
}

/// Keeps a completed title on one printable line within the panel width.
fn sanitize_title(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(TEXT_WIDTH)
        .collect()
}

fn text_lines(line: &StatusLine) -> Vec<String> {
    let slots = line.backend.text_lines();
    if line.state.is_ok() {
        return (0..slots)
            .map(|index| line.info.get(index).cloned().flatten().unwrap_or_default())
            .collect();
    }
    let reserved = line.backend.reserved_problem_slots();
    let diagnostic_slots = slots - reserved;
    let mut lines = if line.state == UiState::Problem(DeviceFailure::NotConnected) {
        vec![String::new(); diagnostic_slots]
    } else {
        line.detail.as_deref().map_or_else(
            || vec![String::new(); diagnostic_slots],
            |detail| wrap_text(detail, diagnostic_slots),
        )
    };
    for index in diagnostic_slots..slots {
        lines.push(line.info.get(index).cloned().flatten().unwrap_or_default());
    }
    lines
}

/// Splits backend text into a fixed number of lines, bounding every line to
/// `TEXT_WIDTH`. Text that no longer fits in the allocated slots is dropped;
/// the panel cannot display it without growing past its layout.
fn wrap_text(text: &str, slots: usize) -> Vec<String> {
    let mut lines = wrapped_lines(text, slots, TEXT_WIDTH);
    lines.resize(slots, String::new());
    lines
}

/// Wraps text into at most `max_lines` printable lines without trailing
/// padding.
pub(super) fn wrapped_lines(text: &str, max_lines: usize, width: usize) -> Vec<String> {
    debug_assert!(max_lines > 0 && width > 0);
    let normalized: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let mut words = Vec::new();
    for word in normalized.split_whitespace() {
        let chars: Vec<char> = word.chars().collect();
        for chunk in chars.chunks(width) {
            words.push(chunk.iter().collect::<String>());
        }
    }
    if words.is_empty() {
        return Vec::new();
    }

    let mut lines = Vec::with_capacity(max_lines);
    let mut current = String::new();
    for word in words {
        let added = word.chars().count() + usize::from(!current.is_empty());
        if !current.is_empty() && current.chars().count() + added > width {
            lines.push(std::mem::take(&mut current));
            if lines.len() == max_lines {
                return lines;
            }
        }
        if !current.is_empty() {
            current.push(' ');
        }
        current.push_str(&word);
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

/// Keeps the backend-provided text for problems. `Ok` and discovery-reported
/// absence have no owner reason to show.
fn display_reason(state: UiState, reason: Option<String>) -> Option<String> {
    match state {
        UiState::Connecting | UiState::Ok | UiState::Problem(DeviceFailure::NotConnected) => None,
        _ => reason,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Backend, DeviceIdentity, DeviceStatus, MenuItem, MenuTone, NOTE_WIDTH, PANEL_FOOTER,
        PERMISSION_NOTE, PERMISSIONS_URL, Panel, StatusUpdate, TEXT_WIDTH, UiState, audio_info,
        audio_update, capture_info, capture_update, display_reason, hid_update, metadata_info,
        metadata_update, playback_reason, scaler_update, usb_note, wrap_text,
    };
    use crate::{
        application::{
            actions::{Action, ActionMenu, Binding, Command},
            keyboard::{Effect, Keyboard, KeyboardEvent, KeyboardId},
            shortcut::AppKey,
        },
        device::UsbId,
        hardware::{
            DeviceFailure, ScalerMonitorState, SignalState, VideoMetadata, VideoMetadataState,
            VideoMetadataStatus,
        },
        hid_input::ButtonState,
        hid_key::HidKey,
        hid_output_queue::ManagerState,
    };
    use std::{io, path::PathBuf, sync::Arc, time::Instant};
    use wayland_video::{
        CaptureFormat, FrameState, HardwareBackend, HardwareOutput, HardwarePlayback,
        PlaybackFailure, PlaybackPath, PlaybackState, PlaybackStatus,
    };

    const CAPTURE: Backend = Backend::VideoCapture;
    const METADATA: Backend = Backend::VideoMetadata;
    const HID: Backend = Backend::Hid;
    const SCALER: Backend = Backend::Scaler;
    const AUDIO: Backend = Backend::Audio;

    fn status() -> DeviceStatus {
        DeviceStatus::new(Backend::ALL.iter().copied())
    }

    fn identity(path: &str) -> DeviceIdentity {
        DeviceIdentity {
            path: Some(PathBuf::from(path)),
            usb_id: None,
            name: None,
        }
    }

    fn settled(failure: DeviceFailure) -> StatusUpdate {
        StatusUpdate::Settled(UiState::from(failure))
    }

    fn ok() -> StatusUpdate {
        StatusUpdate::Settled(UiState::Ok)
    }

    fn connecting() -> StatusUpdate {
        StatusUpdate::Settled(UiState::Connecting)
    }

    #[test]
    fn configured_lines_start_ok_and_hidden() {
        let status = status();
        assert!(status.all_ok());
        assert!(!status.is_visible());
        assert!(!status.is_manual_pinned());
        assert_eq!(status.lines().count(), Backend::ALL.len());
        for line in status.lines() {
            assert_eq!(line.state, UiState::Ok);
            assert_eq!(line.device, None);
        }
    }

    #[test]
    fn permission_and_missing_trigger_but_busy_and_failed_do_not() {
        let mut status = status();
        status.update(HID, settled(DeviceFailure::Busy));
        status.update(SCALER, settled(DeviceFailure::Failed));
        assert!(!status.is_visible());
        assert_eq!(status.problems().count(), 2);

        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        assert!(status.is_visible());
        assert_eq!(status.problems().count(), 3);

        status.update(CAPTURE, settled(DeviceFailure::NotConnected));
        assert!(status.is_visible());
    }

    #[test]
    fn dismissed_retry_cycle_does_not_reopen_until_ok_clears_acknowledgement() {
        let mut status = status();
        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        assert!(status.is_visible());
        status.dismiss();
        assert!(!status.is_visible());

        status.update(METADATA, StatusUpdate::Ignore);
        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        assert!(!status.is_visible());

        status.update(METADATA, ok());
        assert!(!status.is_visible());
        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        assert!(status.is_visible());
    }

    #[test]
    fn a_new_problem_backend_reopens_a_dismissed_panel() {
        let mut status = status();
        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        status.dismiss();
        assert!(!status.is_visible());

        status.update(SCALER, settled(DeviceFailure::NotConnected));
        assert!(status.is_visible());
    }

    #[test]
    fn recovering_all_lines_hides_only_an_unpinned_panel() {
        let mut status = status();
        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        assert!(status.is_visible());
        status.update(METADATA, ok());
        assert!(!status.is_visible());

        status.open_manual();
        assert!(status.is_visible());
        assert!(status.is_manual_pinned());
        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        status.update(METADATA, ok());
        assert!(status.is_visible());

        status.dismiss();
        assert!(!status.is_visible());
        assert!(!status.is_manual_pinned());
    }

    #[test]
    fn path_changes_never_open_close_or_reopen() {
        let mut status = status();
        status.set_device(METADATA, Some(identity("/dev/hidraw0")));
        assert!(!status.is_visible());

        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        assert!(status.is_visible());
        status.dismiss();
        status.set_device(METADATA, Some(identity("/dev/hidraw1")));
        assert!(!status.is_visible());
        status.update(METADATA, settled(DeviceFailure::NotConnected));
        assert!(!status.is_visible());

        status.set_device(HID, Some(identity("/dev/ttyACM0")));
        assert!(!status.is_visible());
    }

    #[test]
    fn ignored_updates_keep_the_previous_settled_state() {
        let mut status = status();
        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        status.dismiss();
        status.update(METADATA, StatusUpdate::Ignore);
        assert_eq!(
            status.line(METADATA).map(|line| line.state),
            Some(UiState::from(DeviceFailure::PermissionDenied))
        );
        assert!(!status.is_visible());
    }

    #[test]
    fn discovery_absence_overrides_owner_io_failures() {
        let mut status = status();
        status.update(METADATA, settled(DeviceFailure::Failed));
        assert_eq!(
            status.line(METADATA).map(|line| line.state),
            Some(UiState::from(DeviceFailure::Failed))
        );

        status.set_presence(METADATA, false);
        assert_eq!(
            status.line(METADATA).map(|line| line.state),
            Some(UiState::from(DeviceFailure::NotConnected))
        );
        assert!(status.is_visible());

        status.dismiss();
        status.update(METADATA, settled(DeviceFailure::Failed));
        assert_eq!(
            status.line(METADATA).map(|line| line.state),
            Some(UiState::from(DeviceFailure::NotConnected))
        );
        assert!(!status.is_visible());

        status.set_presence(METADATA, true);
        assert_eq!(
            status.line(METADATA).map(|line| line.state),
            Some(UiState::from(DeviceFailure::NotConnected))
        );
        status.update(METADATA, ok());
        assert_eq!(
            status.line(METADATA).map(|line| line.state),
            Some(UiState::Ok)
        );
        assert!(!status.is_visible());
    }

    #[test]
    fn acknowledged_backend_does_not_reopen_for_a_different_problem() {
        let mut status = status();
        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        status.dismiss();

        status.update(METADATA, settled(DeviceFailure::NotConnected));
        assert!(!status.is_visible());

        status.update(METADATA, ok());
        status.update(METADATA, settled(DeviceFailure::NotConnected));
        assert!(status.is_visible());
    }

    #[test]
    fn manual_panel_shows_busy_and_failed_and_keeps_lines_ordered() {
        let mut status = status();
        status.open_manual();
        status.update(AUDIO, settled(DeviceFailure::Failed));
        status.update(HID, settled(DeviceFailure::Busy));
        assert!(status.is_visible());
        assert_eq!(
            status.lines().map(|line| line.backend).collect::<Vec<_>>(),
            Backend::ALL.to_vec()
        );
    }

    #[test]
    fn dismiss_acknowledges_all_current_problems() {
        let mut status = status();
        status.open_manual();
        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        status.update(SCALER, settled(DeviceFailure::Busy));
        status.dismiss();

        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        assert!(!status.is_visible());
        status.update(SCALER, settled(DeviceFailure::NotConnected));
        assert!(!status.is_visible());

        status.update(HID, settled(DeviceFailure::PermissionDenied));
        assert!(status.is_visible());
    }

    #[test]
    fn untracked_backends_are_ignored() {
        let mut status = DeviceStatus::new([HID]);
        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        status.set_device(METADATA, Some(identity("/dev/hidraw0")));
        assert!(!status.is_visible());
        assert!(status.line(METADATA).is_none());
        assert_eq!(status.lines().count(), 1);
    }

    fn playback(state: PlaybackState) -> PlaybackStatus {
        PlaybackStatus {
            state,
            frames: FrameState::Awaiting,
            fps_hundredths: None,
            capture_dimensions: None,
            capture_format: None,
            capture_frame_rate: None,
            path: None,
            hardware: None,
            attempt_failures: Vec::new(),
            failure: None,
        }
    }

    #[test]
    fn capture_snapshot_maps_failures_and_lifecycle_states() {
        assert_eq!(capture_update(None), connecting());
        assert_eq!(
            capture_update(Some(&playback(PlaybackState::Starting))),
            connecting()
        );
        for state in [PlaybackState::Stopping, PlaybackState::Stopped] {
            assert_eq!(
                capture_update(Some(&playback(state))),
                StatusUpdate::Ignore,
                "{state:?}"
            );
        }
        for state in [PlaybackState::WaitingForFirstFrame, PlaybackState::Playing] {
            assert_eq!(capture_update(Some(&playback(state))), ok(), "{state:?}");
        }

        let mut failed = playback(PlaybackState::Stopped);
        failed.failure = Some(PlaybackFailure::Startup {
            kind: io::ErrorKind::PermissionDenied,
            message: "denied".into(),
        });
        assert_eq!(
            capture_update(Some(&failed)),
            settled(DeviceFailure::PermissionDenied)
        );

        failed.failure = Some(PlaybackFailure::Disconnected("removed".into()));
        assert_eq!(
            capture_update(Some(&failed)),
            settled(DeviceFailure::Failed)
        );
    }

    #[test]
    fn capture_info_marks_a_slower_than_preferred_usb_link() {
        let playing = playback(PlaybackState::Playing);
        assert_eq!(
            capture_info(Some(&playing), Some(480_000), Some(5_000_000), None)[1].as_deref(),
            Some("USB: 480 Mbit/s (expects USB 3)  Pipeline: Unavailable")
        );
        assert_eq!(
            capture_info(Some(&playing), Some(12_000), Some(480_000), None)[1].as_deref(),
            Some("USB: 12 Mbit/s (expects USB 2)  Pipeline: Unavailable")
        );
        assert_eq!(
            capture_info(
                Some(&playing),
                Some(5_000_000),
                Some(5_000_000),
                Some("NVIDIA T1000 8GB")
            )[1]
            .as_deref(),
            Some("USB: 5 Gbit/s  Pipeline: Unavailable")
        );
        assert_eq!(
            capture_info(Some(&playing), None, Some(5_000_000), None)[1].as_deref(),
            Some("USB: Unknown  Pipeline: Unavailable")
        );
        assert_eq!(
            capture_info(Some(&playing), Some(5_000_000), Some(5_000_000), None)[2].as_deref(),
            Some("GPU: unknown")
        );
    }

    #[test]
    fn capture_info_renders_hardware_backend_output_and_truncated_gpu_name() {
        let mut playing = playback(PlaybackState::Playing);
        playing.capture_dimensions = Some((1920, 1080));
        playing.capture_frame_rate = Some((60, 1));
        playing.capture_format = Some(CaptureFormat::Nv12);
        playing.path = Some(PlaybackPath::Hardware);
        playing.hardware = Some(HardwarePlayback {
            device: "/dev/dri/renderD128".into(),
            label: Some("Intel Corporation Alder Lake-S GT1 [UHD Graphics 770]".into()),
            backend: HardwareBackend::VaApi,
            output: HardwareOutput::SystemBgra,
        });
        let info = capture_info(
            Some(&playing),
            Some(5_000_000),
            Some(5_000_000),
            Some("NVIDIA T1000 8GB"),
        );
        assert_eq!(
            info[1].as_deref(),
            Some("USB: 5 Gbit/s  Pipeline: Hardware")
        );
        assert_eq!(
            info[2].as_deref(),
            Some("VA-API:copy  Device: Intel Corporation Alder Lake-S GT1 [UHD…")
        );

        playing.hardware.as_mut().unwrap().output = HardwareOutput::Dmabuf;
        playing.hardware.as_mut().unwrap().label = Some("NVIDIA T1000 8GB".into());
        assert_eq!(
            capture_info(
                Some(&playing),
                Some(5_000_000),
                Some(5_000_000),
                Some("NVIDIA T1000 8GB")
            )[2]
            .as_deref(),
            Some("VA-API:DMA-BUF  Device: NVIDIA T1000 8GB")
        );

        playing.hardware.as_mut().unwrap().label = None;
        assert_eq!(
            capture_info(
                Some(&playing),
                Some(5_000_000),
                Some(5_000_000),
                Some("NVIDIA T1000 8GB")
            )[2]
            .as_deref(),
            Some("VA-API:DMA-BUF  Device: /dev/dri/renderD128")
        );

        for (path, expected) in [
            (
                PlaybackPath::Direct,
                "Offload:DMA-BUF  GPU: NVIDIA T1000 8GB",
            ),
            (
                PlaybackPath::Software,
                "Software:copy  GPU: NVIDIA T1000 8GB",
            ),
        ] {
            playing.path = Some(path);
            playing.hardware = None;
            assert_eq!(
                capture_info(
                    Some(&playing),
                    Some(5_000_000),
                    Some(5_000_000),
                    Some("NVIDIA T1000 8GB")
                )[2]
                .as_deref(),
                Some(expected)
            );
        }
        playing.path = Some(PlaybackPath::Software);
        assert_eq!(
            capture_info(Some(&playing), Some(5_000_000), Some(5_000_000), None)[2].as_deref(),
            Some("Software:copy  GPU: unknown")
        );
    }

    #[test]
    fn panel_renders_hardware_detail_on_fixed_fourth_video_line() {
        let mut status = panel_status();
        status.set_device(
            CAPTURE,
            Some(named_identity("/dev/video6", 0x345f, 0x2132, "MS2130S")),
        );
        let mut playing = playback(PlaybackState::Playing);
        playing.capture_dimensions = Some((1920, 1080));
        playing.capture_frame_rate = Some((60, 1));
        playing.capture_format = Some(CaptureFormat::Nv12);
        playing.path = Some(PlaybackPath::Hardware);
        playing.hardware = Some(HardwarePlayback {
            device: "/dev/dri/renderD128".into(),
            label: Some("Intel Corporation Alder Lake-S GT1 [UHD Graphics 770]".into()),
            backend: HardwareBackend::VaApi,
            output: HardwareOutput::SystemBgra,
        });
        status.update(CAPTURE, ok());
        status.set_info(
            CAPTURE,
            capture_info(
                Some(&playing),
                Some(5_000_000),
                Some(5_000_000),
                Some("NVIDIA T1000 8GB"),
            ),
        );
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        let body = panel_body(&menu);
        let lines: Vec<_> = body.lines().collect();
        assert_eq!(lines[1], "     Capture: 1920x1080, 60 fps, NV12");
        assert_eq!(lines[2], "     USB: 5 Gbit/s  Pipeline: Hardware");
        assert_eq!(
            lines[3],
            "     VA-API:copy  Device: Intel Corporation Alder Lake-S GT1 [UHD…"
        );
        assert!(lines[4].contains("Video metadata"));
    }

    #[test]
    fn metadata_hid_and_scaler_map_ready_failed_and_lifecycle() {
        assert_eq!(metadata_update(VideoMetadataState::Ready, None), ok());
        assert_eq!(
            metadata_update(VideoMetadataState::Failed, None),
            settled(DeviceFailure::Failed)
        );
        assert_eq!(
            metadata_update(
                VideoMetadataState::Failed,
                Some(DeviceFailure::PermissionDenied)
            ),
            settled(DeviceFailure::PermissionDenied)
        );
        assert_eq!(
            metadata_update(VideoMetadataState::Opening, None),
            connecting()
        );
        for state in [VideoMetadataState::Closed, VideoMetadataState::Stopped] {
            assert_eq!(metadata_update(state, None), StatusUpdate::Ignore);
        }

        for state in [ManagerState::Ready, ManagerState::WaitingForTarget] {
            assert_eq!(hid_update(state, None), ok(), "{state:?}");
        }
        assert_eq!(
            hid_update(ManagerState::Failed, Some(DeviceFailure::PermissionDenied)),
            settled(DeviceFailure::PermissionDenied)
        );
        assert_eq!(
            hid_update(ManagerState::Failed, None),
            settled(DeviceFailure::Failed)
        );
        assert_eq!(hid_update(ManagerState::Opening, None), connecting());
        for state in [
            ManagerState::Closed,
            ManagerState::Closing,
            ManagerState::Rebooting,
            ManagerState::Stopping,
            ManagerState::Stopped,
        ] {
            assert_eq!(hid_update(state, None), StatusUpdate::Ignore, "{state:?}");
        }

        assert_eq!(scaler_update(ScalerMonitorState::Ready, None), ok());
        assert_eq!(
            scaler_update(
                ScalerMonitorState::Failed,
                Some(DeviceFailure::PermissionDenied)
            ),
            settled(DeviceFailure::PermissionDenied)
        );
        assert_eq!(
            scaler_update(ScalerMonitorState::Failed, None),
            settled(DeviceFailure::Failed)
        );
        assert_eq!(
            scaler_update(ScalerMonitorState::Opening, None),
            connecting()
        );
        for state in [
            ScalerMonitorState::Closed,
            ScalerMonitorState::Stopping,
            ScalerMonitorState::Stopped,
        ] {
            assert_eq!(scaler_update(state, None), StatusUpdate::Ignore);
        }
    }

    #[test]
    fn audio_availability_maps_to_ok_or_not_connected() {
        for status in [
            super::AudioStatus::Waiting,
            super::AudioStatus::Playing,
            super::AudioStatus::Paused,
        ] {
            assert_eq!(audio_update(status), ok(), "{status:?}");
        }
        assert_eq!(
            audio_update(super::AudioStatus::Unavailable),
            settled(DeviceFailure::Failed)
        );
    }

    #[test]
    fn audio_info_shows_only_the_playback_state() {
        assert_eq!(
            audio_info(Some(super::AudioStatus::Playing)),
            [Some("Playing".into()), None]
        );
    }

    #[test]
    fn metadata_info_reports_capture_dongle_timing() {
        let mut status = VideoMetadataStatus {
            state: VideoMetadataState::Ready,
            latest: Some(VideoMetadata {
                signal: SignalState::Present,
                width: 1920,
                height: 1080,
                fps: 59.94,
                pixel_clock_mhz: 148.35,
                last_updated: Instant::now(),
            }),
        };
        assert_eq!(
            metadata_info(&status),
            [Some("1920x1080, 59.94 Hz, 148.35 MHz".into()), None]
        );

        status.latest.as_mut().unwrap().signal = SignalState::Unsupported;
        assert_eq!(
            metadata_info(&status),
            [
                Some("1920x1080, 59.94 Hz, 148.35 MHz (signal unsupported)".into()),
                None
            ]
        );

        status.latest.as_mut().unwrap().signal = SignalState::Absent;
        assert_eq!(metadata_info(&status), [Some("No signal".into()), None]);

        status.state = VideoMetadataState::Opening;
        assert_eq!(metadata_info(&status), [None, None]);
    }

    fn panel_status() -> DeviceStatus {
        let mut status = status();
        status.set_device(METADATA, Some(identity("/dev/hidraw0")));
        status
    }

    fn panel_body(menu: &ActionMenu) -> String {
        menu.items
            .iter()
            .map(|item| match item {
                MenuItem::Text(text) | MenuItem::TonedText { text, .. } => text.clone(),
                MenuItem::Action(binding) => format!(
                    "{}  {}",
                    binding.shortcut.label("+").unwrap_or_else(|| "Tap".into()),
                    binding.name
                ),
                MenuItem::Separator => String::new(),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn named_identity(path: &str, vendor_id: u16, product_id: u16, name: &str) -> DeviceIdentity {
        DeviceIdentity {
            path: Some(PathBuf::from(path)),
            usb_id: Some(UsbId {
                vendor_id,
                product_id,
            }),
            name: Some(name.into()),
        }
    }

    #[test]
    fn panel_follows_model_visibility_and_renders_current_lines() {
        let mut status = panel_status();
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();

        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        panel.sync(&mut status, &mut keyboard);
        assert!(status.is_visible());
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        assert!(panel_body(&menu).contains("PERM"));
        assert!(panel_body(&menu).contains("Video metadata"));
        assert!(panel_body(&menu).contains("/dev/hidraw0"));

        status.update(METADATA, ok());
        panel.sync(&mut status, &mut keyboard);
        assert!(!status.is_visible());
        assert!(keyboard.menu().is_none());
    }

    #[test]
    fn title_tones_follow_state_and_only_ok_rows_accept_warnings() {
        let mut status = status();
        assert_eq!(status.line(CAPTURE).unwrap().tone, MenuTone::Good);

        status.set_presence(CAPTURE, false);
        assert_eq!(status.line(CAPTURE).unwrap().tone, MenuTone::Unavailable);
        status.set_tone(CAPTURE, MenuTone::Attention);
        assert_eq!(status.line(CAPTURE).unwrap().tone, MenuTone::Unavailable);

        status.set_presence(CAPTURE, true);
        status.update(CAPTURE, ok());
        status.set_tone(CAPTURE, MenuTone::Attention);
        assert_eq!(status.line(CAPTURE).unwrap().tone, MenuTone::Attention);

        status.update(CAPTURE, ok());
        assert_eq!(status.line(CAPTURE).unwrap().tone, MenuTone::Good);
    }

    #[test]
    fn connecting_is_red_but_does_not_trigger_or_accept_warnings() {
        let mut status = status();
        status.update(CAPTURE, connecting());
        let line = status.line(CAPTURE).unwrap();
        assert_eq!(line.state, UiState::Connecting);
        assert_eq!(line.tone, MenuTone::Unavailable);
        assert!(!status.is_visible());
        assert!(!status.all_ok());
        assert_eq!(status.problems().count(), 0);

        status.set_tone(CAPTURE, MenuTone::Attention);
        assert_eq!(status.line(CAPTURE).unwrap().tone, MenuTone::Unavailable);

        status.update(CAPTURE, ok());
        status.set_tone(CAPTURE, MenuTone::Attention);
        assert_eq!(status.line(CAPTURE).unwrap().tone, MenuTone::Attention);

        status.update(CAPTURE, connecting());
        assert_eq!(status.line(CAPTURE).unwrap().tone, MenuTone::Unavailable);

        status.update(CAPTURE, settled(DeviceFailure::PermissionDenied));
        assert!(status.is_visible());
    }

    #[test]
    fn connecting_title_is_red_with_empty_detail_lines() {
        let mut status = panel_status();
        status.update(CAPTURE, connecting());
        status.set_info(
            CAPTURE,
            [Some("stale line".into()), Some("stale line".into())],
        );
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        assert!(matches!(
            menu.items[0],
            MenuItem::TonedText {
                tone: MenuTone::Unavailable,
                ..
            }
        ));
        let body = panel_body(&menu);
        let lines: Vec<_> = body.lines().collect();
        assert!(lines[0].contains("CONN"));
        assert_eq!(lines[1], "");
        assert_eq!(lines[2], "");
    }

    #[test]
    fn title_line_sanitizes_and_bounds_device_names() {
        let mut status = panel_status();
        status.set_device(
            CAPTURE,
            Some(DeviceIdentity {
                path: Some(PathBuf::from("/dev/video6")),
                usb_id: Some(UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                }),
                name: Some(format!("bad\tname\n{}", "x".repeat(500))),
            }),
        );
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        let MenuItem::TonedText { text, .. } = &menu.items[0] else {
            panic!("expected a title row");
        };
        assert!(text.chars().all(|ch| !ch.is_control()), "{text:?}");
        assert!(text.chars().count() <= TEXT_WIDTH, "{text:?}");
        assert!(text.contains("bad name"), "{text:?}");
    }

    #[test]
    fn attention_tone_is_rendered_on_an_ok_title_line() {
        let mut status = panel_status();
        status.set_tone(CAPTURE, MenuTone::Attention);
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        assert!(matches!(
            menu.items[0],
            MenuItem::TonedText {
                tone: MenuTone::Attention,
                ..
            }
        ));
    }

    #[test]
    fn panel_allocates_fixed_lines_and_renders_identity_and_information() {
        let mut status = panel_status();
        status.set_device(
            CAPTURE,
            Some(named_identity("/dev/video6", 0x345f, 0x2132, "MS2130S")),
        );
        status.set_info(
            CAPTURE,
            [
                Some("Capture: 1920x1080, 60 fps, NV12".into()),
                Some("USB: 5 Gbit/s  Pipeline: Offload".into()),
                Some("Offload:DMA-BUF  GPU: NVIDIA T1000 8GB".into()),
            ],
        );
        status.set_info(METADATA, [None, None]);
        status.set_info(HID, [Some("Target enumerated".into()), None]);
        status.set_info(
            SCALER,
            [
                Some("Input: HDMI  1024x768, 75 Hz".into()),
                Some("Output: 1920x1080, 60.00 Hz".into()),
            ],
        );
        status.set_device(
            AUDIO,
            Some(DeviceIdentity {
                path: None,
                usb_id: Some(UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                }),
                name: Some("Openterface Analog Stereo".into()),
            }),
        );
        status.set_info(AUDIO, [Some("Playing".into()), None]);

        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        assert_eq!(menu.title, "Information");
        assert!(matches!(
            menu.items[0],
            MenuItem::TonedText {
                tone: MenuTone::Good,
                ..
            }
        ));
        assert!(matches!(
            menu.items[1],
            MenuItem::TonedText {
                tone: MenuTone::Text,
                ..
            }
        ));
        let body = panel_body(&menu);
        let lines: Vec<_> = body.lines().collect();
        assert_eq!(lines.len(), 16, "{:?}", body);
        assert!(lines[0].contains("OK"));
        assert!(lines[0].contains("Video capture"));
        assert!(lines[0].contains("MS2130S"));
        assert!(lines[0].contains("/dev/video6"));
        assert!(lines[0].contains("(345f:2132)"));
        assert_eq!(lines[1], "     Capture: 1920x1080, 60 fps, NV12");
        assert_eq!(lines[2], "     USB: 5 Gbit/s  Pipeline: Offload");
        assert_eq!(lines[3], "     Offload:DMA-BUF  GPU: NVIDIA T1000 8GB");
        assert!(lines[4].contains("Video metadata"));
        assert!(lines[4].contains("/dev/hidraw0"));
        assert_eq!(lines[5], "");
        assert!(lines[6].contains("HID controller"));
        assert_eq!(lines[7], "     Target enumerated");
        assert!(lines[8].contains("Audio"));
        assert!(lines[8].contains("Openterface Analog Stereo"));
        assert!(lines[8].contains("(345f:2132)"));
        assert!(!lines[8].contains("node:"));
        assert_eq!(lines[9], "     Playing");
        assert!(lines[10].contains("Scaler"));
        assert_eq!(lines[11], "     Input: HDMI  1024x768, 75 Hz");
        assert_eq!(lines[12], "     Output: 1920x1080, 60.00 Hz");
        assert_eq!(lines[13], "");
        assert_eq!(lines[14], "");
        assert_eq!(lines[15], PANEL_FOOTER);
    }

    #[test]
    fn not_connected_rows_leave_allocated_text_empty() {
        let mut status = panel_status();
        status.set_info(
            CAPTURE,
            [
                Some("Unknown  1920x1080, 60 fps, NV12".into()),
                Some("Pipeline: Unavailable".into()),
            ],
        );
        status.set_info(
            SCALER,
            [
                Some("Input: Unknown".into()),
                Some("Output: Unknown".into()),
            ],
        );
        status.set_info(AUDIO, [Some("Unavailable".into()), None]);
        for backend in [CAPTURE, METADATA, HID, SCALER, AUDIO] {
            status.set_presence(backend, false);
        }

        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        assert!(matches!(
            menu.items[0],
            MenuItem::TonedText {
                tone: MenuTone::Unavailable,
                ..
            }
        ));
        let body = panel_body(&menu);
        let lines: Vec<_> = body.lines().collect();
        assert_eq!(lines.len(), 17, "{:?}", body);
        for index in [0, 4, 6, 8, 10] {
            assert!(lines[index].contains("N/C"), "{:?}", lines[index]);
        }
        for index in [1, 2, 3, 5, 7, 9, 11] {
            assert_eq!(lines[index], "", "line {index}: {:?}", body);
        }
        assert_eq!(lines[12], "Notes:");
        assert!(lines[13].contains("Device not found"));
        assert!(lines[14].contains("reconnect"));
        assert!(lines[15].is_empty());
        assert_eq!(lines[16], PANEL_FOOTER);
    }

    #[test]
    fn error_text_uses_allocated_lines_without_changing_height() {
        let mut status = panel_status();
        status.set_info(
            CAPTURE,
            [
                Some("5 Gbit/s  1920x1080, 60 fps, NV12".into()),
                Some("Pipeline: Offload".into()),
            ],
        );
        status.update_with_reason(
            CAPTURE,
            settled(DeviceFailure::PermissionDenied),
            Some(
                "Capture permission is denied for this endpoint and the backend reports a long diagnostic message that continues with more detail about the operation and permissions"
                    .into(),
            ),
        );
        status.update_with_reason(
            METADATA,
            settled(DeviceFailure::Failed),
            Some("metadata diagnostic".into()),
        );

        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        assert!(matches!(
            menu.items[0],
            MenuItem::TonedText {
                tone: MenuTone::Unavailable,
                ..
            }
        ));
        let body = panel_body(&menu);
        let lines: Vec<_> = body.lines().collect();
        assert_eq!(lines.len(), 17, "{:?}", body);
        assert!(lines[0].contains("PERM"));
        assert!(lines[1].starts_with("     "));
        assert!(lines[2].starts_with("     "));
        assert!(!lines[1].contains("5 Gbit/s"));
        assert!(!lines[2].contains("Pipeline"));
        assert!(lines[4].contains("FAIL"));
        assert!(lines[5].contains("metadata diagnostic"));
        assert!(body.contains("Notes:"));
        assert!(body.contains("Permission denied"));
        assert_eq!(lines[16], PANEL_FOOTER);
    }

    #[test]
    fn capture_problem_states_preserve_gpu_detail_slot() {
        let gpu = "Offload:DMA-BUF  GPU: NVIDIA T1000 8GB";
        let cases = [
            (
                settled(DeviceFailure::PermissionDenied),
                Some("permission denied"),
                true,
            ),
            (settled(DeviceFailure::Busy), Some("device busy"), true),
            (settled(DeviceFailure::Failed), Some("capture failed"), true),
            (settled(DeviceFailure::NotConnected), None, false),
            (connecting(), None, true),
        ];
        for (update, reason, present) in cases {
            let mut status = panel_status();
            status.set_info(
                CAPTURE,
                [
                    Some("Capture: 1920x1080, 60 fps, NV12".into()),
                    Some("USB: 5 Gbit/s  Pipeline: Offload".into()),
                    Some(gpu.into()),
                ],
            );
            if present {
                status.update_with_reason(CAPTURE, update, reason.map(str::to_owned));
            } else {
                status.set_presence(CAPTURE, false);
            }
            let mut keyboard = Keyboard::default();
            let mut panel = Panel::new();
            status.open_manual();
            panel.sync(&mut status, &mut keyboard);
            let body = panel_body(&panel.present(keyboard.menu().unwrap(), &status));
            let lines: Vec<_> = body.lines().collect();
            assert_eq!(lines[3], format!("     {gpu}"), "{:?}", body);
            assert!(lines[1..3].iter().all(|line| !line.contains("Capture:")));
            assert!(lines[1..3].iter().all(|line| !line.contains("USB:")));
            if let Some(reason) = reason {
                assert!(body.contains(reason), "{:?}", body);
            }
        }
    }

    #[test]
    fn long_diagnostics_are_bounded_before_rendering() {
        for detail in ["word ".repeat(1024), "x".repeat(4092)] {
            let lines = wrap_text(&detail, 2);
            assert_eq!(lines.len(), 2);
            assert!(lines.iter().all(|line| line.chars().count() <= TEXT_WIDTH));
        }

        let mut status = panel_status();
        status.update_with_reason(
            CAPTURE,
            settled(DeviceFailure::Failed),
            Some("x".repeat(4092)),
        );
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        assert!(menu.items.iter().all(|item| match item {
            MenuItem::TonedText { text, .. } => text.chars().count() <= 4096,
            MenuItem::Action(_) | MenuItem::Separator | MenuItem::Text(_) => true,
        }));
        let body = panel_body(&menu);
        assert!(
            body.lines()
                .all(|line| line.chars().count() <= TEXT_WIDTH + 5)
        );
    }

    #[test]
    fn usb_note_mentions_preferred_and_detected_rates() {
        let note = usb_note(Some(480_000), Some(5_000_000)).unwrap();
        assert!(note.contains("USB 3"));
        assert!(note.contains("Preferred link: 5000 Mbit/s; detected: 480 Mbit/s"));
        assert!(usb_note(Some(5_000_000), Some(5_000_000)).is_none());
        assert!(usb_note(None, Some(5_000_000)).is_none());
        assert!(usb_note(Some(480_000), None).is_none());
    }

    #[test]
    fn shared_notes_appear_only_for_relevant_states() {
        let mut status = panel_status();
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        assert!(!panel_body(&panel.present(keyboard.menu().unwrap(), &status)).contains("Notes:"));

        status.update_with_reason(
            CAPTURE,
            settled(DeviceFailure::PermissionDenied),
            Some("denied".into()),
        );
        panel.sync(&mut status, &mut keyboard);
        let body = panel_body(&panel.present(keyboard.menu().unwrap(), &status));
        assert!(body.contains("Notes:"));
        assert!(body.contains("Permission denied"));

        status.update(HID, settled(DeviceFailure::Busy));
        panel.sync(&mut status, &mut keyboard);
        let body = panel_body(&panel.present(keyboard.menu().unwrap(), &status));
        assert!(body.contains("Device is busy"));

        status.set_usb_note(usb_note(Some(480_000), Some(5_000_000)));
        panel.sync(&mut status, &mut keyboard);
        let body = panel_body(&panel.present(keyboard.menu().unwrap(), &status));
        assert!(body.contains("This device works best through USB 3"));
    }

    #[test]
    fn connecting_keeps_previous_detail_and_row_height() {
        let mut status = panel_status();
        status.update_with_reason(
            SCALER,
            settled(DeviceFailure::Failed),
            Some("Timed out".into()),
        );
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let failed = panel_body(&panel.present(keyboard.menu().unwrap(), &status));
        assert!(failed.contains("Timed out"));

        status.update(SCALER, connecting());
        panel.sync(&mut status, &mut keyboard);
        let connecting = panel_body(&panel.present(keyboard.menu().unwrap(), &status));
        assert!(connecting.contains("Timed out"));
        assert!(connecting.contains("CONN"));
        assert_eq!(failed.lines().count(), connecting.lines().count());

        status.update(SCALER, ok());
        panel.sync(&mut status, &mut keyboard);
        assert!(
            !panel_body(&panel.present(keyboard.menu().unwrap(), &status)).contains("Timed out")
        );
    }

    fn has_permission_guide_action(menu: &ActionMenu) -> bool {
        menu.bindings()
            .any(|binding| binding.action == Action::Command(Command::OpenPermissionsGuide))
    }

    #[test]
    fn permission_note_uses_relative_path_and_browser_uses_full_url() {
        assert!(PERMISSION_NOTE.contains("see docs/PERMISSIONS.md"));
        assert!(!PERMISSION_NOTE.contains("http"));
        assert_eq!(
            PERMISSIONS_URL,
            "https://github.com/dionorgua/waykvmviewer/blob/main/docs/PERMISSIONS.md"
        );
    }

    #[test]
    fn permission_guide_action_is_always_available_and_keeps_the_panel_open() {
        let mut status = panel_status();
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        let now = Instant::now();
        keyboard.handle(KeyboardEvent::Enter(KeyboardId(1)), now);
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let definition = keyboard.menu().unwrap();
        let binding = definition
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::OpenPermissionsGuide))
            .unwrap();
        assert_eq!(binding.shortcut, Binding::key(AppKey::H));
        assert_eq!(binding.name, "Open permissions help");
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        assert!(panel_body(&menu).lines().last() == Some(PANEL_FOOTER));

        let effects = keyboard.handle(
            KeyboardEvent::Key {
                keyboard: KeyboardId(1),
                key: HidKey::H,
                state: ButtonState::Pressed,
            },
            now,
        );
        assert!(effects.contains(&Effect::Command(Command::OpenPermissionsGuide)));
        assert!(keyboard.menu().is_some());
        keyboard.handle(
            KeyboardEvent::Key {
                keyboard: KeyboardId(1),
                key: HidKey::H,
                state: ButtonState::Released,
            },
            now,
        );
        panel.sync(&mut status, &mut keyboard);
        assert!(status.is_visible());
        assert!(keyboard.menu().is_some());

        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        panel.sync(&mut status, &mut keyboard);
        assert!(has_permission_guide_action(&keyboard.menu().unwrap()));
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        assert_eq!(panel_body(&menu).lines().last(), Some(PANEL_FOOTER));
    }

    #[test]
    fn permission_note_survives_connecting_transitions() {
        let mut status = panel_status();
        status.update_with_reason(
            CAPTURE,
            settled(DeviceFailure::PermissionDenied),
            Some("denied".into()),
        );
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        assert!(
            panel_body(&panel.present(keyboard.menu().unwrap(), &status))
                .contains("Permission denied")
        );

        status.update(CAPTURE, connecting());
        panel.sync(&mut status, &mut keyboard);
        let body = panel_body(&panel.present(keyboard.menu().unwrap(), &status));
        assert!(body.contains("Permission denied"));
        assert!(body.contains("PERMISSIONS.md"));
        let notes_start = body.lines().position(|line| line == "Notes:").unwrap();
        for note in body
            .lines()
            .skip(notes_start + 1)
            .take_while(|line| !line.trim().is_empty())
        {
            assert!(note.chars().count() <= NOTE_WIDTH + 5, "{note:?}");
        }

        status.update(CAPTURE, ok());
        panel.sync(&mut status, &mut keyboard);
        assert!(
            !panel_body(&panel.present(keyboard.menu().unwrap(), &status))
                .contains("Permission denied")
        );
    }

    #[test]
    fn missing_scaler_row_still_leaves_a_footer_spacer() {
        let mut status = DeviceStatus::new([CAPTURE, METADATA, HID, AUDIO]);
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let body = panel_body(&panel.present(keyboard.menu().unwrap(), &status));
        let lines: Vec<_> = body.lines().collect();
        assert!(!body.contains("Scaler"));
        assert_eq!(lines.len(), 12);
        assert_eq!(lines[10], "");
        assert_eq!(lines[11], PANEL_FOOTER);
    }

    #[test]
    fn scaler_warning_slots_keep_the_panel_height_constant() {
        let mut status = panel_status();
        status.set_info(
            SCALER,
            [
                Some("Input: HDMI  1024x768, 75 Hz".into()),
                Some("Output: 1920x1080, 60.00 Hz".into()),
            ],
        );
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        let base = panel_body(&panel.present(keyboard.menu().unwrap(), &status));
        let base: Vec<_> = base.lines().collect();
        assert_eq!(base.len(), 16);
        assert_eq!(base[13], "");
        assert_eq!(base[14], "");
        assert_eq!(base[15], PANEL_FOOTER);

        status.set_info(
            SCALER,
            [
                Some("Input: HDMI  1024x768, 75 Hz".into()),
                Some("Output: 1920x1080, 60.00 Hz".into()),
                Some("Status: queries failing (Status changed)".into()),
                Some("Mapping: Unavailable; using Scale settings".into()),
            ],
        );
        panel.sync(&mut status, &mut keyboard);
        let grown = panel_body(&panel.present(keyboard.menu().unwrap(), &status));
        let grown: Vec<_> = grown.lines().collect();
        assert_eq!(grown.len(), 16);
        assert_eq!(&base[..13], &grown[..13]);
        assert_eq!(grown[13], "     Status: queries failing (Status changed)");
        assert_eq!(grown[14], "     Mapping: Unavailable; using Scale settings");
        assert_eq!(grown[15], PANEL_FOOTER);
    }

    #[test]
    fn panel_replacement_dismisses_and_acknowledges_problems() {
        let mut status = panel_status();
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        panel.sync(&mut status, &mut keyboard);
        assert!(status.is_visible());

        keyboard.show_menu(Arc::new(ActionMenu {
            title: "Other".into(),
            body: String::new(),
            items: Vec::new(),
        }));
        panel.sync(&mut status, &mut keyboard);
        assert!(!status.is_visible());
        assert!(keyboard.menu().is_some());

        status.update(METADATA, settled(DeviceFailure::PermissionDenied));
        panel.sync(&mut status, &mut keyboard);
        assert!(!status.is_visible());
    }

    #[test]
    fn manual_panel_stays_until_escape_and_clears_the_pin() {
        let mut status = panel_status();
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();

        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        assert!(status.is_visible());
        assert!(status.is_manual_pinned());

        status.update(METADATA, ok());
        panel.sync(&mut status, &mut keyboard);
        assert!(status.is_visible());

        keyboard.hide_menu(&panel.menu.definition);
        panel.sync(&mut status, &mut keyboard);
        assert!(!status.is_visible());
        assert!(!status.is_manual_pinned());
        assert!(keyboard.menu().is_none());
    }

    #[test]
    fn owner_failure_reason_is_rendered_and_cleared() {
        let mut status = panel_status();
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.update_with_reason(
            METADATA,
            settled(DeviceFailure::PermissionDenied),
            Some("Permission denied".into()),
        );
        panel.sync(&mut status, &mut keyboard);
        let menu = panel.present(keyboard.menu().unwrap(), &status);
        assert!(panel_body(&menu).contains("Permission denied"));

        status.update(METADATA, settled(DeviceFailure::Failed));
        assert_eq!(
            status
                .line(METADATA)
                .and_then(|line| line.detail.as_deref()),
            None
        );
        status.update_with_reason(
            METADATA,
            settled(DeviceFailure::Failed),
            Some("Protocol error".into()),
        );
        assert_eq!(
            status
                .line(METADATA)
                .and_then(|line| line.detail.as_deref()),
            Some("Protocol error")
        );
        status.set_presence(METADATA, false);
        assert_eq!(
            status
                .line(METADATA)
                .and_then(|line| line.detail.as_deref()),
            None
        );
        assert_eq!(
            status.line(METADATA).map(|line| line.state),
            Some(UiState::from(DeviceFailure::NotConnected))
        );
    }

    #[test]
    fn panel_survives_keyboard_focus_loss() {
        let mut status = panel_status();
        let mut keyboard = Keyboard::default();
        let mut panel = Panel::new();
        status.open_manual();
        panel.sync(&mut status, &mut keyboard);
        assert!(panel.menu.is_visible(keyboard.menu().as_ref()));

        keyboard.handle(KeyboardEvent::Leave(KeyboardId(1)), Instant::now());
        panel.sync(&mut status, &mut keyboard);
        assert!(status.is_visible());
        assert!(panel.menu.is_visible(keyboard.menu().as_ref()));
    }

    #[test]
    fn state_keeps_backend_reason_for_problems() {
        for failure in [
            DeviceFailure::PermissionDenied,
            DeviceFailure::Busy,
            DeviceFailure::Failed,
        ] {
            assert_eq!(
                display_reason(UiState::from(failure), Some("backend text".into())),
                Some("backend text".into())
            );
        }
        assert_eq!(display_reason(UiState::Ok, Some("ignored".into())), None);
        assert_eq!(
            display_reason(
                UiState::from(DeviceFailure::NotConnected),
                Some("ignored".into())
            ),
            None
        );
        assert_eq!(
            display_reason(UiState::from(DeviceFailure::Failed), None),
            None
        );
    }

    #[test]
    fn playback_failure_reason_uses_backend_message() {
        assert_eq!(
            playback_reason(&PlaybackFailure::Startup {
                kind: io::ErrorKind::PermissionDenied,
                message: "Could not open device".into(),
            }),
            "Could not open device"
        );
        assert_eq!(
            playback_reason(&PlaybackFailure::Disconnected("removed".into())),
            "removed"
        );
        assert_eq!(
            playback_reason(&PlaybackFailure::Other("failed".into())),
            "failed"
        );
    }

    #[test]
    fn labels_are_stable_for_presentation() {
        assert_eq!(UiState::Connecting.label(), "CONN");
        assert_eq!(UiState::Ok.label(), "OK");
        for (failure, label) in [
            (DeviceFailure::NotConnected, "N/C"),
            (DeviceFailure::PermissionDenied, "PERM"),
            (DeviceFailure::Busy, "BUSY"),
            (DeviceFailure::Failed, "FAIL"),
        ] {
            assert_eq!(UiState::from(failure).label(), label);
        }
        assert_eq!(Backend::VideoCapture.label(), "Video capture");
        assert_eq!(Backend::VideoMetadata.label(), "Video metadata");
        assert_eq!(Backend::Hid.label(), "HID controller");
        assert_eq!(Backend::Scaler.label(), "Scaler");
        assert_eq!(Backend::Audio.label(), "Audio");
    }
}
