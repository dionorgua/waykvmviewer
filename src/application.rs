use crate::device::{Device, Subsystem};
use crate::discovery::discover;
use crate::hardware::{
    Ch9329HidTransport, ControllerKind, DeviceFailure, MetadataProtocol, Ms21xxMetadata,
    ScalerProtocol, SignalState, ThreadedVideoMetadataMonitor, V4lCapture, VideoMetadataMonitor,
    VideoMetadataNotification, VideoMetadataState, VideoMetadataStatus, VideoMetadataSubmitError,
};
use crate::hid_input::InputEvent;
use crate::hid_manager::HidManager;
use crate::hid_output_queue::{DeviceCommandSubmitError, ManagerState};
use crate::selection::{
    AudioSpec, CaptureSpec, DeviceRole, DeviceSpec, HidSelection, HidSpec, MetadataSelection,
    MetadataSpec, ScalerSelection, ScalerSpec, Selector, path_matches,
};
use actions::MenuTone;
use information::{Backend, DeviceIdentity, DeviceStatus, StatusUpdate, UiState};
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};
use ui_bridge::{ApplicationSide, UiEvent};
use ui_status::UiStatus;
use wayland_video::{
    CaptureConfig, FrameState, PlaybackFailure, PlaybackState, PlaybackStatus, Rectangle,
};

pub mod actions;
pub(crate) mod app_layout;
mod audio;
pub mod capture;
mod control;
mod corruption;
pub mod geometry;
mod hid;
mod information;
pub(crate) mod input_capture;
mod jiggler;
pub(crate) mod keyboard;
mod listing;
mod osd;
pub(crate) mod paste;
pub(crate) mod pointer;
mod recovery;
mod relative_mouse;
mod scale;
mod scaler;
pub(crate) mod shortcut;
mod target_input;
mod ui_bridge;
pub mod ui_status;
mod wayland;

/// Device selection policy supplied by the CLI.
#[derive(Debug, Clone)]
pub struct SelectionConfig {
    pub capture: CaptureSpec,
    pub metadata: MetadataSpec,
    pub metadata_protocol: Option<MetadataProtocol>,
    pub hid: HidSpec,
    pub hid_protocol: Option<ControllerKind>,
    pub hid_baud_rate: Option<u32>,
    pub scaler: ScalerSpec,
    pub scaler_protocol: Option<ScalerProtocol>,
    pub scaler_baud_rate: Option<u32>,
    pub audio: AudioSpec,
}

impl Default for SelectionConfig {
    fn default() -> Self {
        Self {
            capture: CaptureSpec::Auto,
            metadata: MetadataSpec::Capture,
            metadata_protocol: None,
            hid: HidSpec::Device(DeviceSpec::Auto),
            hid_protocol: None,
            hid_baud_rate: None,
            scaler: ScalerSpec::AutoOrNone,
            scaler_protocol: None,
            scaler_baud_rate: None,
            audio: AudioSpec::Auto,
        }
    }
}

/// Coordinates startup selection and the native user window.
pub struct Application {
    menu_key: crate::cli::MenuKey,
    app_layout: crate::cli::AppLayoutArg,
    capture_modes: std::sync::Arc<[crate::cli::CaptureModeRule]>,
    selection: SelectionConfig,
}

impl Default for Application {
    fn default() -> Self {
        Self::new(
            crate::cli::MenuKey::Named(crate::hid_key::HidKey::ScrollLock),
            crate::cli::AppLayoutArg::Auto,
            vec![crate::cli::CaptureModeRule::Auto],
            SelectionConfig::default(),
        )
    }
}

struct Presentation {
    osd: osd::Osd,
    show_local_mouse_cursor: bool,
    information: information::Information,
    paste: paste::Control,
    scale: scale::Scale,
    mouse: relative_mouse::RelativeMouse,
}

impl Presentation {
    fn new(now: Instant) -> Self {
        Self {
            osd: osd::Osd::new(now),
            show_local_mouse_cursor: false,
            information: information::Information::default(),
            paste: paste::Control::default(),
            scale: scale::Scale::default(),
            mouse: relative_mouse::RelativeMouse::default(),
        }
    }
}

struct ResetContext<'a, M> {
    control: &'a mut ApplicationSide,
    keyboard: &'a mut keyboard::Keyboard,
    scaler: Option<&'a mut scaler::Control>,
    scaler_connected: bool,
    hid_control: &'a mut hid::Control,
    hid: &'a mut target_input::TargetInput<M>,
    hid_state: &'a mut ManagerState,
    presentation: &'a mut Presentation,
    corruption: &'a mut corruption::Recovery,
    stall_recovery: &'a mut Option<StallRecoveryState>,
    stall_handover: &'a mut bool,
    video_pending: &'a mut bool,
}

impl Application {
    pub fn new(
        menu_key: crate::cli::MenuKey,
        app_layout: crate::cli::AppLayoutArg,
        capture_modes: Vec<crate::cli::CaptureModeRule>,
        selection: SelectionConfig,
    ) -> Self {
        Self {
            menu_key,
            app_layout,
            capture_modes: capture_modes.into(),
            selection,
        }
    }

    /// Lists supported capture modes for the configured capture device.
    pub fn list_capture_modes(capture: &CaptureSpec) -> io::Result<String> {
        let devices = discover()?;
        let mut selector = capture.selector();
        let captures = selector.candidates(&devices);
        log_candidates("V4L capture", &captures);
        let capture = select_one("video capture", &captures)?;
        let modes = capture::query_supported_modes(&capture.devnode)?;
        Ok(format_supported_capture_modes(capture, &modes))
    }

    /// Lists the configured XKB layout names for `--app-layout list`.
    pub fn list_app_layouts() -> io::Result<String> {
        crate::ui::list_app_layouts()
    }

    /// Lists detected endpoints grouped by CLI role.
    pub fn list_devices(all: bool) -> io::Result<String> {
        listing::list_devices(all)
    }

    /// Selects device endpoints and supplies capture preparation to playback.
    pub fn run(&self) -> io::Result<()> {
        validate_selection(&self.selection)?;
        let devices = discover()?;
        let mut capture_selector = self.selection.capture.selector();
        let (selected, metadata_selection, hid_selection, scaler_selection) =
            select_startup_devices(&devices, &mut capture_selector, &self.selection)?;

        match selected.capture {
            Some(capture) => log::info!("Selected video capture: {}", describe_device(capture)),
            None => log::info!("Selected video capture: none"),
        }
        log::info!(
            "Selected capture metadata: {}",
            selected
                .metadata
                .map_or_else(|| "none".into(), describe_device)
        );
        log::info!(
            "Selected HID controller: {}",
            selected.hid.map_or_else(|| "none".into(), describe_device)
        );
        match selected.scaler {
            Some(scaler) => log::info!("Selected scaler: {}", describe_device(scaler)),
            None => log::info!("Selected scaler: none"),
        }
        let audio = audio::Control::start(&self.selection.audio, selected.capture)?;

        let devices = ControlDevices {
            capture: selected.capture.cloned(),
            metadata: selected.metadata.cloned(),
            hid: selected.hid.cloned(),
            scaler: selected.scaler.cloned(),
        };
        let menu_key = self.menu_key;
        let app_layout = self.app_layout.clone();
        let capture_modes = std::sync::Arc::clone(&self.capture_modes);
        let selection = SelectionState {
            capture: capture_selector,
            metadata: metadata_selection,
            hid: hid_selection,
            scaler: scaler_selection,
        };
        wayland::run(capture_modes, app_layout, menu_key, move |control| {
            run_control(control, devices, menu_key, selection, audio)
        })
    }
}

fn validate_selection(selection: &SelectionConfig) -> io::Result<()> {
    if matches!(selection.hid, HidSpec::None)
        && (selection.hid_protocol.is_some() || selection.hid_baud_rate.is_some())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot combine \"--hid none\" with \"--hid-protocol\" or \"--hid-baudrate\"",
        ));
    }
    if matches!(selection.scaler, ScalerSpec::None)
        && (selection.scaler_protocol.is_some() || selection.scaler_baud_rate.is_some())
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot combine \"--scaler none\" with \"--scaler-protocol\" or \"--scaler-baudrate\"",
        ));
    }
    Ok(())
}

fn wrong_subsystem_error(
    role: DeviceRole,
    spec: &DeviceSpec,
    devices: &[Device],
) -> Option<io::Error> {
    let matches: Vec<&Device> = match spec {
        DeviceSpec::Auto => return None,
        DeviceSpec::UsbId(id) => devices
            .iter()
            .filter(|device| device.usb_id() == Some(*id))
            .collect(),
        DeviceSpec::Path(path) | DeviceSpec::Follow(path) => devices
            .iter()
            .filter(|device| path_matches(&device.devnode, path))
            .collect(),
    };
    if matches.is_empty() {
        let what = match spec {
            DeviceSpec::Path(path) | DeviceSpec::Follow(path) => {
                format!("device {}", path.display())
            }
            DeviceSpec::UsbId(id) => {
                format!("USB ID 0x{:04x}:0x{:04x}", id.vendor_id, id.product_id)
            }
            DeviceSpec::Auto => unreachable!(),
        };
        return Some(io::Error::new(
            io::ErrorKind::NotFound,
            format!("No {what} was found in the current inventory."),
        ));
    }
    if matches
        .iter()
        .any(|device| device.subsystem == role.subsystem())
    {
        return None;
    }
    let found = matches
        .iter()
        .map(|device| {
            format!(
                "{} ({})",
                device.devnode.display(),
                subsystem_name(device.subsystem)
            )
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut alternatives = Vec::new();
    for device in &matches {
        for &option in role_options(device.subsystem) {
            if !alternatives.contains(&option) {
                alternatives.push(option);
            }
        }
    }
    let hint = if alternatives.is_empty() {
        String::new()
    } else {
        match alternatives.as_slice() {
            [option] => format!(" Did you mean the \"{option}\" option?"),
            _ => format!(
                " Use one of {}.",
                alternatives
                    .iter()
                    .map(|option| format!("\"{option}\""))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    };
    Some(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "No {} endpoint matches {}. Found {found} in the wrong subsystem.{hint}",
            role.label(),
            spec
        ),
    ))
}

fn subsystem_name(subsystem: Subsystem) -> &'static str {
    match subsystem {
        Subsystem::Video4Linux => "video4linux",
        Subsystem::Hidraw => "hidraw",
        Subsystem::Tty => "tty",
        Subsystem::Input => "input",
    }
}

fn role_options(subsystem: Subsystem) -> &'static [&'static str] {
    match subsystem {
        Subsystem::Video4Linux => &["--capture"],
        Subsystem::Hidraw => &["--metadata"],
        Subsystem::Tty => &["--hid", "--scaler"],
        Subsystem::Input => &[],
    }
}

fn format_supported_capture_modes(capture: &Device, modes: &[capture::CaptureMode]) -> String {
    let identity = capture.usb_id().map_or_else(String::new, |usb_id| {
        format!(" (0x{:04x}:0x{:04x})", usb_id.vendor_id, usb_id.product_id)
    });
    let mut output = format!(
        "Capture device: {}{identity}\n\nSupported capture modes (in preference order):\n",
        capture.devnode.display(),
    );
    if modes.is_empty() {
        output.push_str("  (none)\n");
    } else {
        for mode in modes {
            output.push_str(&format!("  {mode}\n"));
        }
    }
    output
}

fn create_metadata_monitor(
    control: &ApplicationSide,
    selection: &MetadataSelection,
) -> io::Result<ThreadedVideoMetadataMonitor> {
    let backend = Ms21xxMetadata::new(Duration::from_secs(2))
        .map_err(|error| io::Error::other(format!("Cannot create metadata backend: {error:?}")))?;
    let backend = match selection.protocol() {
        Some(protocol) => {
            log::info!("Forcing capture metadata protocol: {protocol}");
            backend.with_protocol(protocol)
        }
        None => backend,
    };
    let mut monitor = ThreadedVideoMetadataMonitor::spawn(backend)?;
    monitor.set_wakeup_callback(control.wakeup());
    Ok(monitor)
}

const STALL_REDISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);
/// Extra time after a fresh target-down edge before stall recovery may restart.
const TARGET_DOWN_ALLOWANCE: Duration = Duration::from_secs(15);
/// Keep metadata polling fast slightly past a recovery decision deadline.
const METADATA_BURST_MARGIN: Duration = Duration::from_secs(1);

struct StallRecoveryState {
    ready: bool,
    deadline: Instant,
}

fn target_down_edge(previous: ManagerState, current: ManagerState) -> bool {
    previous == ManagerState::Ready && current == ManagerState::WaitingForTarget
}

struct ControlDevices {
    capture: Option<Device>,
    metadata: Option<Device>,
    hid: Option<Device>,
    scaler: Option<Device>,
}

fn take_audio_pause_effect(mut effects: Vec<keyboard::Effect>) -> (Vec<keyboard::Effect>, bool) {
    let toggles = effects
        .iter()
        .filter(|effect| {
            matches!(
                effect,
                keyboard::Effect::Command(actions::Command::ToggleAudioPause)
            )
        })
        .count();
    effects.retain(|effect| {
        !matches!(
            effect,
            keyboard::Effect::Command(actions::Command::ToggleAudioPause)
        )
    });
    (effects, toggles % 2 == 1)
}

/// Runs the capture permission probe once per generic failure cycle and keeps
/// its result for the rest of that cycle.
fn retained_capture_access(
    failed_generic: bool,
    probe: impl FnOnce() -> Option<String>,
    checked: &mut bool,
    permission_error: &mut Option<String>,
) -> Option<String> {
    if !failed_generic {
        *checked = false;
        *permission_error = None;
        return None;
    }
    if !*checked {
        *checked = true;
        *permission_error = probe();
    }
    permission_error.clone()
}

fn take_information_effect(mut effects: Vec<keyboard::Effect>) -> (Vec<keyboard::Effect>, bool) {
    let show = effects.iter().any(|effect| {
        matches!(
            effect,
            keyboard::Effect::Command(actions::Command::ShowInformation)
        )
    });
    effects.retain(|effect| {
        !matches!(
            effect,
            keyboard::Effect::Command(actions::Command::ShowInformation)
        )
    });
    (effects, show)
}

fn run_control(
    control: &mut ApplicationSide,
    devices: ControlDevices,
    menu_key: crate::cli::MenuKey,
    mut selection: SelectionState,
    mut audio: Option<audio::Control>,
) -> io::Result<()> {
    let ControlDevices {
        capture: capture_device,
        metadata: metadata_device,
        hid: hid_device,
        scaler: scaler_device,
    } = devices;
    if let Some(audio) = &mut audio {
        audio.attach(control);
    }
    let mut metadata = match &metadata_device {
        Some(device) => {
            let mut monitor = create_metadata_monitor(control, &selection.metadata)?;
            monitor.open(device.clone()).map_err(|error| {
                io::Error::other(format!("Cannot submit metadata connection: {error:?}"))
            })?;
            Some(monitor)
        }
        None => None,
    };
    let capture_disabled = selection.capture.is_disabled();
    // Startup fixes whether a scaler stage exists. Later scans only reconnect
    // this owner; they never add a scaler to a running direct-capture topology.
    let mut scaler = scaler_device
        .map(|device| {
            scaler::Control::spawn(
                device,
                control.wakeup(),
                selection.scaler.protocol(),
                selection.scaler.baud_rate(),
            )
        })
        .transpose()?;
    let mut recovery = recovery::Recovery::spawn(control.wakeup())?;
    let hid_disabled = hid_device.is_none();
    let (hid_manager, mut hid_control, win98_workaround) = match &hid_device {
        Some(device) => {
            let (manager, control, win98_workaround) = hid::open(
                device.clone(),
                control.wakeup(),
                selection.hid.protocol(),
                selection.hid.baud_rate(),
            )?;
            (hid::RuntimeHid::Active(manager), control, win98_workaround)
        }
        None => (
            hid::RuntimeHid::Disabled,
            hid::Control::default(),
            Arc::new(AtomicBool::new(false)),
        ),
    };
    let mut hid = target_input::TargetInput::new(hid_manager);
    let mut hid_state = ManagerState::Closed;
    let mut geometry = geometry::SourceGeometry::default();
    let mut video_rectangle: Option<Rectangle> = None;
    let mut corruption = corruption::Recovery::default();
    let mut stall_recovery: Option<StallRecoveryState> = None;
    let mut stall_handover = false;
    let mut target_down_at: Option<Instant> = None;
    let mut previous_hid_state = hid_state;
    let mut video_reset_pending = false;
    let mut keyboard = keyboard::Keyboard::new(menu_key);
    let mut pointer = pointer::Pointer::default();
    pointer.set_win98_workaround(Arc::clone(&win98_workaround));
    let mut input_mode = ui_status::InputMode::Absolute;
    let mut input_capture = input_capture::Control::default();
    let mut presentation = Presentation::new(Instant::now());
    presentation.information.capture_usb_speed_kbps = capture_device
        .as_ref()
        .and_then(|device| device.usb_link_speed_kbps());
    presentation.information.capture = capture_device.clone();
    presentation.information.metadata = metadata_device;
    presentation.information.hid = hid_device;
    let mut metadata_device_present = presentation.information.metadata.is_some();
    let mut capture_path = capture_device.as_ref().map(|device| device.devnode.clone());
    let mut capture_identity = capture_device
        .as_ref()
        .map(|device| (device.devnode.clone(), device.usb_link_speed_kbps()));
    let mut capture_usb = capture::usb_status(capture_device.as_ref());
    let mut capture_present = capture_device.is_some();
    let mut usb_warning = capture::UsbWarning::default();
    usb_warning.update(capture_device.as_ref(), &mut keyboard);
    let mut initial_capture = capture_path.clone();
    let mut metadata_open_pending = metadata.is_some();
    let mut metadata_failure: Option<(DeviceFailure, String)> = None;
    // Permission probing is allowed once per capture failure cycle, never as a
    // periodic device query.
    let mut capture_access_checked = false;
    let mut capture_permission_error: Option<String> = None;
    let mut information_status = DeviceStatus::new(
        [
            (!capture_disabled).then_some(Backend::VideoCapture),
            metadata.is_some().then_some(Backend::VideoMetadata),
            (!hid_disabled).then_some(Backend::Hid),
            scaler.is_some().then_some(Backend::Scaler),
            audio.is_some().then_some(Backend::Audio),
        ]
        .into_iter()
        .flatten(),
    );
    information_status.set_presence(Backend::VideoCapture, capture_path.is_some());
    information_status.set_presence(
        Backend::VideoMetadata,
        presentation.information.metadata.is_some(),
    );
    information_status.set_presence(Backend::Hid, !hid_disabled);
    information_status.set_presence(Backend::Scaler, scaler.is_some());
    information_status.set_presence(Backend::Audio, audio.is_some());
    let mut information_panel = information::Panel::new();
    let result = (|| loop {
        let mut frame_hint = false;
        // Keep input bursts from starving metadata and recovery work.
        for _ in 0..ui_bridge::INPUT_CAPACITY + 3 {
            let Some(event) = control.poll_event() else {
                break;
            };
            match event {
                UiEvent::Playback(update) => {
                    frame_hint |= update.frame_hint;
                    if update.video_rectangle.is_some() {
                        video_rectangle = update.video_rectangle;
                    }
                }
                UiEvent::Capture(update) => {
                    if let Some(effect) = input_capture.feedback(update, Instant::now())
                        && let Some(mode) = apply_capture_effect(
                            effect,
                            control,
                            &mut keyboard,
                            &mut pointer,
                            &mut presentation.osd,
                            &mut hid,
                            &mut hid_state,
                        )
                    {
                        input_mode = mode;
                    }
                }
                UiEvent::AppLayout(app_layout) => {
                    log::info!("Local shortcut layout: {}", app_layout.name());
                    keyboard
                        .set_app_layout(app_layout)
                        .map_err(io::Error::other)?;
                }
                UiEvent::Keyboard(event) => {
                    let effects = handle_keyboard_input(
                        event,
                        &mut keyboard,
                        &mut input_mode,
                        &mut hid,
                        Instant::now(),
                    );
                    let scaler_connected = scaler.as_ref().is_some_and(scaler::Control::connected);
                    let effects = apply_reset_effects(
                        effects,
                        ResetContext {
                            control,
                            keyboard: &mut keyboard,
                            scaler: scaler.as_mut(),
                            scaler_connected,
                            hid_control: &mut hid_control,
                            hid: &mut hid,
                            hid_state: &mut hid_state,
                            presentation: &mut presentation,
                            corruption: &mut corruption,
                            stall_recovery: &mut stall_recovery,
                            stall_handover: &mut stall_handover,
                            video_pending: &mut video_reset_pending,
                        },
                    );
                    let (effects, audio_pause_toggle) = take_audio_pause_effect(effects);
                    if audio_pause_toggle && let Some(audio) = &mut audio {
                        let paused = audio.toggle_pause();
                        if paused {
                            log::info!("Audio paused");
                            presentation.osd.message("Audio paused", Instant::now());
                        } else {
                            log::info!("Audio resumed");
                            presentation.osd.message("Audio resumed", Instant::now());
                        }
                    }
                    let (effects, show_information) = take_information_effect(effects);
                    if show_information {
                        information_status.open_manual();
                    }
                    if let Some(menu) = apply_keyboard_effects(
                        effects,
                        control,
                        &mut input_mode,
                        &mut presentation,
                        &mut hid,
                        &mut hid_state,
                        &mut pointer,
                    ) {
                        keyboard.show_menu(menu);
                    }
                    presentation.scale.panel.show_requested(&mut keyboard);
                    presentation.mouse.panel.show_requested(&mut keyboard);
                    sync_input_capture(
                        &mut input_capture,
                        &mut input_mode,
                        control,
                        &mut hid,
                        &mut hid_state,
                    );
                    cancel_inactive_pointer(
                        &mut pointer,
                        &keyboard,
                        input_mode,
                        &input_capture,
                        &mut hid,
                        &mut hid_state,
                    );
                }
                UiEvent::Pointer(event) => {
                    if event != pointer::PointerEvent::Leave {
                        hid.jiggler.activity(Instant::now());
                    }
                    apply_pointer_event(
                        event,
                        &mut pointer,
                        &keyboard,
                        input_mode,
                        &input_capture,
                        &mut hid,
                        &mut hid_state,
                    );
                }
                UiEvent::Clipboard(result) => {
                    presentation.paste.receive(result, &mut keyboard);
                }
                UiEvent::Closing => log::debug!("UI closing"),
            }
        }
        if control.is_closing() {
            control.stop_playback()?;
            break Ok(());
        }
        let target_deadline = hid::poll(&mut hid, &mut hid_state, &mut hid_control, Instant::now());
        if previous_hid_state != hid_state {
            if target_down_edge(previous_hid_state, hid_state) {
                target_down_at = Some(Instant::now());
                log::info!("TARGET unavailable; extending the video stall recovery allowance");
            } else if hid_state != ManagerState::WaitingForTarget {
                target_down_at = None;
            }
            previous_hid_state = hid_state;
        }
        if hid_control.take_reset_failure() {
            presentation.osd.message("HID reset failed", Instant::now());
        }
        sync_input_capture(
            &mut input_capture,
            &mut input_mode,
            control,
            &mut hid,
            &mut hid_state,
        );
        if let Some(effect) = input_capture.expire(Instant::now())
            && let Some(mode) = apply_capture_effect(
                effect,
                control,
                &mut keyboard,
                &mut pointer,
                &mut presentation.osd,
                &mut hid,
                &mut hid_state,
            )
        {
            input_mode = mode;
        }
        keyboard.process_deadlines(Instant::now());
        if let Some(device) = initial_capture.take() {
            control.start_playback(device)?;
        }
        if frame_hint && let Some(metadata) = &mut metadata {
            metadata.request_burst_until(
                Instant::now() + corruption::STALL_GRACE + METADATA_BURST_MARGIN,
            );
        }
        if let Some(scaler) = &mut scaler {
            scaler.poll();
        }
        while let Some(notification) = metadata
            .as_mut()
            .and_then(|metadata| metadata.poll_notification())
        {
            match notification {
                VideoMetadataNotification::Failure(error) => {
                    metadata_failure = Some((error.failure(), error.reason().to_owned()));
                    log::warn!("Video metadata failed: {error:?}");
                }
                VideoMetadataNotification::StateChanged(state) => {
                    log::debug!("Video metadata: {state:?}");
                    if matches!(
                        state,
                        VideoMetadataState::Opening | VideoMetadataState::Ready
                    ) {
                        metadata_failure = None;
                    }
                    if matches!(
                        state,
                        VideoMetadataState::Ready | VideoMetadataState::Failed
                    ) {
                        metadata_open_pending = false;
                    }
                }
                VideoMetadataNotification::MetadataUpdated(_) => {}
            }
        }
        let mut status = metadata
            .as_ref()
            .map_or_else(VideoMetadataStatus::default, |metadata| {
                metadata.current_status()
            });
        let now = Instant::now();
        if let Some(stall) = &mut stall_recovery
            && !stall.ready
            && now >= stall.deadline
        {
            stall.ready = true;
            log::warn!("Stall recovery: capture rediscovery timed out; using the last known path");
        }
        let target_down_until = target_down_at.map(|down_at| down_at + TARGET_DOWN_ALLOWANCE);
        if let Some(until) = target_down_until
            && until > now
            && status.state == VideoMetadataState::Ready
            && let Some(metadata) = &mut metadata
        {
            metadata.request_burst_until(until + METADATA_BURST_MARGIN);
        }
        let restart_ready = stall_recovery.as_ref().is_none_or(|stall| stall.ready);
        poll_video_reset(
            &mut video_reset_pending,
            control,
            capture_path.as_deref(),
            &mut presentation.osd,
        );
        let playback_before = control.current_status();
        let corruption_deadline = match corruption.update(
            now,
            playback_before.as_ref(),
            &status,
            restart_ready,
            target_down_until,
        ) {
            corruption::Action::None => None,
            corruption::Action::WaitUntil(deadline) => Some(deadline),
            corruption::Action::Stop(reason) => {
                match reason {
                    corruption::Reason::Corruption => {
                        log::debug!("Stopping video capture after persistent corrupted frames");
                    }
                    corruption::Reason::Stall => {
                        log::info!("Stopping video capture after stalled frames");
                    }
                }
                control.stop_playback()?;
                if reason == corruption::Reason::Stall {
                    let now = Instant::now();
                    stall_recovery = Some(StallRecoveryState {
                        ready: false,
                        deadline: now + STALL_REDISCOVERY_TIMEOUT,
                    });
                }
                None
            }
            corruption::Action::Restart(reason) => {
                if let Some(capture_path) = &capture_path {
                    match reason {
                        corruption::Reason::Corruption => {
                            log::info!(
                                "Restarting video capture after corrupted frames: {}",
                                capture_path.display()
                            );
                        }
                        corruption::Reason::Stall => {
                            log::info!(
                                "Restarting video capture after stalled frames: {}",
                                capture_path.display()
                            );
                        }
                    }
                    control.start_playback(capture_path.clone())?;
                } else {
                    corruption.abort();
                    log::warn!("Cannot restart video capture: no capture path available");
                }
                stall_recovery = None;
                None
            }
        };
        if playback_before
            .as_ref()
            .is_some_and(|playback| playback.failure.is_some())
        {
            stall_recovery = None;
            stall_handover = false;
        }
        if stall_handover
            && control
                .current_status()
                .is_none_or(|playback| playback.state == PlaybackState::Stopped)
        {
            capture_path = None;
            stall_handover = false;
        }
        let capture_failed = capture_needs_recovery(control.current_status().as_ref());
        let metadata_failed = metadata.is_some()
            && status.state == VideoMetadataState::Failed
            && !metadata_open_pending;
        let hid_failed = hid_control.needs_recovery(hid_state);
        // The scanner never selects a backend: these are the same concrete
        // matchers and owners selected at startup, with fresh node paths.
        if let Some(devices) = recovery.take_inventory(Instant::now())? {
            let scaler_candidates = selection.scaler.candidates(&devices);
            let hid_candidates = selection.hid.candidates(&devices);
            let capture_candidates = selection.capture.candidates(&devices);
            information_status.set_presence(Backend::Scaler, !scaler_candidates.is_empty());
            information_status.set_presence(Backend::Hid, !hid_candidates.is_empty());
            information_status.set_presence(Backend::VideoCapture, !capture_candidates.is_empty());
            if let Some(scaler) = scaler.as_mut().filter(|scaler| scaler.needs_recovery()) {
                match select_optional_one("Scaler", &scaler_candidates) {
                    Ok(Some(device)) => match scaler.reopen(device.clone()) {
                        Ok(()) => log::info!("Reconnecting scaler: {}", describe_device(device)),
                        Err(crate::hardware::ScalerMonitorSubmitError::QueueFull) => {}
                        Err(error) => log::warn!("Cannot submit scaler reconnection: {error:?}"),
                    },
                    Ok(None) => log::debug!("Waiting for scaler control port"),
                    Err(error) => log::warn!("Cannot select scaler replacement: {error}"),
                }
            }
            if hid_failed {
                let selected = if selection.hid.is_required() {
                    select_one("HID controller", &hid_candidates).map(Some)
                } else {
                    select_optional_one("HID controller", &hid_candidates)
                };
                match selected {
                    Ok(Some(device)) => {
                        match hid_control.reopen(&mut hid, &mut hid_state, device.clone()) {
                            Ok(()) => {
                                presentation.information.hid = Some(device.clone());
                                log::info!(
                                    "Reconnecting HID controller: {}",
                                    describe_device(device)
                                );
                            }
                            Err(DeviceCommandSubmitError::NotReady) => {}
                            Err(error) => {
                                return Err(io::Error::other(format!(
                                    "Cannot submit HID reconnection: {error:?}"
                                )));
                            }
                        }
                    }
                    Ok(None) => log::debug!("Waiting for HID controller"),
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        log::warn!("Cannot select HID replacement: {error}");
                    }
                    Err(error) => log::debug!("Waiting for HID controller: {error}"),
                }
            }
            let selected_capture = select_capture(&selection.capture, &capture_candidates);
            let capture_selected = matches!(&selected_capture, Ok(Some(_)));
            if let Ok(Some(device)) = &selected_capture {
                selection.metadata.pair_with(device);
            }
            let metadata_candidates = selection.metadata.candidates(&devices);
            information_status
                .set_presence(Backend::VideoMetadata, !metadata_candidates.is_empty());
            if metadata.is_none() && selection.metadata.is_capture_pairing() && capture_selected {
                metadata = Some(create_metadata_monitor(control, &selection.metadata)?);
                information_status.track(Backend::VideoMetadata);
                information_status
                    .set_presence(Backend::VideoMetadata, !metadata_candidates.is_empty());
            }
            capture_present = capture_selected;
            presentation.information.capture_usb_speed_kbps = match &selected_capture {
                Ok(Some(device)) => device.usb_link_speed_kbps(),
                _ => None,
            };
            capture_usb = match &selected_capture {
                Ok(Some(device)) => {
                    usb_warning.update(Some(device), &mut keyboard);
                    capture::usb_status(Some(device))
                }
                Ok(None) => {
                    usb_warning.update(None, &mut keyboard);
                    capture::usb_status(None)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    usb_warning.update(None, &mut keyboard);
                    capture::usb_status(None)
                }
                Err(_) => ui_status::UsbStatus::Unknown,
            };
            if let Ok(selected) = &selected_capture {
                let identity = selected
                    .as_ref()
                    .map(|device| (device.devnode.clone(), device.usb_link_speed_kbps()));
                if capture_identity != identity {
                    if capture_identity.is_some() || identity.is_some() {
                        corruption.rearmed();
                    }
                    capture_identity = identity;
                }
            }
            if stall_recovery.is_some() {
                match &selected_capture {
                    Ok(Some(device)) => {
                        presentation.information.capture = Some((*device).clone());
                        let path = device.devnode.clone();
                        if capture_path.as_ref() != Some(&path) {
                            log::info!(
                                "Stall recovery: refreshed video capture: {}",
                                describe_device(device)
                            );
                        }
                        capture_path = Some(path);
                        if let Some(stall) = &mut stall_recovery {
                            stall.ready = true;
                        }
                    }
                    Ok(None) => {
                        log::info!(
                            "Stall recovery: video capture not found; deferring to startup recovery"
                        );
                        stall_recovery = None;
                        stall_handover = true;
                        corruption.abort();
                    }
                    Err(error) => {
                        log::warn!("Stall recovery: cannot select video capture: {error}");
                        stall_recovery = None;
                        stall_handover = true;
                        corruption.abort();
                    }
                }
            }
            if capture_failed || capture_path.is_none() {
                match selected_capture {
                    Ok(Some(device)) => {
                        presentation.information.capture = Some(device.clone());
                        let path = device.devnode.clone();
                        capture_path = Some(path.clone());
                        log::info!("Reconnecting video capture: {}", describe_device(device));
                        control.start_playback(path)?;
                    }
                    Ok(None) => {}
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        log::warn!("Cannot select capture replacement: {error}");
                    }
                    Err(error) => log::debug!("Waiting for video capture: {error}"),
                }
            }
            let metadata_needs_open = metadata.is_some()
                && capture_selected
                && (!metadata_device_present || metadata_failed);
            if metadata_needs_open && let Some(metadata) = metadata.as_mut() {
                match select_one("capture metadata", &metadata_candidates) {
                    Ok(device) => match metadata.open(device.clone()) {
                        Ok(()) => {
                            presentation.information.metadata = Some(device.clone());
                            metadata_device_present = true;
                            metadata_open_pending = true;
                            log::info!("Connecting video metadata: {}", describe_device(device));
                        }
                        Err(VideoMetadataSubmitError::QueueFull) => {}
                        Err(error) => {
                            return Err(io::Error::other(format!(
                                "Cannot reconnect metadata: {error:?}"
                            )));
                        }
                    },
                    Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                        log::warn!("Cannot select metadata replacement: {error}");
                    }
                    Err(error) => log::debug!("Waiting for video metadata: {error}"),
                }
            }
            status = metadata
                .as_ref()
                .map_or_else(VideoMetadataStatus::default, |metadata| {
                    metadata.current_status()
                });
        }
        if let Some(scaler) = &mut scaler {
            scaler.poll();
            if let Some(dimensions) = scaler.view.source_dimensions() {
                geometry.update_dimensions(dimensions);
            }
        } else if let Some(latest) = &status.latest {
            geometry.update(latest);
        }
        let scaler_connected = scaler.as_ref().is_some_and(scaler::Control::connected);
        if !scaler_connected
            && keyboard
                .menu()
                .is_some_and(|menu| actions::has_reset_scaler(&menu))
        {
            keyboard.cancel_gestures();
        }
        let video_geometry = geometry.resolve_with_scaler(
            presentation.scale.settings,
            control
                .current_status()
                .and_then(|status| status.capture_dimensions),
            scaler.as_ref().and_then(|scaler| scaler.view.geometry()),
        );
        presentation
            .mouse
            .update_layout(video_rectangle, video_geometry);
        pointer.set_motion_scale(presentation.mouse.motion_scale());
        let playback_status = control.current_status();
        if playback_status.as_ref().is_some_and(|playback| {
            playback.state == PlaybackState::Playing && playback.failure.is_none()
        }) && status.state == VideoMetadataState::Ready
            && !metadata_open_pending
            && hid_control.is_connected(hid_state)
            && scaler.as_ref().is_none_or(|scaler| scaler.connected())
        {
            recovery.recovered();
        }
        let audio_view = audio
            .as_mut()
            .map(|audio| audio.update(control, Instant::now()))
            .transpose()?;
        let audio_state = audio_view.map(|(state, _)| state);
        let audio_deadline = audio_view.and_then(|(_, deadline)| deadline);
        if let Some(audio) = &audio {
            information_status.set_presence(Backend::Audio, audio.source_present());
        }
        let mut capture_update = information::capture_update(playback_status.as_ref());
        let mut capture_reason = playback_status
            .as_ref()
            .and_then(|playback| playback.failure.as_ref())
            .map(information::playback_reason);
        let capture_failed_generic = matches!(
            capture_update,
            StatusUpdate::Settled(UiState::Problem(DeviceFailure::Failed))
        );
        if let Some(access_error) = retained_capture_access(
            capture_failed_generic,
            || {
                capture_path
                    .as_deref()
                    .and_then(crate::hardware::permission_denied)
                    .map(|error| error.to_string())
            },
            &mut capture_access_checked,
            &mut capture_permission_error,
        ) {
            capture_update =
                StatusUpdate::Settled(UiState::Problem(DeviceFailure::PermissionDenied));
            capture_reason = Some(access_error);
        }
        information_status.update_with_reason(
            Backend::VideoCapture,
            capture_update,
            capture_reason,
        );
        let metadata_kind = metadata_failure.as_ref().map(|(failure, _)| *failure);
        let metadata_reason = if status.state == VideoMetadataState::Failed {
            metadata_failure.as_ref().map(|(_, reason)| reason.clone())
        } else {
            None
        };
        information_status.update_with_reason(
            Backend::VideoMetadata,
            information::metadata_update(status.state, metadata_kind),
            metadata_reason,
        );
        let hid_update = hid_control.status_update(hid_state);
        let hid_reason = hid_control.status_reason(hid_state);
        information_status.update_with_reason(Backend::Hid, hid_update, hid_reason);
        if let Some(scaler) = &scaler {
            information_status.update_with_reason(
                Backend::Scaler,
                scaler.status_update(),
                scaler.status_reason(),
            );
        }
        if let Some(audio_status) = audio_state {
            information_status.update(Backend::Audio, information::audio_update(audio_status));
        }
        if playback_status.as_ref().is_some_and(|playback| {
            ui_status::playback_available(playback) && playback.frames != FrameState::Recent
        }) || matches!(capture_usb, ui_status::UsbStatus::BelowPreferred(_))
        {
            information_status.set_tone(Backend::VideoCapture, MenuTone::Attention);
        }
        if status.state == VideoMetadataState::Ready
            && status
                .latest
                .is_some_and(|reading| reading.signal == SignalState::Absent)
        {
            information_status.set_tone(Backend::VideoMetadata, MenuTone::Attention);
        }
        if hid_state == ManagerState::WaitingForTarget {
            information_status.set_tone(Backend::Hid, MenuTone::Attention);
        }
        if scaler.as_ref().is_some_and(|scaler| {
            scaler.signal_present() == Some(false)
                || scaler.is_degraded()
                || (scaler.connected() && !scaler.mapping_available())
        }) {
            information_status.set_tone(Backend::Scaler, MenuTone::Attention);
        }
        if audio_state == Some(ui_status::AudioStatus::Paused) {
            information_status.set_tone(Backend::Audio, MenuTone::Unsupported);
        }
        // State and visibility stay current every iteration; display identities
        // and text are only materialized for the visible panel.
        if information_status.is_visible() {
            information_status.set_device(
                Backend::VideoCapture,
                presentation.information.capture.as_ref().map(|device| {
                    DeviceIdentity::from_device(
                        device,
                        V4lCapture::display_name(device).map(str::to_owned),
                    )
                }),
            );
            information_status.set_device(
                Backend::VideoMetadata,
                presentation.information.metadata.as_ref().map(|device| {
                    DeviceIdentity::from_device(
                        device,
                        Ms21xxMetadata::display_name(device).map(str::to_owned),
                    )
                }),
            );
            information_status.set_device(
                Backend::Hid,
                presentation.information.hid.as_ref().map(|device| {
                    DeviceIdentity::from_device(
                        device,
                        Ch9329HidTransport::display_name(device).map(str::to_owned),
                    )
                }),
            );
            information_status.set_device(
                Backend::Scaler,
                scaler.as_ref().map(|scaler| {
                    DeviceIdentity::from_device(scaler.device(), scaler.display_name())
                }),
            );
            information_status.set_device(
                Backend::Audio,
                audio.as_ref().map(|audio| {
                    let source = audio.source();
                    DeviceIdentity {
                        path: None,
                        usb_id: source.usb_id(),
                        name: source.description.clone(),
                    }
                }),
            );
            information_status.set_info(
                Backend::VideoCapture,
                information::capture_info(
                    playback_status.as_ref(),
                    presentation.information.capture_usb_speed_kbps,
                    presentation
                        .information
                        .capture
                        .as_ref()
                        .and_then(V4lCapture::preferred_usb_link_speed_kbps),
                ),
            );
            information_status
                .set_info(Backend::VideoMetadata, information::metadata_info(&status));
            information_status.set_info(Backend::Hid, information::hid_info(hid_state));
            if let Some(scaler) = &scaler {
                information_status.set_info(Backend::Scaler, scaler.status_lines());
            }
            information_status.set_info(Backend::Audio, information::audio_info(audio_state));
        }
        information_panel.sync(&mut information_status, &mut keyboard);
        let mut ui_status = UiStatus::from_video(playback_status.as_ref(), &status);
        ui_status.audio = audio_state;
        if let Some(scaler) = &scaler {
            scaler
                .view
                .apply_ui(&mut ui_status, &status, playback_status.as_ref());
        }
        ui_status.usb = capture_usb;
        ui_status.capture_present = capture_present;
        ui_status.resolve_capture_problem(playback_status.as_ref());
        cancel_inactive_pointer(
            &mut pointer,
            &keyboard,
            input_mode,
            &input_capture,
            &mut hid,
            &mut hid_state,
        );
        if let Some(outcome) = hid.poll_paste(hid_state, Instant::now()) {
            let message = match outcome {
                paste::Outcome::Complete { replaced, marker } => {
                    if replaced == 0 {
                        "Paste complete".to_owned()
                    } else {
                        let marker = marker
                            .map(crate::text_input::Replacement::label)
                            .unwrap_or("?");
                        format!("Paste complete: {replaced} replaced by `{marker}`")
                    }
                }
                paste::Outcome::Cancelled => "Paste cancelled".to_owned(),
                paste::Outcome::Failed(error) => {
                    if hid_state == ManagerState::Ready {
                        check_hid_input(hid.release_all(), &mut hid_state);
                    }
                    log::warn!("Paste stopped: {error}");
                    "Paste stopped: HID error".to_owned()
                }
            };
            check_hid_input(
                hid.set_key_delay_enabled(input_capture.active_id().is_none()),
                &mut hid_state,
            );
            presentation.osd.message(message, Instant::now());
        }
        let paste_deadline = hid.paste.deadline();
        let jiggler_deadline = poll_jiggler(
            &mut hid,
            &mut hid_state,
            &keyboard,
            &pointer,
            Instant::now(),
        );
        sync_input_capture(
            &mut input_capture,
            &mut input_mode,
            control,
            &mut hid,
            &mut hid_state,
        );
        ui_status.mouse = pointer.status;
        ui_status.keyboard = keyboard.status();
        ui_status.keyboard_leds = hid_control.keyboard_leds(hid_state);
        (ui_status.host, ui_status.target) = hid::indicators(hid_state);
        ui_status.input_suspended = hid.is_suspended();
        ui_status.jiggler_enabled = hid.jiggler.is_enabled();
        ui_status.show_local_mouse_cursor = presentation.show_local_mouse_cursor || hid_disabled;
        presentation.paste.discard_if_hidden(&keyboard);
        ui_status.show_abs_mouse_area = presentation
            .scale
            .panel
            .is_visible(keyboard.menu().as_ref());
        ui_status.menu = keyboard.menu().map(|menu| {
            let menu = information_panel.present(menu, &information_status);
            let menu = presentation.scale.present(
                menu,
                video_geometry,
                scaler
                    .as_ref()
                    .map(|scaler| (scaler.view.model(), scaler.view.geometry_status())),
            );
            let menu = presentation.mouse.present(menu);
            presentation
                .osd
                .annotate_menu(menu)
                .with_checks(|action| match action {
                    actions::Action::Command(actions::Command::ToggleInputSuspension) => {
                        Some(hid.is_suspended())
                    }
                    actions::Action::Command(actions::Command::ToggleJiggler) => {
                        Some(hid.jiggler.is_enabled())
                    }
                    actions::Action::Command(actions::Command::ToggleAudioPause) => {
                        Some(audio.as_ref().is_some_and(audio::Control::paused))
                    }
                    actions::Action::Command(actions::Command::ToggleLocalMouseCursor) => {
                        Some(presentation.show_local_mouse_cursor)
                    }
                    actions::Action::Command(actions::Command::ToggleWin98Workaround) => {
                        Some(pointer.win98_workaround())
                    }
                    _ => None,
                })
        });
        ui_status.input_mode =
            input_capture.mode_status(input_mode, hid_state == ManagerState::Ready);
        let keep_osd_visible = osd::keep_visible(&ui_status);
        let presentation_now = Instant::now();
        let paste_progress = hid.paste.progress();
        ui_status.osd = presentation.osd.update(
            presentation_now,
            &ui_status,
            keep_osd_visible,
            paste_progress
                .as_deref()
                .or_else(|| keyboard.passthrough_prompt()),
        );
        control.present(ui_status, video_geometry);
        let timeout = recovery.update(
            Instant::now(),
            capture_needs_recovery(playback_status.as_ref())
                || (!capture_disabled && capture_path.is_none())
                || (metadata.is_some() && !metadata_device_present)
                || (metadata_failed && !metadata_open_pending)
                || hid_control.needs_recovery(hid_state)
                || scaler
                    .as_ref()
                    .is_some_and(|scaler| scaler.needs_recovery())
                || stall_recovery.as_ref().is_some_and(|stall| !stall.ready),
        )?;
        let corruption_wait =
            corruption_deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let keyboard_wait = keyboard
            .deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let osd_wait = presentation
            .osd
            .deadline(presentation_now, keep_osd_visible)
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let capture_wait = input_capture
            .deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let target_wait =
            target_deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let jiggler_wait =
            jiggler_deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let audio_wait =
            audio_deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        control.wait(
            timeout
                .into_iter()
                .chain(corruption_wait)
                .chain(keyboard_wait)
                .chain(osd_wait)
                .chain(capture_wait)
                .chain(target_wait)
                .chain(jiggler_wait)
                .chain(audio_wait)
                .chain(
                    paste_deadline
                        .map(|deadline| deadline.saturating_duration_since(Instant::now())),
                )
                .min(),
        )?;
    })();
    // These joins run on control, independently of native playback teardown.
    if let Some(audio) = &audio {
        audio.request_shutdown();
    }
    hid.request_shutdown();
    if let Some(metadata) = &mut metadata {
        metadata.request_shutdown();
    }
    if let Some(scaler) = &mut scaler {
        scaler.request_shutdown();
    }
    recovery.shutdown();
    drop(hid);
    drop(metadata);
    drop(scaler);
    match result {
        // Window closing may race an otherwise valid playback start request.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe && control.is_closing() => Ok(()),
        result => result,
    }
}

fn apply_capture_effect(
    effect: input_capture::Effect,
    control: &ApplicationSide,
    keyboard: &mut keyboard::Keyboard,
    pointer: &mut pointer::Pointer,
    osd: &mut osd::Osd,
    hid: &mut target_input::TargetInput<impl HidManager>,
    hid_state: &mut ManagerState,
) -> Option<ui_status::InputMode> {
    let capture_now = Instant::now();
    match effect {
        input_capture::Effect::Activated => {
            log::info!(
                "Relative input capture active (pointer locked, keyboard shortcuts inhibited)"
            );
            osd.message("Input Mode: relative", capture_now);
            check_hid_input(hid.set_key_delay_enabled(false), hid_state);
            None
        }
        input_capture::Effect::Fallback { request, reason } => {
            keyboard.cancel_gestures();
            pointer.clear();
            // Native focus/capture changes must not neutralize paste-owned
            // modifier holds. Paste starts neutral and suppresses user input.
            if !hid.paste.is_active() {
                check_hid_input(hid.release_all(), hid_state);
                check_hid_input(hid.set_key_delay_enabled(true), hid_state);
            }
            control.request_capture(request);
            log::info!("Relative input capture ended: {reason:?}; using absolute mode");
            osd.message("Input Mode: absolute", capture_now);
            Some(ui_status::InputMode::Absolute)
        }
    }
}

fn sync_input_capture(
    capture: &mut input_capture::Control,
    mode: &mut ui_status::InputMode,
    control: &ApplicationSide,
    hid: &mut target_input::TargetInput<impl HidManager>,
    hid_state: &mut ManagerState,
) {
    if *hid_state != ManagerState::Ready {
        *mode = ui_status::InputMode::Absolute;
    }
    if let Some(request) = capture.select(*mode, Instant::now()) {
        if *mode == ui_status::InputMode::Absolute && !hid.paste.is_active() {
            check_hid_input(hid.set_key_delay_enabled(true), hid_state);
        }
        control.request_capture(request);
    }
}

fn handle_keyboard_input(
    event: keyboard::KeyboardEvent,
    keyboard: &mut keyboard::Keyboard,
    input_mode: &mut ui_status::InputMode,
    hid: &mut target_input::TargetInput<impl HidManager>,
    now: Instant,
) -> Vec<keyboard::Effect> {
    if matches!(event, keyboard::KeyboardEvent::Key { .. }) {
        hid.jiggler.activity(now);
    }
    if matches!(
        event,
        keyboard::KeyboardEvent::Leave(_) | keyboard::KeyboardEvent::Overflow
    ) {
        *input_mode = ui_status::InputMode::Absolute;
    }
    if !hid.paste.is_active() {
        return keyboard.handle(event, now);
    }
    if matches!(
        event,
        keyboard::KeyboardEvent::Key {
            key,
            state: crate::hid_input::ButtonState::Pressed,
            ..
        } if key == crate::hid_key::HidKey::Escape || key == keyboard.prefix()
    ) || matches!(event, keyboard::KeyboardEvent::Overflow)
    {
        hid.cancel_paste(now);
    }
    // Focus changes update physical bookkeeping but cannot release generated
    // holds or cancel the paste. Native capture is reconciled independently.
    keyboard.suppress(event, now);
    Vec::new()
}

fn apply_reset_effects<M: HidManager>(
    effects: Vec<keyboard::Effect>,
    mut reset: ResetContext<'_, M>,
) -> Vec<keyboard::Effect> {
    let mut remaining = Vec::with_capacity(effects.len());
    for effect in effects {
        match effect {
            keyboard::Effect::Command(actions::Command::ShowReset) => {
                reset
                    .keyboard
                    .show_menu(actions::reset_menu(reset.scaler_connected));
            }
            keyboard::Effect::Command(actions::Command::ResetVideo) => {
                let now = Instant::now();
                match reset.control.stop_playback() {
                    Ok(()) => {
                        reset.corruption.rearmed();
                        *reset.stall_recovery = None;
                        *reset.stall_handover = false;
                        *reset.video_pending = true;
                        log::info!("Resetting video capture");
                        reset.presentation.osd.message("Resetting video", now);
                    }
                    Err(error) => {
                        log::warn!("Cannot reset video capture: {error}");
                        reset
                            .presentation
                            .osd
                            .message("Cannot reset video capture", now);
                    }
                }
            }
            keyboard::Effect::Command(actions::Command::ResetHid) => {
                let now = Instant::now();
                if !reset.hid_control.is_connected(*reset.hid_state) {
                    log::warn!("Cannot reset HID: controller is not ready");
                    reset
                        .presentation
                        .osd
                        .message("Cannot reset HID: not ready", now);
                } else if let Some(device) = reset.presentation.information.hid.clone() {
                    match reset.hid_control.reset(reset.hid, reset.hid_state, device) {
                        Ok(()) => {
                            log::info!("Resetting HID controller");
                            reset.presentation.osd.message("Resetting HID", now);
                        }
                        Err(error) => {
                            log::warn!("Cannot reset HID controller: {error:?}");
                            reset.presentation.osd.message("Cannot reset HID", now);
                        }
                    }
                } else {
                    log::warn!("Cannot reset HID: controller endpoint is unknown");
                    reset.presentation.osd.message("Cannot reset HID", now);
                }
            }
            keyboard::Effect::Command(actions::Command::ResetScaler) => {
                let now = Instant::now();
                match reset.scaler.as_mut() {
                    Some(scaler) if reset.scaler_connected => match scaler.reset() {
                        Ok(()) => {
                            log::info!("Resetting scaler control connection");
                            reset.presentation.osd.message("Resetting scaler", now);
                        }
                        Err(error) => {
                            log::warn!("Cannot reset scaler: {error:?}");
                            reset.presentation.osd.message("Cannot reset scaler", now);
                        }
                    },
                    _ => {
                        log::warn!("Cannot reset scaler: not connected");
                        reset
                            .presentation
                            .osd
                            .message("Cannot reset scaler: not connected", now);
                    }
                }
            }
            other => remaining.push(other),
        }
    }
    remaining
}

fn apply_keyboard_effects(
    effects: Vec<keyboard::Effect>,
    control: &ApplicationSide,
    input_mode: &mut ui_status::InputMode,
    presentation: &mut Presentation,
    hid: &mut target_input::TargetInput<impl HidManager>,
    hid_state: &mut ManagerState,
    pointer: &mut pointer::Pointer,
) -> Option<Arc<actions::ActionMenu>> {
    let mut menu = None;
    for effect in effects {
        let previous_scale = presentation.scale.settings;
        let result = match effect {
            keyboard::Effect::Command(
                actions::Command::ShowReset
                | actions::Command::ResetVideo
                | actions::Command::ResetHid
                | actions::Command::ResetScaler,
            ) => unreachable!("reset effects are applied before keyboard effects"),
            keyboard::Effect::Command(actions::Command::ShowInformation) => {
                unreachable!("information effect is applied before keyboard effects")
            }
            keyboard::Effect::Command(actions::Command::PasteText) => {
                control.request_clipboard(paste::PasteMode::Text);
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::PasteSerialNumber) => {
                control.request_clipboard(paste::PasteMode::SerialNumber);
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::SelectPasteReplacement {
                request,
                replacement,
            }) => {
                match presentation.paste.select_replacement(request, replacement) {
                    Ok(new_menu) => menu = Some(new_menu),
                    Err(error) => log::warn!("Cannot select paste replacement: {error}"),
                }
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ConfirmPaste {
                request,
                layout,
                replacement,
            }) => {
                match presentation.paste.confirm(request, layout, replacement) {
                    Ok(plan) if *hid_state == ManagerState::Ready => {
                        let characters = plan.characters();
                        let replaced = plan.replaced;
                        log::info!(
                            "Pasting {characters} characters using {:?} ({replaced} replaced)",
                            plan.layout
                        );
                        pointer.clear();
                        if replaced > 0 {
                            let marker = replacement
                                .map(crate::text_input::Replacement::label)
                                .unwrap_or("?");
                            presentation.osd.message(
                                format!(
                                    "Pasting with {replaced} character(s) replaced by `{marker}`"
                                ),
                                Instant::now(),
                            );
                        }
                        if let Err(error) = hid.start_paste(plan, Instant::now()) {
                            log::warn!("Cannot start paste: {error}");
                            check_hid_input(
                                hid.set_key_delay_enabled(
                                    *input_mode == ui_status::InputMode::Absolute,
                                ),
                                hid_state,
                            );
                            presentation
                                .osd
                                .message("Cannot start paste", Instant::now());
                        }
                    }
                    Ok(_) => presentation
                        .osd
                        .message("Cannot paste: HID unavailable", Instant::now()),
                    Err(error) => {
                        log::warn!("Cannot confirm paste: {error}");
                        presentation
                            .osd
                            .message(format!("Cannot paste: {error}"), Instant::now());
                    }
                }
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ShowScale) => {
                presentation.scale.panel.request();
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ShowMouse) => {
                presentation.mouse.panel.request();
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::SetAspect(aspect)) => {
                presentation.scale.set_aspect(aspect);
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ToggleScaleToAspect) => {
                presentation.scale.toggle_scaling();
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ToggleMouseAutoScale) => {
                presentation.mouse.toggle_auto();
                pointer.set_motion_scale(presentation.mouse.motion_scale());
                presentation.mouse.panel.request();
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::SetMouseSensitivity(index)) => {
                presentation.mouse.set_sensitivity(index);
                pointer.set_motion_scale(presentation.mouse.motion_scale());
                presentation.mouse.panel.request();
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ToggleWin98Workaround) => {
                pointer.toggle_win98_workaround();
                let enabled = pointer.win98_workaround();
                log::info!(
                    "Windows 98 absolute HID fix: {}",
                    if enabled { "enabled" } else { "disabled" }
                );
                presentation.osd.message(
                    if enabled {
                        "Windows 98 absolute HID fix enabled"
                    } else {
                        "Windows 98 absolute HID fix disabled"
                    },
                    Instant::now(),
                );
                presentation.mouse.panel.request();
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ToggleFullscreen) => {
                log::info!("Fullscreen toggle requested");
                control.toggle_fullscreen();
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ToggleInputMode) => {
                input_mode.toggle();
                log::info!("Selected input mode: {input_mode:?}");
                let message = match input_mode {
                    ui_status::InputMode::Absolute => "Input Mode: absolute",
                    ui_status::InputMode::Relative => "Input Mode: relative",
                };
                presentation.osd.message(message, Instant::now());
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ToggleOsd) => {
                presentation.osd.toggle_always_visible(Instant::now());
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ToggleOsdDetails) => {
                presentation.osd.toggle_details(Instant::now());
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ToggleInputSuspension) => {
                let result = hid.toggle_suspended();
                pointer.clear();
                let message = if hid.is_suspended() {
                    "Input suspended"
                } else {
                    "Input resumed"
                };
                log::info!("{message}");
                presentation.osd.message(message, Instant::now());
                result
            }
            keyboard::Effect::Command(actions::Command::ToggleLocalMouseCursor) => {
                presentation.show_local_mouse_cursor = !presentation.show_local_mouse_cursor;
                presentation.osd.message(
                    if presentation.show_local_mouse_cursor {
                        "Local mouse cursor: shown"
                    } else {
                        "Local mouse cursor: hidden over video"
                    },
                    Instant::now(),
                );
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ToggleJiggler) => {
                hid.jiggler.toggle();
                let message = if hid.jiggler.is_enabled() {
                    "Mouse jiggler enabled"
                } else {
                    "Mouse jiggler disabled"
                };
                log::info!("{message}");
                presentation.osd.message(message, Instant::now());
                Ok(())
            }
            keyboard::Effect::Command(actions::Command::ToggleAudioPause) => {
                // Handled by the control loop, which owns audio playback.
                Ok(())
            }
            keyboard::Effect::Forward {
                keyboard,
                key,
                state,
            } => {
                log::debug!("Target-directed keyboard event: {keyboard:?} {key:?} {state:?}");
                if *hid_state == ManagerState::Ready {
                    hid.submit_user_input(InputEvent::Key { key, state })
                } else {
                    Ok(()) // Unavailable input is discarded, never retained for recovery.
                }
            }
            keyboard::Effect::ReleaseAll => {
                pointer.clear();
                hid.release_all()
            }
        };
        check_hid_input(result, hid_state);
        if presentation.scale.settings != previous_scale && *hid_state == ManagerState::Ready {
            // Scale changes are local menu actions, with user input paused.
            // An ordered neutralization clears old wheel fractions and keeps
            // the output worker from merging motion across the setting change.
            check_hid_input(hid.release_all(), hid_state);
        }
    }
    menu
}

fn poll_jiggler(
    hid: &mut target_input::TargetInput<impl HidManager>,
    state: &mut ManagerState,
    keyboard: &keyboard::Keyboard,
    pointer: &pointer::Pointer,
    now: Instant,
) -> Option<Instant> {
    let can_run = *state == ManagerState::Ready
        && !hid.paste.is_active()
        && !keyboard.has_held_keys()
        && !pointer.has_held_buttons();
    if let Some(event) = hid.jiggler.update(now, can_run) {
        log::debug!("Mouse jiggler movement: {event:?}");
        check_hid_input(hid.submit_input(event), state);
        if *state != ManagerState::Ready {
            hid.jiggler.update(now, false);
        }
    }
    hid.jiggler.deadline()
}

fn check_hid_input(
    result: Result<(), crate::hid_manager::InputSubmitError>,
    state: &mut ManagerState,
) {
    if let Err(error) = result {
        log::warn!("Cannot submit HID input: {error:?}");
        *state = ManagerState::Failed;
    }
}

fn apply_pointer_event(
    event: pointer::PointerEvent,
    pointer: &mut pointer::Pointer,
    keyboard: &keyboard::Keyboard,
    mode: ui_status::InputMode,
    capture: &input_capture::Control,
    hid: &mut target_input::TargetInput<impl HidManager>,
    state: &mut ManagerState,
) {
    let events = pointer.handle(
        event,
        pointer_forwarding(*state, keyboard, mode, capture, hid.user_input_blocked()),
    );
    submit_pointer_events(events, pointer, hid, state);
}

fn cancel_inactive_pointer(
    pointer: &mut pointer::Pointer,
    keyboard: &keyboard::Keyboard,
    mode: ui_status::InputMode,
    capture: &input_capture::Control,
    hid: &mut target_input::TargetInput<impl HidManager>,
    state: &mut ManagerState,
) {
    if *state != ManagerState::Ready {
        pointer.clear();
    } else {
        submit_pointer_events(
            pointer.select(pointer_forwarding(
                *state,
                keyboard,
                mode,
                capture,
                hid.user_input_blocked(),
            )),
            pointer,
            hid,
            state,
        );
    }
}

fn submit_pointer_events(
    events: Vec<InputEvent>,
    pointer: &mut pointer::Pointer,
    hid: &mut target_input::TargetInput<impl HidManager>,
    state: &mut ManagerState,
) {
    for event in events {
        if *state != ManagerState::Ready {
            break;
        }
        check_hid_input(hid.submit_user_input(event), state);
    }
    if *state != ManagerState::Ready {
        pointer.clear();
    }
}

fn pointer_forwarding(
    state: ManagerState,
    keyboard: &keyboard::Keyboard,
    mode: ui_status::InputMode,
    capture: &input_capture::Control,
    suspended: bool,
) -> pointer::Forwarding {
    if suspended || state != ManagerState::Ready {
        return pointer::Forwarding::Disabled;
    }
    match mode {
        ui_status::InputMode::Absolute => pointer::Forwarding::Absolute,
        ui_status::InputMode::Relative if keyboard.has_focus() => capture
            .active_id()
            .map_or(pointer::Forwarding::Disabled, pointer::Forwarding::Relative),
        ui_status::InputMode::Relative => pointer::Forwarding::Disabled,
    }
}

/// Application control for the standalone playback entry point.
pub(crate) fn run_playback(
    prepare_capture: impl FnOnce() -> io::Result<CaptureConfig> + Send + 'static,
) -> io::Result<()> {
    let mut prepare_capture = Some(prepare_capture);
    let metadata = VideoMetadataStatus::default();
    crate::ui::run_with(move |viewer| {
        if let Some(prepare) = prepare_capture.take() {
            viewer.start(prepare)?;
        }
        viewer.set_status(UiStatus::from_video(
            viewer.current_status().as_ref(),
            &metadata,
        ));
        Ok(None)
    })
}

fn capture_needs_recovery(status: Option<&PlaybackStatus>) -> bool {
    // Requery capabilities on each attempt: a currently unsupported mode can
    // become usable after reconnect. Teardown must finish before replacement.
    status.is_some_and(|status| {
        status.state == PlaybackState::Stopped
            && matches!(
                &status.failure,
                Some(PlaybackFailure::Startup { .. } | PlaybackFailure::Disconnected(_))
            )
    })
}

fn poll_video_reset(
    pending: &mut bool,
    control: &mut ApplicationSide,
    capture_path: Option<&std::path::Path>,
    osd: &mut osd::Osd,
) {
    if !*pending {
        return;
    }
    if control
        .current_status()
        .is_some_and(|status| status.state != PlaybackState::Stopped)
    {
        return;
    }
    let Some(path) = capture_path else {
        *pending = false;
        log::warn!("Cannot reset video capture: no capture path available");
        osd.message("Cannot reset video capture", Instant::now());
        return;
    };
    match control.start_playback(path.to_path_buf()) {
        Ok(()) => {
            *pending = false;
            log::info!("Restarting video capture after reset: {}", path.display());
        }
        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
        Err(error) => {
            *pending = false;
            log::warn!("Cannot restart video capture after reset: {error}");
            osd.message("Cannot reset video capture", Instant::now());
        }
    }
}

/// Selected endpoint metadata, not opened connections or verified readiness.
#[derive(Debug)]
struct StartupDevices<'a> {
    hid: Option<&'a Device>,
    metadata: Option<&'a Device>,
    capture: Option<&'a Device>,
    scaler: Option<&'a Device>,
}

struct SelectionState {
    capture: Selector,
    metadata: MetadataSelection,
    hid: HidSelection,
    scaler: ScalerSelection,
}

fn non_usb_follow_error(
    role: DeviceRole,
    spec: Option<&DeviceSpec>,
    devices: &[Device],
) -> Option<io::Error> {
    let DeviceSpec::Follow(path) = spec? else {
        return None;
    };
    let device = devices.iter().find(|device| {
        device.subsystem == role.subsystem() && path_matches(&device.devnode, path)
    })?;
    if device.usb.is_some() {
        return None;
    }
    Some(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "Cannot follow {} endpoint {} because it has no USB identity; use a sticky /dev/... path instead",
            role.label(),
            path.display()
        ),
    ))
}

fn select_startup_devices<'a>(
    devices: &'a [Device],
    capture_selector: &mut Selector,
    selection: &SelectionConfig,
) -> io::Result<(
    StartupDevices<'a>,
    MetadataSelection,
    HidSelection,
    ScalerSelection,
)> {
    let specs = [
        (
            DeviceRole::Capture,
            match &selection.capture {
                CaptureSpec::Device(spec) => Some(spec),
                _ => None,
            },
        ),
        (
            DeviceRole::Metadata,
            match &selection.metadata {
                MetadataSpec::Device(spec) => Some(spec),
                _ => None,
            },
        ),
        (
            DeviceRole::Hid,
            match &selection.hid {
                HidSpec::Device(spec) => Some(spec),
                _ => None,
            },
        ),
        (
            DeviceRole::Scaler,
            match &selection.scaler {
                ScalerSpec::Device(spec) => Some(spec),
                _ => None,
            },
        ),
    ];
    for (role, spec) in specs {
        if let Some(error) = non_usb_follow_error(role, spec, devices) {
            return Err(error);
        }
    }

    let mut hid_selection = HidSelection::new(
        &selection.hid,
        selection.hid_protocol,
        selection.hid_baud_rate,
    );
    let hid = if hid_selection.is_disabled() {
        log::info!("HID controller: disabled");
        None
    } else {
        let controllers = hid_selection.candidates(devices);
        log_candidates("HID controller", &controllers);
        if hid_selection.is_required() {
            match select_one("HID controller", &controllers) {
                Ok(device) => Some(device),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if let HidSpec::Device(spec) = &selection.hid
                        && let Some(error) = wrong_subsystem_error(DeviceRole::Hid, spec, devices)
                    {
                        return Err(error);
                    }
                    if selection.hid_protocol.is_none()
                        && !matches!(selection.hid, HidSpec::Device(DeviceSpec::Auto))
                        && let Some(device) = hid_selection.first_unsupported_match(devices)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!(
                                "Unsupported HID controller endpoint: {}; pass \"--hid-protocol\" with a known protocol or \"--hid none\" to disable HID",
                                describe_device(device)
                            ),
                        ));
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "No matching HID controller endpoint. Pass \"--hid none\" to disable HID or choose an explicit \"--hid\" spec.",
                    ));
                }
                Err(error) => return Err(error),
            }
        } else {
            select_optional_one("HID controller", &controllers)?
        }
    };
    let captures = capture_selector.candidates(devices);

    log_candidates("V4L capture", &captures);

    let capture = match select_capture(capture_selector, &captures) {
        Ok(capture) => capture,
        Err(error) => {
            if let Some(error) =
                wrong_subsystem_error(DeviceRole::Capture, capture_selector.spec(), devices)
            {
                return Err(error);
            }
            return Err(error);
        }
    };
    let metadata_spec = match (&selection.capture, &selection.metadata) {
        (CaptureSpec::None, MetadataSpec::Capture) => MetadataSpec::None,
        (_, spec) => spec.clone(),
    };
    let mut metadata_selection =
        MetadataSelection::new(&metadata_spec, capture, selection.metadata_protocol);
    let metadata = if metadata_selection.is_disabled() {
        log::info!("Capture metadata: disabled");
        if selection.metadata_protocol.is_some() {
            log::warn!("Metadata protocol override ignored because metadata is disabled");
        }
        None
    } else {
        let metadata_devices = metadata_selection.candidates(devices);
        log_candidates("Capture metadata", &metadata_devices);
        if metadata_selection.is_required() {
            match select_one("capture metadata", &metadata_devices) {
                Ok(metadata) => Some(metadata),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    if let MetadataSpec::Device(spec) = &selection.metadata
                        && let Some(error) =
                            wrong_subsystem_error(DeviceRole::Metadata, spec, devices)
                    {
                        return Err(error);
                    }
                    if selection.metadata_protocol.is_none()
                        && !matches!(selection.metadata, MetadataSpec::Device(DeviceSpec::Auto))
                        && let Some(device) = metadata_selection.first_unsupported_match(devices)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!(
                                "Unsupported capture metadata endpoint: {}; pass \"--metadata-protocol\" with a known protocol or \"--metadata none\" to disable metadata",
                                describe_device(device)
                            ),
                        ));
                    }
                    let detail = match (&selection.metadata, capture) {
                        (MetadataSpec::Capture, Some(capture)) => format!(
                            "No supported capture metadata endpoint for capture {}. ",
                            describe_device(capture)
                        ),
                        _ => "No matching capture metadata endpoint. ".into(),
                    };
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "{detail}Pass \"--metadata none\" to disable metadata or choose an explicit \"--metadata\" spec."
                        ),
                    ));
                }
                Err(error) => return Err(error),
            }
        } else {
            select_optional_one("capture metadata", &metadata_devices)?
        }
    };
    let mut scaler_selection = ScalerSelection::new(
        &selection.scaler,
        selection.scaler_protocol,
        selection.scaler_baud_rate,
    );
    let scaler = if scaler_selection.is_disabled() {
        log::info!("Scaler: disabled");
        None
    } else {
        let scalers = scaler_selection.candidates(devices);
        log_candidates("Scaler", &scalers);
        match select_optional_one("Extron scaler", &scalers) {
            Ok(Some(device)) => Some(device),
            Ok(None) if !scaler_selection.is_required() => None,
            Ok(None) => {
                if let ScalerSpec::Device(spec) = &selection.scaler {
                    if let Some(error) = wrong_subsystem_error(DeviceRole::Scaler, spec, devices) {
                        return Err(error);
                    }
                    if selection.scaler_protocol.is_none()
                        && let Some(device) = scaler_selection.first_unsupported_match(devices)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::Unsupported,
                            format!(
                                "Unsupported Extron scaler endpoint: {}; pass \"--scaler-protocol\" with a known protocol or \"--scaler none\" to disable the scaler",
                                describe_device(device)
                            ),
                        ));
                    }
                }
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "No matching Extron scaler endpoint. Pass \"--scaler none\" to disable the scaler or choose an explicit \"--scaler\" spec.",
                ));
            }
            Err(error) => {
                if scalers.is_empty()
                    && let ScalerSpec::Device(spec) = &selection.scaler
                    && let Some(error) = wrong_subsystem_error(DeviceRole::Scaler, spec, devices)
                {
                    return Err(error);
                }
                if scalers.is_empty()
                    && selection.scaler_protocol.is_none()
                    && let ScalerSpec::Device(_) = &selection.scaler
                    && let Some(device) = scaler_selection.first_unsupported_match(devices)
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "Unsupported Extron scaler endpoint: {}; pass \"--scaler-protocol\" with a known protocol or \"--scaler none\" to disable the scaler",
                            describe_device(device)
                        ),
                    ));
                }
                return Err(error);
            }
        }
    };

    Ok((
        StartupDevices {
            hid,
            metadata,
            capture,
            scaler,
        },
        metadata_selection,
        hid_selection,
        scaler_selection,
    ))
}

fn select_one<'a>(role: &str, candidates: &[&'a Device]) -> io::Result<&'a Device> {
    select_optional_one(role, candidates)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("No {role} endpoint found")))
}

fn select_optional_one<'a>(
    role: &str,
    candidates: &[&'a Device],
) -> io::Result<Option<&'a Device>> {
    match candidates {
        [] => Ok(None),
        [device] => Ok(Some(device)),
        _ => {
            let paths = candidates
                .iter()
                .map(|device| device.devnode.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Ambiguous {role}: expected at most one endpoint, found {}: {paths}",
                    candidates.len(),
                ),
            ))
        }
    }
}

fn select_capture<'a>(
    selector: &Selector,
    candidates: &[&'a Device],
) -> io::Result<Option<&'a Device>> {
    if selector.is_required() {
        select_one("video capture", candidates).map(Some)
    } else {
        select_optional_one("video capture", candidates)
    }
}

fn log_candidates(label: &str, devices: &[&Device]) {
    log::info!("{label}: {} candidate(s)", devices.len());
    for device in devices {
        match device.usb_id() {
            Some(usb_id) => log::info!(
                "{label}: {} ({:04x}:{:04x})",
                device.devnode.display(),
                usb_id.vendor_id,
                usb_id.product_id,
            ),
            None => log::info!("{label}: {}", device.devnode.display()),
        }
    }
}

fn describe_device(device: &Device) -> String {
    let path = device.devnode.display();
    match (device.usb_id(), &device.name) {
        (Some(usb_id), Some(name)) => format!(
            "{path} (0x{:04x}:0x{:04x}, {name})",
            usb_id.vendor_id, usb_id.product_id
        ),
        (Some(usb_id), None) => format!(
            "{path} (0x{:04x}:0x{:04x})",
            usb_id.vendor_id, usb_id.product_id
        ),
        (None, Some(name)) => format!("{path} ({name})"),
        (None, None) => path.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::capture_needs_recovery;
    use crate::device::{Device, Subsystem, UsbId, UsbIdentity};
    use std::io;
    use std::path::Path;
    use wayland_video::{FrameState, PlaybackFailure, PlaybackState, PlaybackStatus};

    use super::{
        actions, apply_keyboard_effects, apply_pointer_event, information::DeviceStatus, keyboard,
        osd, pointer, poll_video_reset, retained_capture_access, take_audio_pause_effect,
        take_information_effect, target_down_edge, ui_bridge, ui_status,
    };
    use crate::hid_input::{ButtonState, InputEvent};
    use crate::hid_key::HidKey;
    use crate::hid_manager::{HidManager, InputSubmitError};
    use crate::hid_output_queue::{
        DeviceCommand, DeviceCommandId, DeviceCommandSubmitError, ManagerNotification, ManagerState,
    };
    use crate::selection::{
        CaptureSpec, DeviceRole, DeviceSpec, HidSpec, MetadataSpec, ScalerSpec, Selector,
    };
    use std::time::Instant;

    #[test]
    fn audio_pause_effect_is_consumed_before_keyboard_effects() {
        let pause = keyboard::Effect::Command(actions::Command::ToggleAudioPause);
        let (effects, toggled) = take_audio_pause_effect(vec![pause]);
        assert!(toggled);
        assert!(effects.is_empty());

        let (effects, toggled) = take_audio_pause_effect(Vec::new());
        assert!(!toggled);
        assert!(effects.is_empty());
    }

    #[test]
    fn capture_permission_probe_is_retained_for_the_failure_cycle() {
        use std::cell::Cell;

        let calls = Cell::new(0);
        let probe = || {
            calls.set(calls.get() + 1);
            Some("denied".to_owned())
        };
        let mut checked = false;
        let mut error = None;

        assert_eq!(
            retained_capture_access(true, probe, &mut checked, &mut error).as_deref(),
            Some("denied")
        );
        assert_eq!(calls.get(), 1);

        assert_eq!(
            retained_capture_access(true, probe, &mut checked, &mut error).as_deref(),
            Some("denied")
        );
        assert_eq!(calls.get(), 1);

        assert_eq!(
            retained_capture_access(false, probe, &mut checked, &mut error),
            None
        );
        assert!(!checked);
        assert_eq!(error, None);

        assert_eq!(
            retained_capture_access(true, probe, &mut checked, &mut error).as_deref(),
            Some("denied")
        );
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn information_effect_is_consumed_before_keyboard_effects() {
        let show = keyboard::Effect::Command(actions::Command::ShowInformation);
        let (effects, requested) = take_information_effect(vec![show]);
        assert!(requested);
        assert!(effects.is_empty());

        let (effects, requested) = take_information_effect(Vec::new());
        assert!(!requested);
        assert!(effects.is_empty());
    }

    #[test]
    fn target_down_edge_only_tracks_a_ready_controller_losing_its_target() {
        assert!(target_down_edge(
            ManagerState::Ready,
            ManagerState::WaitingForTarget
        ));
        for (previous, current) in [
            (ManagerState::Closed, ManagerState::WaitingForTarget),
            (ManagerState::Opening, ManagerState::WaitingForTarget),
            (ManagerState::WaitingForTarget, ManagerState::Ready),
            (ManagerState::Ready, ManagerState::Closed),
            (ManagerState::WaitingForTarget, ManagerState::Failed),
            (ManagerState::Ready, ManagerState::Ready),
        ] {
            assert!(!target_down_edge(previous, current));
        }
    }

    fn select_startup<'a>(devices: &'a [Device]) -> io::Result<super::StartupDevices<'a>> {
        select_startup_with_metadata(
            devices,
            &mut Selector::new(DeviceRole::Capture, DeviceSpec::Auto),
            &MetadataSpec::Capture,
            None,
        )
    }

    fn select_startup_with_metadata<'a>(
        devices: &'a [Device],
        capture_selector: &mut Selector,
        metadata_spec: &MetadataSpec,
        metadata_protocol: Option<crate::hardware::MetadataProtocol>,
    ) -> io::Result<super::StartupDevices<'a>> {
        let selection = super::SelectionConfig {
            metadata: metadata_spec.clone(),
            metadata_protocol,
            ..Default::default()
        };
        super::select_startup_devices(devices, capture_selector, &selection)
            .map(|(selected, _, _, _)| selected)
    }

    fn playback_status(state: PlaybackState) -> PlaybackStatus {
        PlaybackStatus {
            state,
            frames: FrameState::Recent,
            fps_hundredths: None,
            capture_dimensions: Some((1920, 1080)),
            capture_format: None,
            capture_frame_rate: None,
            path: None,
            attempt_failures: Vec::new(),
            failure: None,
        }
    }

    fn start_test_playback(
        control: &mut ui_bridge::ApplicationSide,
        ui: &mut ui_bridge::UiSide,
        path: &Path,
    ) -> ui_bridge::StreamId {
        control.start_playback(path.to_path_buf()).unwrap();
        match ui.poll_request().unwrap() {
            ui_bridge::UiRequest::StartPlayback { stream, device } => {
                assert_eq!(device, path.to_path_buf());
                stream
            }
            other => panic!("Expected playback start, got {other:?}"),
        }
    }

    fn publish_playback(
        control: &mut ui_bridge::ApplicationSide,
        ui: &ui_bridge::UiSide,
        stream: ui_bridge::StreamId,
        state: PlaybackState,
    ) {
        ui.publish(ui_bridge::PlaybackUpdate {
            stream,
            status: playback_status(state),
            frame_hint: false,
            video_rectangle: None,
        });
        assert!(matches!(
            control.poll_event(),
            Some(ui_bridge::UiEvent::Playback(_))
        ));
    }

    #[test]
    fn video_reset_waits_for_teardown_and_restarts_the_current_capture_path() {
        let (mut control, mut ui) = ui_bridge::bridge();
        let path = Path::new("/dev/video-reset");
        let stream = start_test_playback(&mut control, &mut ui, path);
        let mut pending = true;
        let mut osd = osd::Osd::new(Instant::now());

        publish_playback(&mut control, &ui, stream, PlaybackState::Playing);
        poll_video_reset(&mut pending, &mut control, Some(path), &mut osd);
        assert!(pending);
        assert!(ui.poll_request().is_none());

        publish_playback(&mut control, &ui, stream, PlaybackState::Stopped);
        poll_video_reset(&mut pending, &mut control, Some(path), &mut osd);
        assert!(!pending);
        match ui.poll_request() {
            Some(ui_bridge::UiRequest::StartPlayback { device, .. }) => {
                assert_eq!(device, path.to_path_buf());
            }
            other => panic!("Expected playback restart, got {other:?}"),
        }
    }

    #[test]
    fn video_reset_without_a_capture_path_does_not_restart_or_retain_the_request() {
        let (mut control, mut ui) = ui_bridge::bridge();
        let mut pending = true;
        let mut osd = osd::Osd::new(Instant::now());
        poll_video_reset(&mut pending, &mut control, None, &mut osd);
        assert!(!pending);
        assert!(ui.poll_request().is_none());
    }

    #[test]
    fn reset_shortcut_opens_a_submenu_with_scaler_only_when_available() {
        for (scaler_connected, expected_labels) in [
            (false, vec!["Reset Video", "Reset HID"]),
            (true, vec!["Reset Video", "Reset HID", "Reset Scaler"]),
        ] {
            let mut routing = KeyboardRouting::new();
            routing.scaler_connected = scaler_connected;
            routing.show_menu();
            routing.key(HidKey::R, ButtonState::Pressed);
            routing.key(HidKey::R, ButtonState::Released);
            let menu = routing.keyboard.menu().unwrap();
            assert_eq!(menu.title, "Reset");
            assert_eq!(
                menu.bindings()
                    .map(|binding| binding.name.as_str())
                    .collect::<Vec<_>>(),
                expected_labels
            );
        }
    }

    #[derive(Default)]
    pub(super) struct RecordingHid {
        pub(super) events: Vec<Option<InputEvent>>,
        pub(super) key_delays: Vec<bool>,
        pub(super) fail_release: bool,
        pub(super) fail: bool,
        pub(super) notifications: std::collections::VecDeque<ManagerNotification>,
        pub(super) commands: Vec<DeviceCommandId>,
    }

    impl HidManager for RecordingHid {
        fn submit_input(&mut self, event: InputEvent) -> Result<(), InputSubmitError> {
            if self.fail {
                return Err(InputSubmitError::ManagerUnavailable);
            }
            self.events.push(Some(event));
            Ok(())
        }
        fn release_all(&mut self) -> Result<(), InputSubmitError> {
            if self.fail_release {
                return Err(InputSubmitError::ManagerUnavailable);
            }
            self.events.push(None);
            Ok(())
        }
        fn set_key_delay_enabled(&mut self, enabled: bool) -> Result<(), InputSubmitError> {
            self.key_delays.push(enabled);
            Ok(())
        }
        fn submit_device_command(
            &mut self,
            command: DeviceCommand,
        ) -> Result<DeviceCommandId, DeviceCommandSubmitError> {
            assert!(matches!(command, DeviceCommand::QueryStatus));
            let id = DeviceCommandId(self.commands.len() as u64 + 1);
            self.commands.push(id);
            Ok(id)
        }
        fn poll_notification(&mut self) -> Option<ManagerNotification> {
            self.notifications.pop_front()
        }
        fn request_shutdown(&mut self) {}
    }

    struct KeyboardRouting {
        keyboard: keyboard::Keyboard,
        pointer: pointer::Pointer,
        hid: super::target_input::TargetInput<RecordingHid>,
        state: ManagerState,
        mode: ui_status::InputMode,
        capture: super::input_capture::Control,
        presentation: super::Presentation,
        information_status: DeviceStatus,
        information_panel: super::information::Panel,
        control: ui_bridge::ApplicationSide,
        _ui: ui_bridge::UiSide,
        now: Instant,
        scaler_connected: bool,
    }

    impl KeyboardRouting {
        fn poll_jiggler(&mut self) -> Option<Instant> {
            super::poll_jiggler(
                &mut self.hid,
                &mut self.state,
                &self.keyboard,
                &self.pointer,
                self.now,
            )
        }

        fn new() -> Self {
            let (control, ui) = ui_bridge::bridge();
            let now = Instant::now();
            let mut result = Self {
                keyboard: keyboard::Keyboard::default(),
                pointer: pointer::Pointer::default(),
                hid: super::target_input::TargetInput::new(RecordingHid::default()),
                state: ManagerState::Ready,
                mode: ui_status::InputMode::Absolute,
                capture: super::input_capture::Control::default(),
                presentation: super::Presentation::new(now),
                information_status: DeviceStatus::default(),
                information_panel: super::information::Panel::new(),
                control,
                _ui: ui,
                now,
                scaler_connected: false,
            };
            result.event(keyboard::KeyboardEvent::Enter(keyboard::KeyboardId(1)));
            result
        }

        fn event(&mut self, event: keyboard::KeyboardEvent) {
            let effects = super::handle_keyboard_input(
                event,
                &mut self.keyboard,
                &mut self.mode,
                &mut self.hid,
                self.now,
            );
            let mut hid_control = super::hid::Control::default();
            let mut corruption = super::corruption::Recovery::default();
            let mut stall_recovery = None;
            let mut stall_handover = false;
            let mut video_pending = false;
            let effects = super::apply_reset_effects(
                effects,
                super::ResetContext {
                    control: &mut self.control,
                    keyboard: &mut self.keyboard,
                    scaler: None,
                    scaler_connected: self.scaler_connected,
                    hid_control: &mut hid_control,
                    hid: &mut self.hid,
                    hid_state: &mut self.state,
                    presentation: &mut self.presentation,
                    corruption: &mut corruption,
                    stall_recovery: &mut stall_recovery,
                    stall_handover: &mut stall_handover,
                    video_pending: &mut video_pending,
                },
            );
            let (effects, show_information) = super::take_information_effect(effects);
            if show_information {
                self.information_status.open_manual();
            }
            if let Some(menu) = apply_keyboard_effects(
                effects,
                &self.control,
                &mut self.mode,
                &mut self.presentation,
                &mut self.hid,
                &mut self.state,
                &mut self.pointer,
            ) {
                self.keyboard.show_menu(menu);
            }
            self.information_panel
                .sync(&mut self.information_status, &mut self.keyboard);
            self.presentation
                .scale
                .panel
                .show_requested(&mut self.keyboard);
            self.presentation
                .mouse
                .panel
                .show_requested(&mut self.keyboard);
            super::sync_input_capture(
                &mut self.capture,
                &mut self.mode,
                &self.control,
                &mut self.hid,
                &mut self.state,
            );
            super::cancel_inactive_pointer(
                &mut self.pointer,
                &self.keyboard,
                self.mode,
                &self.capture,
                &mut self.hid,
                &mut self.state,
            );
        }

        fn show_menu(&mut self) {
            self.keyboard.show_menu(super::actions::main_menu());
            super::cancel_inactive_pointer(
                &mut self.pointer,
                &self.keyboard,
                self.mode,
                &self.capture,
                &mut self.hid,
                &mut self.state,
            );
        }

        fn motion(&mut self, event: pointer::PointerEvent) {
            if event != pointer::PointerEvent::Leave {
                self.hid.jiggler.activity(self.now);
            }
            apply_pointer_event(
                event,
                &mut self.pointer,
                &self.keyboard,
                self.mode,
                &self.capture,
                &mut self.hid,
                &mut self.state,
            );
        }

        fn key(&mut self, key: HidKey, state: ButtonState) {
            self.event(keyboard::KeyboardEvent::Key {
                keyboard: keyboard::KeyboardId(1),
                key,
                state,
            });
        }

        fn shortcut(&mut self, key: HidKey) {
            self.key(HidKey::ScrollLock, ButtonState::Pressed);
            self.key(key, ButtonState::Pressed);
            self.key(key, ButtonState::Released);
            self.key(HidKey::ScrollLock, ButtonState::Released);
        }

        fn request_relative(&mut self) -> super::input_capture::Request {
            self.mode = ui_status::InputMode::Relative;
            super::sync_input_capture(
                &mut self.capture,
                &mut self.mode,
                &self.control,
                &mut self.hid,
                &mut self.state,
            );
            self._ui.take_capture_request().unwrap()
        }

        fn capture_feedback(&mut self, update: super::input_capture::Update) {
            if let Some(effect) = self.capture.feedback(update, self.now)
                && let Some(mode) = super::apply_capture_effect(
                    effect,
                    &self.control,
                    &mut self.keyboard,
                    &mut self.pointer,
                    &mut self.presentation.osd,
                    &mut self.hid,
                    &mut self.state,
                )
            {
                self.mode = mode;
            }
        }

        fn activate_relative(&mut self) -> super::input_capture::CaptureId {
            let request = self.request_relative();
            self.capture_feedback(super::input_capture::Update {
                id: request.id,
                status: super::input_capture::Status::Active,
            });
            request.id
        }

        fn acknowledge_paste(&mut self) {
            use crate::hardware::hid_connection::{HidStatus, TargetStatus};
            let command = *self.hid.inner_mut().commands.last().unwrap();
            self.hid.paste.observe(
                &ManagerNotification::DeviceCommandCompleted {
                    command,
                    result: Ok(crate::hid_output_queue::DeviceCommandResult::Status(
                        HidStatus {
                            target: TargetStatus::Enumerated,
                            keyboard_leds: None,
                        },
                    )),
                },
                self.now,
            );
        }
    }

    #[test]
    fn paste_preserves_generated_shift_across_focus_loss_return_and_capture_fallback() {
        use super::input_capture::{EndReason, Status, Update};
        use super::paste::{Outcome, Plan};
        use ButtonState::{Pressed, Released};
        for relative in [false, true] {
            let mut routing = KeyboardRouting::new();
            let capture = relative.then(|| routing.activate_relative());
            let events = [
                (HidKey::LeftShift, Pressed),
                (HidKey::A, Pressed),
                (HidKey::A, Released),
                (HidKey::LeftShift, Released),
            ]
            .map(|(key, state)| InputEvent::Key { key, state })
            .to_vec();
            routing
                .hid
                .start_paste(
                    Plan {
                        layout: "Test".into(),
                        groups: vec![events.clone()],
                        replaced: 0,
                        marker: None,
                    },
                    routing.now,
                )
                .unwrap();
            routing.acknowledge_paste();
            assert_eq!(routing.hid.poll_paste(routing.state, routing.now), None);
            routing.acknowledge_paste();
            assert_eq!(routing.hid.inner_mut().events, [None, Some(events[0])]);
            // Capture feedback may precede the keyboard leave event.
            if let Some(id) = capture {
                routing.capture_feedback(Update {
                    id,
                    status: Status::Ended(EndReason::FocusLost),
                });
            }
            routing.event(keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)));
            assert!(!routing.keyboard.has_focus());
            assert!(routing.hid.paste.is_active());
            assert_eq!(routing.mode, ui_status::InputMode::Absolute);
            assert_eq!(routing.hid.inner_mut().events, [None, Some(events[0])]);
            // Paste the next event while the viewer remains unfocused.
            routing.now = routing.hid.paste.deadline().unwrap();
            assert_eq!(routing.hid.poll_paste(routing.state, routing.now), None);
            assert_eq!(
                routing.hid.inner_mut().events.last(),
                Some(&Some(events[1]))
            );
            routing.acknowledge_paste();
            routing.event(keyboard::KeyboardEvent::Enter(keyboard::KeyboardId(1)));
            assert!(
                routing
                    .hid
                    .inner_mut()
                    .key_delays
                    .iter()
                    .all(|enabled| !enabled)
            );
            for _ in 0..2 {
                routing.now = routing.hid.paste.deadline().unwrap();
                assert_eq!(routing.hid.poll_paste(routing.state, routing.now), None);
                routing.acknowledge_paste();
            }
            assert_eq!(
                routing.hid.poll_paste(routing.state, routing.now),
                Some(Outcome::Complete {
                    replaced: 0,
                    marker: None,
                })
            );
            assert_eq!(
                routing.hid.inner_mut().events[1..],
                events.into_iter().map(Some).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn paste_still_cancels_on_escape_scroll_lock_or_overflow_after_focus_returns() {
        use super::paste::{Outcome, Plan};
        for cancel in [Some(HidKey::Escape), Some(HidKey::ScrollLock), None] {
            let mut routing = KeyboardRouting::new();
            routing
                .hid
                .start_paste(
                    Plan {
                        layout: "Test".into(),
                        groups: vec![vec![InputEvent::Key {
                            key: HidKey::A,
                            state: ButtonState::Pressed,
                        }]],
                        replaced: 0,
                        marker: None,
                    },
                    routing.now,
                )
                .unwrap();
            routing.event(keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)));
            routing.event(keyboard::KeyboardEvent::Enter(keyboard::KeyboardId(1)));
            if let Some(key) = cancel {
                routing.key(key, ButtonState::Pressed);
            } else {
                routing.event(keyboard::KeyboardEvent::Overflow);
            }
            assert_eq!(routing.hid.inner_mut().events, [None, None]);
            routing.acknowledge_paste();
            assert_eq!(
                routing.hid.poll_paste(routing.state, routing.now),
                Some(Outcome::Cancelled)
            );
            assert!(!routing._ui.take_fullscreen_toggle());
        }
    }

    #[test]
    fn information_shortcut_opens_persistent_panel_and_dismissal_does_not_toggle_mode() {
        let mut routing = KeyboardRouting::new();
        routing.shortcut(HidKey::I);
        assert_eq!(routing.keyboard.menu().unwrap().title, "Information");
        assert!(routing.hid.inner_mut().events.is_empty());
        routing.key(HidKey::Escape, ButtonState::Pressed);
        routing.key(HidKey::Escape, ButtonState::Released);
        assert!(routing.keyboard.menu().is_none());
        routing.shortcut(HidKey::I);
        routing.key(HidKey::ScrollLock, ButtonState::Pressed);
        routing.key(HidKey::ScrollLock, ButtonState::Released);
        assert!(routing.keyboard.menu().is_none());
        assert_eq!(routing.mode, ui_status::InputMode::Absolute);
        assert!(routing.hid.inner_mut().events.is_empty());
    }

    #[test]
    fn scale_shortcut_and_adjustments_stay_local_and_keep_the_panel_open() {
        use super::geometry::{AspectSelection, ScaleMode};
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        routing.shortcut(HidKey::S);
        assert_eq!(routing.keyboard.menu().unwrap().title, "Scale");
        assert!(routing.hid.inner_mut().events.is_empty());
        for (key, aspect) in [
            (HidKey::Digit2, AspectSelection::FourThree),
            (HidKey::Digit1, AspectSelection::SixteenNine),
            (HidKey::Digit3, AspectSelection::SixteenTen),
            (HidKey::Digit4, AspectSelection::FiveFour),
            (HidKey::A, AspectSelection::Auto),
        ] {
            routing.key(key, Pressed);
            routing.key(key, Released);
            assert_eq!(routing.presentation.scale.settings.aspect, aspect);
            assert!(
                routing
                    .presentation
                    .scale
                    .panel
                    .is_visible(routing.keyboard.menu().as_ref())
            );
        }
        routing.key(HidKey::S, Pressed);
        routing.key(HidKey::S, Released);
        assert_eq!(
            routing.presentation.scale.settings.mode,
            ScaleMode::PreserveCaptureAspect
        );
        assert!(
            routing
                .presentation
                .scale
                .panel
                .is_visible(routing.keyboard.menu().as_ref())
        );
        routing.key(HidKey::Escape, Pressed);
        routing.key(HidKey::Escape, Released);
        assert!(
            !routing
                .presentation
                .scale
                .panel
                .is_visible(routing.keyboard.menu().as_ref())
        );
        assert_eq!(routing.mode, ui_status::InputMode::Absolute);
        assert_eq!(routing.hid.inner_mut().events.len(), 6);
        assert!(routing.hid.inner_mut().events.iter().all(Option::is_none));
    }

    #[test]
    fn mouse_page_sensitivity_changes_relative_motion() {
        use crate::application::geometry::VideoGeometry;
        use crate::hid_input::RelativeMotion;
        use ButtonState::{Pressed, Released};
        use wayland_video::Rectangle;

        let mut routing = KeyboardRouting::new();
        routing.presentation.mouse.update_layout(
            Some(Rectangle::new(0, 0, 3840, 2160).unwrap()),
            Some(VideoGeometry::capture((1920, 1080)).unwrap()),
        );
        routing
            .pointer
            .set_motion_scale(routing.presentation.mouse.motion_scale());
        let id = routing.activate_relative();
        routing.shortcut(HidKey::M);
        assert_eq!(routing.keyboard.menu().unwrap().title, "Relative Mouse");
        let motion = |dx| pointer::PointerEvent::Relative {
            capture: id,
            event: pointer::RelativeEvent::Motion(RelativeMotion { dx, dy: 0.0 }),
        };

        routing.motion(motion(10.0));
        assert_eq!(
            routing.hid.inner_mut().events.last(),
            Some(&Some(InputEvent::RelativeMotion(RelativeMotion {
                dx: 5.0,
                dy: 0.0
            })))
        );

        routing.key(HidKey::Digit4, Pressed);
        routing.key(HidKey::Digit4, Released);
        assert_eq!(routing.presentation.mouse.sensitivity_percent(), "80%");
        routing.motion(motion(10.0));
        assert_eq!(
            routing.hid.inner_mut().events.last(),
            Some(&Some(InputEvent::RelativeMotion(RelativeMotion {
                dx: 4.0,
                dy: 0.0
            })))
        );

        routing.key(HidKey::Digit5, Pressed);
        routing.key(HidKey::Digit5, Released);
        assert_eq!(routing.presentation.mouse.sensitivity_percent(), "100%");
    }

    #[test]
    fn mouse_page_w_toggles_the_win98_workaround() {
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        assert!(!routing.pointer.win98_workaround());
        routing.shortcut(HidKey::M);
        assert_eq!(routing.keyboard.menu().unwrap().title, "Relative Mouse");
        routing.key(HidKey::W, Pressed);
        routing.key(HidKey::W, Released);
        assert!(routing.pointer.win98_workaround());
        routing.key(HidKey::W, Pressed);
        routing.key(HidKey::W, Released);
        assert!(!routing.pointer.win98_workaround());
    }

    #[test]
    fn selecting_the_current_aspect_does_not_neutralize_input_again() {
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        routing.shortcut(HidKey::S);
        for key in [HidKey::A, HidKey::Digit2, HidKey::Digit2] {
            routing.key(key, Pressed);
            routing.key(key, Released);
        }
        assert_eq!(routing.hid.inner_mut().events, [None]);
        routing.hid.inner_mut().fail_release = true;
        routing.key(HidKey::Digit1, Pressed);
        routing.key(HidKey::Digit1, Released);
        assert_eq!(routing.state, ManagerState::Failed);
        assert_eq!(
            routing.presentation.scale.settings.aspect,
            super::geometry::AspectSelection::SixteenNine
        );
        assert!(
            routing
                .presentation
                .scale
                .panel
                .is_visible(routing.keyboard.menu().as_ref())
        );
    }

    #[test]
    fn scaling_settings_survive_focus_and_hid_loss_and_panel_dismissal() {
        use super::geometry::{AspectSelection, ScaleMode};
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        routing.shortcut(HidKey::S);
        for key in [HidKey::Digit2, HidKey::S] {
            routing.key(key, Pressed);
            routing.key(key, Released);
        }
        let settings = routing.presentation.scale.settings;
        assert_eq!(settings.aspect, AspectSelection::FourThree);
        assert_eq!(settings.mode, ScaleMode::PreserveCaptureAspect);
        routing.event(keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)));
        assert!(
            routing
                .presentation
                .scale
                .panel
                .is_visible(routing.keyboard.menu().as_ref())
        );
        routing.event(keyboard::KeyboardEvent::Enter(keyboard::KeyboardId(1)));
        routing.state = ManagerState::Failed;
        assert!(
            routing
                .presentation
                .scale
                .panel
                .is_visible(routing.keyboard.menu().as_ref())
        );
        assert_eq!(routing.presentation.scale.settings, settings);
        routing.key(HidKey::ScrollLock, Pressed);
        routing.key(HidKey::ScrollLock, Released);
        assert!(routing.keyboard.menu().is_none());
        routing.shortcut(HidKey::S);
        assert!(
            routing
                .presentation
                .scale
                .panel
                .is_visible(routing.keyboard.menu().as_ref())
        );
        assert_eq!(routing.presentation.scale.settings, settings);
        routing.key(HidKey::ScrollLock, Pressed);
        routing.key(HidKey::ScrollLock, Released);
        assert!(routing.keyboard.menu().is_none());
        assert_eq!(routing.mode, ui_status::InputMode::Absolute);
        assert_eq!(routing.presentation.scale.settings, settings);
    }

    #[test]
    fn local_cursor_option_defaults_off_toggles_locally_and_survives_focus_loss() {
        let mut routing = KeyboardRouting::new();
        assert!(!routing.presentation.show_local_mouse_cursor);
        routing.shortcut(HidKey::C);
        assert!(routing.presentation.show_local_mouse_cursor);
        assert!(routing.hid.inner_mut().events.is_empty());
        routing.event(keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)));
        assert!(routing.presentation.show_local_mouse_cursor);
        routing.event(keyboard::KeyboardEvent::Enter(keyboard::KeyboardId(1)));
        routing.shortcut(HidKey::C);
        assert!(!routing.presentation.show_local_mouse_cursor);
    }

    #[test]
    fn only_left_shift_requests_serial_paste_without_forwarding_the_shortcut() {
        for shift in [HidKey::LeftShift, HidKey::RightShift] {
            for held_menu in [false, true] {
                let mut routing = KeyboardRouting::new();
                routing.key(HidKey::ScrollLock, ButtonState::Pressed);
                if held_menu {
                    routing.now += keyboard::MENU_HOLD_DELAY;
                    routing.keyboard.process_deadlines(routing.now);
                    assert!(routing.keyboard.menu().is_some());
                }
                routing.key(shift, ButtonState::Pressed);
                routing.key(HidKey::V, ButtonState::Pressed);
                routing.key(HidKey::V, ButtonState::Released);
                routing.key(shift, ButtonState::Released);
                routing.key(HidKey::ScrollLock, ButtonState::Released);
                let expected =
                    (shift == HidKey::LeftShift).then_some(super::paste::PasteMode::SerialNumber);
                assert_eq!(routing._ui.take_clipboard_request(), expected);
                assert!(routing.hid.inner_mut().events.is_empty());
                assert!(routing.keyboard.menu().is_none());
            }
        }
    }

    #[test]
    fn paste_shortcut_requests_clipboard_without_forwarding_to_target() {
        let mut routing = KeyboardRouting::new();
        routing.shortcut(HidKey::V);
        assert_eq!(
            routing._ui.take_clipboard_request(),
            Some(super::paste::PasteMode::Text)
        );
        assert_eq!(routing._ui.take_clipboard_request(), None);
        assert!(routing.hid.inner_mut().events.is_empty());
    }

    #[test]
    fn relative_motion_clicks_and_scroll_wait_for_confirmed_capture_and_keep_order() {
        use crate::hid_input::{MouseButton, RelativeMotion};
        use ButtonState::{Pressed, Released};
        use pointer::RelativeEvent;
        let mut routing = KeyboardRouting::new();
        let request = routing.request_relative();
        let motion = RelativeMotion { dx: 3.25, dy: -2.5 };
        let event = |event| pointer::PointerEvent::Relative {
            capture: request.id,
            event,
        };
        routing.motion(event(RelativeEvent::Motion(motion)));
        assert!(routing.hid.inner_mut().events.is_empty());
        assert!(routing.hid.inner_mut().key_delays.is_empty());
        routing.capture_feedback(super::input_capture::Update {
            id: request.id,
            status: super::input_capture::Status::Active,
        });
        assert_eq!(routing.hid.inner_mut().key_delays, [false]);
        for input in [
            RelativeEvent::Motion(motion),
            RelativeEvent::Button {
                button: MouseButton::Left,
                state: Pressed,
            },
            RelativeEvent::Wheel { delta: -0.5 },
            RelativeEvent::Motion(motion),
            RelativeEvent::Button {
                button: MouseButton::Left,
                state: Released,
            },
        ] {
            routing.motion(event(input));
        }
        assert_eq!(
            routing.hid.inner_mut().events,
            vec![
                Some(InputEvent::RelativeMotion(motion)),
                Some(InputEvent::RelativeButton {
                    button: MouseButton::Left,
                    state: Pressed
                }),
                Some(InputEvent::RelativeWheel { delta: -0.5 }),
                Some(InputEvent::RelativeMotion(motion)),
                Some(InputEvent::RelativeButton {
                    button: MouseButton::Left,
                    state: Released
                }),
            ]
        );
        assert_eq!(routing.pointer.status, ui_status::MouseStatus::Unavailable);
        // The local fullscreen shortcut still runs while relative capture is active.
        routing.key(HidKey::ScrollLock, Pressed);
        routing.key(HidKey::F, Pressed);
        routing.key(HidKey::F, Released);
        routing.key(HidKey::ScrollLock, Released);
        assert!(routing._ui.take_fullscreen_toggle());
        assert_eq!(routing.hid.inner_mut().events.len(), 5);
    }

    #[test]
    fn relative_menu_keeps_input_and_mode_exit_releases_the_relative_interface() {
        use crate::hid_input::MouseButton;
        use ButtonState::{Pressed, Released};
        use pointer::RelativeEvent;
        let mut routing = KeyboardRouting::new();
        let id = routing.activate_relative();
        let button = |state| pointer::PointerEvent::Relative {
            capture: id,
            event: RelativeEvent::Button {
                button: MouseButton::Left,
                state,
            },
        };
        routing.motion(button(Pressed));
        routing.show_menu();
        assert_eq!(
            routing.hid.inner_mut().events,
            [Pressed].map(|state| Some(InputEvent::RelativeButton {
                button: MouseButton::Left,
                state
            }))
        );
        routing.motion(button(Pressed));
        assert_eq!(routing.hid.inner_mut().events.len(), 2);
        routing.key(HidKey::Escape, Pressed);
        routing.key(HidKey::Escape, Released);
        routing.motion(button(Pressed));
        routing.key(HidKey::ScrollLock, Pressed);
        routing.key(HidKey::ScrollLock, Released);
        assert_eq!(routing.mode, ui_status::InputMode::Absolute);
        assert_eq!(routing.hid.inner_mut().events.len(), 4);
        assert_eq!(
            routing.hid.inner_mut().events.last(),
            Some(&Some(InputEvent::RelativeButton {
                button: MouseButton::Left,
                state: Released
            }))
        );
        routing.motion(button(Pressed)); // Late event from the released capture.
        assert_eq!(routing.hid.inner_mut().events.len(), 4);
        assert_eq!(routing.hid.inner_mut().key_delays, [false, true]);
    }

    #[test]
    fn jiggler_uses_relative_hid_in_both_modes_while_muted_and_unfocused() {
        use crate::hid_input::RelativeMotion;
        for relative in [false, true] {
            let mut routing = KeyboardRouting::new();
            if relative {
                routing.activate_relative();
            }
            routing.shortcut(HidKey::J);
            routing.shortcut(HidKey::Z);
            assert!(routing.hid.jiggler.is_enabled());
            assert!(routing.hid.is_suspended());
            let deadline = routing.poll_jiggler().unwrap();
            assert_eq!(deadline, routing.now + super::jiggler::IDLE_INTERVAL);
            let before = routing.hid.inner_mut().events.len();
            routing.now = deadline;
            routing.poll_jiggler();
            assert_eq!(routing.hid.inner_mut().events.len(), before + 1);
            assert_eq!(
                routing.hid.inner_mut().events.last(),
                Some(&Some(InputEvent::RelativeMotion(RelativeMotion {
                    dx: 1.0,
                    dy: 0.0
                })))
            );
            assert_eq!(routing.state, ManagerState::Ready);
            routing.event(keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)));
            assert!(routing.hid.jiggler.is_enabled());
            assert!(!routing.keyboard.has_focus());
            routing.now = routing.poll_jiggler().unwrap();
            routing.poll_jiggler();
            assert_eq!(
                routing.hid.inner_mut().events.last(),
                Some(&Some(InputEvent::RelativeMotion(RelativeMotion {
                    dx: -1.0,
                    dy: 0.0
                })))
            );
            routing.event(keyboard::KeyboardEvent::Enter(keyboard::KeyboardId(1)));
            routing.shortcut(HidKey::J);
            assert!(!routing.hid.jiggler.is_enabled());
            assert!(routing.hid.is_suspended());
            assert_eq!(routing.poll_jiggler(), None);
        }
    }

    #[test]
    fn jiggler_waits_for_holds_and_reconnect_and_does_not_retry_submission_failure() {
        use crate::hid_input::MouseButton;
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        routing.shortcut(HidKey::J);
        routing.poll_jiggler();
        routing.key(HidKey::LeftShift, Pressed);
        routing.now += super::jiggler::IDLE_INTERVAL * 2;
        assert_eq!(routing.poll_jiggler(), None);
        routing.key(HidKey::LeftShift, Released);
        assert_eq!(
            routing.poll_jiggler(),
            Some(routing.now + super::jiggler::IDLE_INTERVAL)
        );
        let location = pointer::Location {
            position: (60.0, 45.0),
            rectangle: (10, 20, 101, 51),
            geometry: crate::application::geometry::VideoGeometry::capture((1920, 1080)).unwrap(),
        };
        routing.motion(pointer::PointerEvent::Button {
            location: Some(location),
            button: MouseButton::Left,
            state: Pressed,
        });
        routing.now += super::jiggler::IDLE_INTERVAL * 2;
        assert_eq!(routing.poll_jiggler(), None);
        routing.motion(pointer::PointerEvent::Button {
            location: Some(location),
            button: MouseButton::Left,
            state: Released,
        });
        routing.now = routing.poll_jiggler().unwrap();
        routing.motion(pointer::PointerEvent::Motion(location));
        assert_eq!(
            routing.poll_jiggler(),
            Some(routing.now + super::jiggler::IDLE_INTERVAL)
        );
        routing.state = ManagerState::Failed;
        assert_eq!(routing.poll_jiggler(), None);
        routing.now += super::jiggler::IDLE_INTERVAL * 10;
        routing.state = ManagerState::Ready;
        routing.now = routing.poll_jiggler().unwrap();
        routing.hid.inner_mut().fail = true;
        let count = routing.hid.inner_mut().events.len();
        assert_eq!(routing.poll_jiggler(), None);
        assert_eq!(routing.state, ManagerState::Failed);
        assert!(routing.hid.jiggler.is_enabled());
        assert_eq!(routing.poll_jiggler(), None);
        assert_eq!(routing.hid.inner_mut().events.len(), count);
    }

    #[test]
    fn input_suspension_blocks_user_input_but_preserves_shortcuts_and_connections() {
        use crate::hid_input::MouseButton;
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        let location = pointer::Location {
            position: (60.0, 45.0),
            rectangle: (10, 20, 101, 51),
            geometry: crate::application::geometry::VideoGeometry::capture((1920, 1080)).unwrap(),
        };
        let button = pointer::PointerEvent::Button {
            location: Some(location),
            button: MouseButton::Left,
            state: Pressed,
        };
        routing.motion(button);
        routing.shortcut(HidKey::Z);
        assert!(routing.hid.is_suspended());
        assert_eq!(routing.state, ManagerState::Ready);
        assert_eq!(
            super::hid::indicators(routing.state),
            (
                ui_status::HostStatus::Connected,
                ui_status::TargetStatus::ReportedPresent
            )
        );
        assert_eq!(routing.hid.inner_mut().events.last(), Some(&None));
        let count = routing.hid.inner_mut().events.len();
        routing.key(HidKey::B, Pressed);
        routing.key(HidKey::B, Released);
        routing.motion(button);
        routing.motion(pointer::PointerEvent::Motion(location));
        routing.motion(pointer::PointerEvent::Wheel {
            location,
            delta: 1.0,
        });
        assert_eq!(routing.hid.inner_mut().events.len(), count);
        assert!(routing.pointer.cancel().is_empty());
        for key in [HidKey::F, HidKey::O, HidKey::D] {
            routing.shortcut(key);
        }
        assert!(routing._ui.take_fullscreen_toggle());
        routing.key(HidKey::ScrollLock, Pressed);
        routing.now += keyboard::MENU_HOLD_DELAY;
        routing.keyboard.process_deadlines(routing.now);
        assert!(routing.keyboard.menu().is_some());
        routing.key(HidKey::ScrollLock, Released);
        assert!(routing.keyboard.menu().is_none());
        // Mode selection remains a local shortcut while target forwarding is muted.
        routing.key(HidKey::ScrollLock, Pressed);
        routing.key(HidKey::ScrollLock, Released);
        assert_eq!(routing.mode, ui_status::InputMode::Relative);
        let capture = routing._ui.take_capture_request().unwrap();
        routing.capture_feedback(super::input_capture::Update {
            id: capture.id,
            status: super::input_capture::Status::Active,
        });
        assert_eq!(routing.capture.active_id(), Some(capture.id));
        routing.key(HidKey::ScrollLock, Pressed);
        routing.key(HidKey::ScrollLock, Released);
        assert_eq!(routing.mode, ui_status::InputMode::Absolute);
        routing.shortcut(HidKey::Z);
        assert!(!routing.hid.is_suspended());
        assert_eq!(routing.hid.inner_mut().events.len(), count);
        routing.key(HidKey::C, Pressed);
        assert_eq!(
            routing.hid.inner_mut().events.last(),
            Some(&Some(InputEvent::Key {
                key: HidKey::C,
                state: Pressed
            }))
        );
    }

    #[test]
    fn suspending_relative_input_keeps_capture_and_discards_muted_buttons_and_motion() {
        use crate::hid_input::{MouseButton, RelativeMotion};
        use ButtonState::Pressed;
        use pointer::RelativeEvent;
        let mut routing = KeyboardRouting::new();
        let id = routing.activate_relative();
        let relative = |event| pointer::PointerEvent::Relative { capture: id, event };
        routing.motion(relative(RelativeEvent::Button {
            button: MouseButton::Left,
            state: Pressed,
        }));
        routing.shortcut(HidKey::Z);
        assert_eq!(routing.hid.inner_mut().events.last(), Some(&None));
        let count = routing.hid.inner_mut().events.len();
        for event in [
            RelativeEvent::Motion(RelativeMotion { dx: 1.0, dy: 2.0 }),
            RelativeEvent::Button {
                button: MouseButton::Right,
                state: Pressed,
            },
            RelativeEvent::Wheel { delta: 1.0 },
        ] {
            routing.motion(relative(event));
        }
        assert_eq!(routing.hid.inner_mut().events.len(), count);
        assert_eq!(routing.capture.active_id(), Some(id));
        assert_eq!(routing.mode, ui_status::InputMode::Relative);
        assert!(routing._ui.take_capture_request().is_none());
        routing.shortcut(HidKey::F);
        assert!(routing._ui.take_fullscreen_toggle());
        routing.shortcut(HidKey::Z);
        assert_eq!(routing.capture.active_id(), Some(id));
        assert_eq!(routing.hid.inner_mut().events.len(), count);
        let motion = RelativeMotion { dx: 3.0, dy: 4.0 };
        routing.motion(relative(RelativeEvent::Motion(motion)));
        assert_eq!(
            routing.hid.inner_mut().events.last(),
            Some(&Some(InputEvent::RelativeMotion(motion)))
        );
    }

    #[test]
    fn revoked_capture_drops_queued_relative_events_and_new_grabs_reject_old_ids() {
        use crate::hid_input::{MouseButton, RelativeMotion};
        use ButtonState::{Pressed, Released};
        use pointer::RelativeEvent;
        let mut routing = KeyboardRouting::new();
        let old = routing.activate_relative();
        let event = |capture, state| pointer::PointerEvent::Relative {
            capture,
            event: RelativeEvent::Button {
                button: MouseButton::Left,
                state,
            },
        };
        routing.motion(event(old, Pressed));
        routing._ui.pointer_notifier()(pointer::PointerEvent::Relative {
            capture: old,
            event: RelativeEvent::Motion(RelativeMotion { dx: 10.0, dy: 5.0 }),
        });
        routing._ui.capture_notifier()(super::input_capture::Update {
            id: old,
            status: super::input_capture::Status::Ended(super::input_capture::EndReason::Revoked),
        });
        while let Some(event) = routing.control.poll_event() {
            match event {
                ui_bridge::UiEvent::Capture(update) => routing.capture_feedback(update),
                ui_bridge::UiEvent::Pointer(event) => routing.motion(event),
                event => panic!("Unexpected event: {event:?}"),
            }
        }
        assert_eq!(routing.mode, ui_status::InputMode::Absolute);
        assert_eq!(
            routing.hid.inner_mut().events,
            vec![
                Some(InputEvent::RelativeButton {
                    button: MouseButton::Left,
                    state: Pressed
                }),
                None
            ]
        );
        let current = routing.activate_relative();
        assert_ne!(old, current);
        routing.motion(event(current, Pressed));
        routing.motion(event(old, Released));
        assert_eq!(routing.hid.inner_mut().events.len(), 3);
        routing.event(keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)));
        assert_eq!(routing.hid.inner_mut().events.last(), Some(&None));
        routing.motion(event(current, Pressed));
        assert_eq!(routing.hid.inner_mut().events.len(), 4);
    }

    #[test]
    fn absolute_motion_requires_ready_hid_and_absolute_mode_but_not_focus_or_menu() {
        use crate::hid_input::AbsolutePosition;
        let mut routing = KeyboardRouting::new();
        let event = pointer::PointerEvent::Motion(pointer::Location {
            position: (60.0, 45.0),
            rectangle: (10, 20, 101, 51),
            geometry: crate::application::geometry::VideoGeometry::capture((1920, 1080)).unwrap(),
        });
        routing.motion(event);
        assert_eq!(
            routing.hid.inner_mut().events,
            vec![Some(InputEvent::AbsoluteMotion(AbsolutePosition {
                x: 0.5,
                y: 0.5
            }))]
        );
        assert_eq!(
            routing.pointer.status,
            ui_status::MouseStatus::Absolute { x: 960, y: 540 }
        );
        routing.state = ManagerState::Opening;
        routing.motion(event);
        routing.state = ManagerState::Ready;
        routing.mode = ui_status::InputMode::Relative;
        routing.motion(event);
        routing.mode = ui_status::InputMode::Absolute;
        routing.event(keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)));
        routing.motion(event);
        routing.event(keyboard::KeyboardEvent::Enter(keyboard::KeyboardId(1)));
        routing.keyboard.show_menu(super::actions::main_menu());
        routing.motion(event);
        assert_eq!(
            routing.hid.inner_mut().events.last(),
            Some(&Some(InputEvent::AbsoluteMotion(AbsolutePosition {
                x: 0.5,
                y: 0.5
            })))
        );
        assert_eq!(
            routing.pointer.status,
            ui_status::MouseStatus::Absolute { x: 960, y: 540 }
        );
    }

    #[test]
    fn mouse_submission_failure_clears_coordinates_and_disables_forwarding() {
        let mut routing = KeyboardRouting::new();
        routing.hid.inner_mut().fail = true;
        routing.motion(pointer::PointerEvent::Motion(pointer::Location {
            position: (0.0, 0.0),
            rectangle: (0, 0, 960, 540),
            geometry: crate::application::geometry::VideoGeometry::capture((1920, 1080)).unwrap(),
        }));
        assert_eq!(routing.state, ManagerState::Failed);
        assert_eq!(routing.pointer.status, ui_status::MouseStatus::Unavailable);
        assert!(routing.hid.inner_mut().events.is_empty());
    }

    #[test]
    fn absolute_click_and_scroll_are_ordered_and_mode_changes_never_send_relative_input() {
        use crate::hid_input::{AbsolutePosition, MouseButton};
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        let location = pointer::Location {
            position: (60.0, 45.0),
            rectangle: (10, 20, 101, 51),
            geometry: crate::application::geometry::VideoGeometry::capture((1920, 1080)).unwrap(),
        };
        let button = |state| pointer::PointerEvent::Button {
            location: Some(location),
            button: MouseButton::Left,
            state,
        };
        let wheel = pointer::PointerEvent::Wheel {
            location,
            delta: -0.5,
        };
        routing.motion(button(Pressed));
        routing.motion(wheel);
        assert_eq!(
            routing.hid.inner_mut().events,
            vec![
                Some(InputEvent::AbsoluteMotion(AbsolutePosition {
                    x: 0.5,
                    y: 0.5
                })),
                Some(InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: Pressed
                }),
                Some(InputEvent::AbsoluteMotion(AbsolutePosition {
                    x: 0.5,
                    y: 0.5
                })),
                Some(InputEvent::AbsoluteWheel { delta: -0.5 }),
            ]
        );
        routing.key(HidKey::ScrollLock, Pressed);
        routing.key(HidKey::ScrollLock, Released);
        assert_eq!(routing.mode, ui_status::InputMode::Relative);
        assert_eq!(
            routing.hid.inner_mut().events.last(),
            Some(&Some(InputEvent::AbsoluteButton {
                button: MouseButton::Left,
                state: Released,
            }))
        );
        routing.motion(button(Released));
        routing.motion(wheel);
        routing.motion(button(Pressed));
        assert_eq!(routing.hid.inner_mut().events.len(), 5);
        routing.key(HidKey::ScrollLock, Pressed);
        routing.key(HidKey::ScrollLock, Released);
        assert_eq!(routing.mode, ui_status::InputMode::Absolute);
        assert_eq!(routing.hid.inner_mut().events.len(), 5); // No restored press on mode return.
    }

    #[test]
    fn menu_keeps_held_absolute_buttons_while_focus_loss_neutralizes_once() {
        use crate::hid_input::MouseButton;
        use ButtonState::Pressed;

        let mut menu = KeyboardRouting::new();
        let press = pointer::PointerEvent::Button {
            location: Some(pointer::Location {
                position: (60.0, 45.0),
                rectangle: (10, 20, 101, 51),
                geometry: crate::application::geometry::VideoGeometry::capture((1920, 1080))
                    .unwrap(),
            }),
            button: MouseButton::Right,
            state: Pressed,
        };
        menu.motion(press);
        assert_eq!(menu.hid.inner_mut().events.len(), 2); // Position and press.
        menu.show_menu();
        assert!(menu.keyboard.menu().is_some());
        assert_eq!(menu.hid.inner_mut().events.len(), 2);
        assert_eq!(
            menu.hid.inner_mut().events.last(),
            Some(&Some(InputEvent::AbsoluteButton {
                button: MouseButton::Right,
                state: Pressed,
            }))
        );
        menu.motion(press);
        assert_eq!(
            menu.hid.inner_mut().events.last(),
            Some(&Some(InputEvent::AbsoluteButton {
                button: MouseButton::Right,
                state: Pressed,
            }))
        );

        let mut focus = KeyboardRouting::new();
        focus.motion(press);
        focus.event(keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)));
        assert_eq!(focus.hid.inner_mut().events.len(), 3); // Position, press, neutralization.
        assert_eq!(focus.hid.inner_mut().events.last(), Some(&None));
        assert!(focus.pointer.cancel().is_empty());
    }

    #[test]
    fn keyboard_focus_loss_releases_everything_but_fresh_mouse_input_keeps_forwarding() {
        use crate::hid_input::{AbsolutePosition, MouseButton};
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        let location = pointer::Location {
            position: (60.0, 45.0),
            rectangle: (10, 20, 101, 51),
            geometry: crate::application::geometry::VideoGeometry::capture((1920, 1080)).unwrap(),
        };
        let button = |state| pointer::PointerEvent::Button {
            location: Some(location),
            button: MouseButton::Left,
            state,
        };
        routing.key(HidKey::A, Pressed);
        routing.motion(button(Pressed));
        routing.event(keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)));
        assert_eq!(routing.hid.inner_mut().events.len(), 4);
        assert_eq!(routing.hid.inner_mut().events[3], None);
        assert!(routing.pointer.cancel().is_empty());
        assert!(!routing.keyboard.has_focus());
        routing.key(HidKey::B, Pressed);
        assert_eq!(routing.hid.inner_mut().events.len(), 4); // Keyboard input still requires keyboard focus.
        routing.motion(button(Pressed));
        routing.motion(pointer::PointerEvent::Wheel {
            location,
            delta: -1.0,
        });
        routing.motion(button(Released));
        let position = Some(InputEvent::AbsoluteMotion(AbsolutePosition {
            x: 0.5,
            y: 0.5,
        }));
        assert_eq!(
            &routing.hid.inner_mut().events[4..],
            &[
                position,
                Some(InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: Pressed
                }),
                position,
                Some(InputEvent::AbsoluteWheel { delta: -1.0 }),
                position,
                Some(InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: Released
                }),
            ]
        );
    }

    #[test]
    fn keyboard_routing_keeps_private_actions_local_and_forwards_ordinary_pairs() {
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        for (key, state) in [
            (HidKey::ScrollLock, Pressed),
            (HidKey::O, Pressed),
            (HidKey::O, Released),
            (HidKey::ScrollLock, Released),
        ] {
            routing.key(key, state);
        }
        assert!(routing.hid.inner_mut().events.is_empty());
        for state in [Pressed, Pressed, Released, Released] {
            routing.key(HidKey::A, state);
        }
        assert_eq!(
            routing.hid.inner_mut().events,
            [Pressed, Pressed, Released, Released].map(|state| Some(InputEvent::Key {
                key: HidKey::A,
                state
            }))
        );
    }

    #[test]
    fn scroll_lock_actions_and_persistent_menus_still_work_in_relative_mode() {
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        routing.mode = ui_status::InputMode::Relative;
        for action in [HidKey::F, HidKey::O, HidKey::D] {
            routing.key(HidKey::ScrollLock, Pressed);
            routing.key(action, Pressed);
            routing.key(action, Released);
            routing.key(HidKey::ScrollLock, Released);
            assert_eq!(routing.mode, ui_status::InputMode::Relative);
            assert!(routing.hid.inner_mut().events.is_empty());
        }
        assert!(routing._ui.take_fullscreen_toggle());
        routing.show_menu();
        assert!(routing.keyboard.menu().is_some());
        // Persistent menus accept unprefixed actions through the same handler.
        routing.key(HidKey::F, Pressed);
        routing.key(HidKey::F, Released);
        assert!(routing._ui.take_fullscreen_toggle());
        assert!(routing.keyboard.menu().is_none());
        assert!(routing.hid.inner_mut().events.is_empty());
        routing.key(HidKey::ScrollLock, Pressed);
        routing.key(HidKey::ScrollLock, Released);
        assert_eq!(routing.mode, ui_status::InputMode::Absolute);
        assert!(routing.hid.inner_mut().events.is_empty());
    }

    #[test]
    fn hold_menu_and_next_chord_escape_work_in_relative_mode() {
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        routing.mode = ui_status::InputMode::Relative;
        routing.key(HidKey::ScrollLock, Pressed);
        routing.now += keyboard::MENU_HOLD_DELAY;
        routing.keyboard.process_deadlines(routing.now);
        assert!(routing.keyboard.menu().is_some());
        routing.key(HidKey::ScrollLock, Released);
        assert!(routing.keyboard.menu().is_none());
        assert_eq!(routing.mode, ui_status::InputMode::Relative);
        assert!(routing.hid.inner_mut().events.is_empty());
        routing.key(HidKey::ScrollLock, Pressed);
        routing.key(HidKey::Escape, Pressed);
        routing.key(HidKey::Escape, Released);
        routing.key(HidKey::ScrollLock, Released);
        for state in [Pressed, Released] {
            routing.key(HidKey::ScrollLock, state);
        }
        assert_eq!(routing.mode, ui_status::InputMode::Relative);
        assert_eq!(
            routing.hid.inner_mut().events,
            [Pressed, Released].map(|state| Some(InputEvent::Key {
                key: HidKey::ScrollLock,
                state
            }))
        );
    }

    #[test]
    fn hid_loss_cancels_capture_once_and_does_not_recapture_on_recovery() {
        let mut routing = KeyboardRouting::new();
        let mut capture = super::input_capture::Control::default();
        routing.mode = ui_status::InputMode::Relative;
        super::sync_input_capture(
            &mut capture,
            &mut routing.mode,
            &routing.control,
            &mut routing.hid,
            &mut routing.state,
        );
        let request = routing._ui.take_capture_request().unwrap();
        assert_eq!(request.mode, ui_status::InputMode::Relative);
        assert!(routing.hid.inner_mut().key_delays.is_empty()); // Pending capture retains delay.
        routing.state = ManagerState::Failed;
        super::sync_input_capture(
            &mut capture,
            &mut routing.mode,
            &routing.control,
            &mut routing.hid,
            &mut routing.state,
        );
        let cancel = routing._ui.take_capture_request().unwrap();
        assert_eq!(cancel.mode, ui_status::InputMode::Absolute);
        assert_ne!(cancel.id, request.id);
        assert_eq!(routing.mode, ui_status::InputMode::Absolute);
        assert_eq!(routing.hid.inner_mut().key_delays, [true]);
        routing.state = ManagerState::Ready;
        super::sync_input_capture(
            &mut capture,
            &mut routing.mode,
            &routing.control,
            &mut routing.hid,
            &mut routing.state,
        );
        assert_eq!(routing._ui.take_capture_request(), None);
        assert_eq!(routing.hid.inner_mut().key_delays, [true]);
    }

    #[test]
    fn focus_loss_and_overflow_append_release_and_require_fresh_focus() {
        use ButtonState::{Pressed, Released};
        for cancel in [
            keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)),
            keyboard::KeyboardEvent::Overflow,
        ] {
            let mut routing = KeyboardRouting::new();
            routing.key(HidKey::A, Pressed);
            routing.event(cancel);
            routing.key(HidKey::B, Pressed);
            assert_eq!(
                routing.hid.inner_mut().events,
                vec![
                    Some(InputEvent::Key {
                        key: HidKey::A,
                        state: Pressed
                    }),
                    None,
                ]
            );
            routing.event(keyboard::KeyboardEvent::Enter(keyboard::KeyboardId(1)));
            routing.key(HidKey::C, Pressed);
            routing.key(HidKey::C, Released);
            assert_eq!(
                &routing.hid.inner_mut().events[2..],
                &[
                    Some(InputEvent::Key {
                        key: HidKey::C,
                        state: Pressed
                    }),
                    Some(InputEvent::Key {
                        key: HidKey::C,
                        state: Released
                    }),
                ]
            );
        }
    }

    #[test]
    fn unavailable_input_is_discarded_and_submission_failure_disables_forwarding() {
        use ButtonState::{Pressed, Released};
        let mut routing = KeyboardRouting::new();
        routing.state = ManagerState::Opening;
        routing.key(HidKey::A, Pressed);
        routing.key(HidKey::A, Released);
        assert!(routing.hid.inner_mut().events.is_empty());
        routing.state = ManagerState::Ready;
        routing.key(HidKey::B, Pressed);
        assert_eq!(
            routing.hid.inner_mut().events,
            vec![Some(InputEvent::Key {
                key: HidKey::B,
                state: Pressed,
            })]
        );
        routing.hid.inner_mut().fail = true;
        routing.key(HidKey::C, Pressed);
        assert_eq!(routing.state, ManagerState::Failed);
        routing.hid.inner_mut().fail = false;
        routing.key(HidKey::D, Pressed);
        assert_eq!(routing.hid.inner_mut().events.len(), 1);
    }

    fn playback(state: PlaybackState, failure: Option<PlaybackFailure>) -> PlaybackStatus {
        PlaybackStatus {
            state,
            frames: FrameState::Stalled,
            fps_hundredths: None,
            capture_dimensions: Some((1920, 1080)),
            capture_format: None,
            capture_frame_rate: None,
            path: None,
            attempt_failures: Vec::new(),
            failure,
        }
    }

    #[test]
    fn capture_replacement_waits_for_teardown_and_preserves_cleanup_failures() {
        for state in [
            PlaybackState::Starting,
            PlaybackState::WaitingForFirstFrame,
            PlaybackState::Playing,
            PlaybackState::Stopping,
        ] {
            for failure in [
                PlaybackFailure::Disconnected("USB removed".into()),
                PlaybackFailure::Startup {
                    kind: io::ErrorKind::Unsupported,
                    message: "MJPEG playback unavailable".into(),
                },
            ] {
                assert!(!capture_needs_recovery(Some(&playback(
                    state,
                    Some(failure)
                ))));
            }
        }
        assert!(capture_needs_recovery(Some(&playback(
            PlaybackState::Stopped,
            Some(PlaybackFailure::Disconnected("USB removed".into())),
        ))));
        for failure in [
            None,
            Some(PlaybackFailure::Other("media failed".into())),
            Some(PlaybackFailure::CleanupFailed(
                "cannot retire resources".into(),
            )),
        ] {
            assert!(!capture_needs_recovery(Some(&playback(
                PlaybackState::Stopped,
                failure
            ))));
        }
        assert!(!capture_needs_recovery(None));
        // Signal loss and stalled frames do not imply USB loss.
        assert!(!capture_needs_recovery(Some(&playback(
            PlaybackState::Playing,
            None
        ))));
    }

    #[test]
    fn all_capture_startup_failures_remain_recoverable_with_capture_waiting_presentation() {
        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::Other,
            io::ErrorKind::Unsupported,
            io::ErrorKind::InvalidInput,
        ] {
            let playback = playback(
                PlaybackState::Stopped,
                Some(PlaybackFailure::Startup {
                    kind,
                    message: "Capture format or playback path unavailable".into(),
                }),
            );
            assert!(capture_needs_recovery(Some(&playback)));
            let status = ui_status::UiStatus::from_video(
                Some(&playback),
                &crate::hardware::VideoMetadataStatus::default(),
            );
            assert_eq!(
                status.video_problem,
                Some(ui_status::VideoProblem::CaptureUnavailable)
            );
            assert!(osd::keep_visible(&status));
        }
    }

    fn inventory() -> Vec<Device> {
        [
            ("/dev/ttyACM19", Subsystem::Tty, 0x1a86, 0xfe0c),
            ("/dev/hidraw42", Subsystem::Hidraw, 0x345f, 0x2132),
            ("/dev/video24", Subsystem::Video4Linux, 0x345f, 0x2132),
        ]
        .map(|(path, subsystem, vendor_id, product_id)| Device {
            subsystem,
            devnode: path.into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id,
                    product_id,
                },
                syspath: format!("/sys/devices/test-{vendor_id:04x}-{product_id:04x}").into(),
                link_speed_kbps: None,
            }),
            name: None,
        })
        .into()
    }

    fn non_usb_tty(path: &str) -> Device {
        Device {
            subsystem: Subsystem::Tty,
            devnode: path.into(),
            usb: None,
            name: None,
        }
    }

    #[test]
    fn device_descriptions_include_usb_id_and_optional_name() {
        let mut device = inventory()[2].clone();
        device.name = Some("Acme Imaging Capture One".into());
        assert_eq!(
            super::describe_device(&device),
            "/dev/video24 (0x345f:0x2132, Acme Imaging Capture One)"
        );
        device.name = None;
        assert_eq!(
            super::describe_device(&device),
            "/dev/video24 (0x345f:0x2132)"
        );
    }

    #[test]
    fn explicit_capture_specs_select_matching_inventory_entries() {
        let devices = inventory();
        for spec in ["345f:2132", "/dev/video24"] {
            let mut selector =
                Selector::new(DeviceRole::Capture, spec.parse::<DeviceSpec>().unwrap());
            let selected =
                select_startup_with_metadata(&devices, &mut selector, &MetadataSpec::Capture, None)
                    .unwrap();
            assert_eq!(selected.capture.unwrap().devnode, Path::new("/dev/video24"));
        }

        let mut selector = Selector::new(
            DeviceRole::Capture,
            "1234:5678".parse::<DeviceSpec>().unwrap(),
        );
        let error =
            select_startup_with_metadata(&devices, &mut selector, &MetadataSpec::Capture, None)
                .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn metadata_pairing_uses_the_selected_capture_identity() {
        let devices = inventory();
        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selected =
            select_startup_with_metadata(&devices, &mut capture, &MetadataSpec::Capture, None)
                .unwrap();
        assert_eq!(
            selected.metadata.unwrap().usb_id().unwrap(),
            selected.capture.unwrap().usb_id().unwrap()
        );

        let mut devices = inventory();
        let mut second_capture = devices[2].clone();
        second_capture.subsystem = Subsystem::Video4Linux;
        second_capture.devnode = "/dev/video99".into();
        second_capture.usb.as_mut().unwrap().id = UsbId {
            vendor_id: 0x345f,
            product_id: 0x2130,
        };
        second_capture.usb.as_mut().unwrap().syspath = "/sys/devices/test-second".into();
        let mut second_metadata = devices[1].clone();
        second_metadata.devnode = "/dev/hidraw99".into();
        second_metadata.usb.as_mut().unwrap().id = second_capture.usb_id().unwrap();
        second_metadata.usb.as_mut().unwrap().syspath =
            second_capture.usb.as_ref().unwrap().syspath.clone();
        devices.push(second_capture.clone());
        devices.push(second_metadata.clone());

        let mut capture = Selector::new(
            DeviceRole::Capture,
            DeviceSpec::UsbId(second_capture.usb_id().unwrap()),
        );
        let selected =
            select_startup_with_metadata(&devices, &mut capture, &MetadataSpec::Capture, None)
                .unwrap();
        assert_eq!(selected.capture.unwrap().devnode, second_capture.devnode);
        assert_eq!(selected.metadata.unwrap().devnode, second_metadata.devnode);
    }

    #[test]
    fn wrong_subsystem_hints_name_the_matching_option() {
        let devices = inventory();
        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selection = super::SelectionConfig {
            hid: HidSpec::Device(DeviceSpec::Path("/dev/hidraw42".into())),
            ..Default::default()
        };
        let error = super::select_startup_devices(&devices, &mut capture, &selection).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let message = error.to_string();
        assert!(message.contains("No HID controller endpoint matches /dev/hidraw42"));
        assert!(message.contains("hidraw"));
        assert!(message.contains("--metadata"));

        let mut capture = Selector::new(
            DeviceRole::Capture,
            DeviceSpec::Path("/dev/ttyACM19".into()),
        );
        let selection = super::SelectionConfig::default();
        let error = super::select_startup_devices(&devices, &mut capture, &selection).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let message = error.to_string();
        assert!(message.contains("No video capture endpoint matches /dev/ttyACM19"));
        assert!(message.contains("--hid"));
        assert!(message.contains("--scaler"));

        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selection = super::SelectionConfig {
            hid: HidSpec::Device(DeviceSpec::Path("/dev/missing".into())),
            ..Default::default()
        };
        let error = super::select_startup_devices(&devices, &mut capture, &selection).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            error
                .to_string()
                .contains("No device /dev/missing was found")
        );
    }

    #[test]
    fn capture_auto_or_none_starts_without_a_capture_or_paired_metadata_endpoint() {
        let mut devices = inventory();
        devices.retain(|device| device.subsystem != Subsystem::Video4Linux);
        let mut capture = CaptureSpec::AutoOrNone.selector();
        let selection = super::SelectionConfig {
            capture: CaptureSpec::AutoOrNone,
            ..Default::default()
        };
        let (selected, _, _, _) =
            super::select_startup_devices(&devices, &mut capture, &selection).unwrap();
        assert!(selected.capture.is_none());
        assert!(selected.metadata.is_none());
    }

    #[test]
    fn capture_none_disables_paired_metadata() {
        let devices = inventory();
        let mut capture = CaptureSpec::None.selector();
        let selection = super::SelectionConfig {
            capture: CaptureSpec::None,
            ..Default::default()
        };
        let (selected, metadata, _, _) =
            super::select_startup_devices(&devices, &mut capture, &selection).unwrap();
        assert!(selected.capture.is_none());
        assert!(selected.metadata.is_none());
        assert!(metadata.is_disabled());
    }

    #[test]
    fn capture_none_keeps_an_independent_metadata_selection() {
        let devices = inventory();
        let mut capture = CaptureSpec::None.selector();
        let selection = super::SelectionConfig {
            capture: CaptureSpec::None,
            metadata: MetadataSpec::AutoOrNone,
            ..Default::default()
        };
        let (selected, metadata, _, _) =
            super::select_startup_devices(&devices, &mut capture, &selection).unwrap();
        assert!(selected.capture.is_none());
        assert_eq!(
            selected.metadata.unwrap().devnode,
            Path::new("/dev/hidraw42")
        );
        assert!(!metadata.is_disabled());
    }

    #[test]
    fn capture_auto_or_none_selects_one_capture_like_auto() {
        let devices = inventory();
        let mut capture = CaptureSpec::AutoOrNone.selector();
        let selection = super::SelectionConfig {
            capture: CaptureSpec::AutoOrNone,
            ..Default::default()
        };
        let (selected, _, _, _) =
            super::select_startup_devices(&devices, &mut capture, &selection).unwrap();
        assert_eq!(selected.capture.unwrap().devnode, Path::new("/dev/video24"));
        assert_eq!(
            selected.metadata.unwrap().devnode,
            Path::new("/dev/hidraw42")
        );
    }

    #[test]
    fn auto_or_none_roles_start_without_their_endpoints() {
        let mut devices = inventory();
        devices.retain(|device| device.subsystem == Subsystem::Video4Linux);
        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selection = super::SelectionConfig {
            metadata: MetadataSpec::AutoOrNone,
            hid: HidSpec::AutoOrNone,
            scaler: ScalerSpec::AutoOrNone,
            ..Default::default()
        };
        let (selected, _, hid, scaler) =
            super::select_startup_devices(&devices, &mut capture, &selection).unwrap();
        assert!(selected.metadata.is_none());
        assert!(selected.hid.is_none());
        assert!(selected.scaler.is_none());
        assert!(!hid.is_disabled());
        assert!(!scaler.is_disabled());
    }

    #[test]
    fn hid_none_starts_without_a_hid_endpoint() {
        let mut devices = inventory();
        devices.remove(0);
        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selection = super::SelectionConfig {
            hid: HidSpec::None,
            ..Default::default()
        };
        let (selected, _, hid, _) =
            super::select_startup_devices(&devices, &mut capture, &selection).unwrap();
        assert!(selected.hid.is_none());
        assert!(hid.is_disabled());
    }

    #[test]
    fn hid_none_rejects_protocol_and_baud_overrides() {
        let mut selection = super::SelectionConfig {
            hid: HidSpec::None,
            ..Default::default()
        };
        assert!(super::validate_selection(&selection).is_ok());
        selection.hid_protocol = Some(crate::hardware::ControllerKind::Ch9329);
        assert!(super::validate_selection(&selection).is_err());
        selection.hid_protocol = None;
        selection.hid_baud_rate = Some(9_600);
        assert!(super::validate_selection(&selection).is_err());
    }

    #[test]
    fn hid_protocol_override_starts_a_non_usb_tty() {
        let mut devices = inventory();
        devices.push(non_usb_tty("/dev/ttyS0"));
        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selection = super::SelectionConfig {
            hid: HidSpec::Device(DeviceSpec::Path("/dev/ttyS0".into())),
            hid_protocol: Some(crate::hardware::ControllerKind::Ch9329),
            ..Default::default()
        };
        let (selected, _, _, _) =
            super::select_startup_devices(&devices, &mut capture, &selection).unwrap();
        assert_eq!(selected.hid.unwrap().devnode, Path::new("/dev/ttyS0"));
    }

    #[test]
    fn non_usb_hid_without_a_protocol_reports_unsupported() {
        let mut devices = inventory();
        devices.push(non_usb_tty("/dev/ttyS0"));
        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selection = super::SelectionConfig {
            hid: HidSpec::Device(DeviceSpec::Path("/dev/ttyS0".into())),
            ..Default::default()
        };
        let error = super::select_startup_devices(&devices, &mut capture, &selection).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        let message = error.to_string();
        assert!(message.contains("/dev/ttyS0"));
        assert!(message.contains("--hid-protocol"));
    }

    #[test]
    fn scaler_protocol_override_starts_a_non_usb_tty() {
        let mut devices = inventory();
        devices.push(non_usb_tty("/dev/ttyS0"));
        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selection = super::SelectionConfig {
            scaler: ScalerSpec::Device(DeviceSpec::Path("/dev/ttyS0".into())),
            scaler_protocol: Some(crate::hardware::ScalerProtocol::ExtronSis),
            ..Default::default()
        };
        let (selected, _, _, _) =
            super::select_startup_devices(&devices, &mut capture, &selection).unwrap();
        assert_eq!(selected.scaler.unwrap().devnode, Path::new("/dev/ttyS0"));
    }

    #[test]
    fn follow_rejects_a_non_usb_tty() {
        let mut devices = inventory();
        devices.push(non_usb_tty("/dev/ttyS0"));
        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selection = super::SelectionConfig {
            hid: HidSpec::Device(DeviceSpec::Follow("/dev/ttyS0".into())),
            ..Default::default()
        };
        let error = super::select_startup_devices(&devices, &mut capture, &selection).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        let message = error.to_string();
        assert!(message.contains("Cannot follow HID controller endpoint"));
        assert!(message.contains("/dev/ttyS0"));
    }

    #[test]
    fn metadata_none_starts_without_a_metadata_endpoint() {
        let mut devices = inventory();
        devices.remove(1);
        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selected =
            select_startup_with_metadata(&devices, &mut capture, &MetadataSpec::None, None)
                .unwrap();
        assert!(selected.metadata.is_none());
    }

    #[test]
    fn unsupported_explicit_metadata_fails_without_a_protocol_override() {
        let mut devices = inventory();
        let mut unsupported = devices[1].clone();
        unsupported.devnode = "/dev/hidraw7".into();
        unsupported.usb.as_mut().unwrap().id = UsbId {
            vendor_id: 0x1234,
            product_id: 0x5678,
        };
        unsupported.usb.as_mut().unwrap().syspath = "/sys/devices/test-unsupported-metadata".into();
        devices.push(unsupported.clone());

        let metadata = MetadataSpec::Device(DeviceSpec::Path("/dev/hidraw7".into()));
        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let error =
            select_startup_with_metadata(&devices, &mut capture, &metadata, None).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        let message = error.to_string();
        assert!(message.contains("Unsupported capture metadata endpoint"));
        assert!(message.contains("/dev/hidraw7"));
        assert!(message.contains("\"--metadata-protocol\""));
        assert!(message.contains("\"--metadata none\""));

        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selected = select_startup_with_metadata(
            &devices,
            &mut capture,
            &metadata,
            Some(crate::hardware::MetadataProtocol::Ms2130),
        )
        .unwrap();
        assert_eq!(selected.metadata.unwrap().devnode, unsupported.devnode);
    }

    #[test]
    fn capture_usb_indicator_uses_only_uvc_discovery_and_refreshes_link_data() {
        use ui_status::{UsbGeneration, UsbStatus};
        let mut devices = inventory();
        for device in &mut devices {
            device.usb.as_mut().unwrap().link_speed_kbps =
                Some(if device.subsystem == Subsystem::Video4Linux {
                    480_000
                } else {
                    5_000_000
                });
        }
        let selected = select_startup(&devices).unwrap();
        let usb = super::capture::usb_status(selected.capture);
        assert_eq!(usb, UsbStatus::BelowPreferred(UsbGeneration::Usb2));
        let capture = devices
            .iter_mut()
            .find(|device| device.subsystem == Subsystem::Video4Linux)
            .unwrap();
        capture.devnode = "/dev/video-new".into();
        capture.usb.as_mut().unwrap().link_speed_kbps = Some(5_000_000);
        assert_eq!(
            super::capture::usb_status(Some(capture)),
            UsbStatus::Sufficient(UsbGeneration::Usb3)
        );
        capture.usb.as_mut().unwrap().link_speed_kbps = None;
        assert_eq!(
            super::capture::usb_status(Some(capture)),
            UsbStatus::Unknown
        );
        assert_eq!(super::capture::usb_status(None), UsbStatus::Unavailable);
    }

    #[test]
    fn selects_endpoints_independently_of_order_node_numbers_and_unrelated_devices() {
        let mut devices = inventory();
        let unrelated = inventory().into_iter().map(|mut device| {
            device.usb.as_mut().unwrap().id.vendor_id = 0xffff;
            device.devnode.set_extension("unrelated");
            device
        });
        devices.extend(unrelated);
        devices.reverse();

        let selected = select_startup(&devices).unwrap();
        assert_eq!(selected.hid.unwrap().devnode, Path::new("/dev/ttyACM19"));
        assert_eq!(
            selected.metadata.unwrap().devnode,
            Path::new("/dev/hidraw42")
        );
        assert_eq!(selected.capture.unwrap().devnode, Path::new("/dev/video24"));
        assert!(selected.scaler.is_none());
    }

    #[test]
    fn scaler_is_optional_but_multiple_candidates_are_rejected() {
        let mut devices = inventory();
        assert!(select_startup(&devices).unwrap().scaler.is_none());

        let mut scaler = devices[0].clone();
        scaler.usb.as_mut().unwrap().id = UsbId {
            vendor_id: 0x1ce2,
            product_id: 0x0002,
        };
        scaler.devnode = "/dev/ttyACM7".into();
        scaler.usb.as_mut().unwrap().syspath = "/sys/devices/test-extron-first".into();
        devices.push(scaler.clone());
        assert_eq!(select_startup(&devices).unwrap().scaler, Some(&devices[3]));

        scaler.devnode = "/dev/ttyACM9".into();
        scaler.usb.as_mut().unwrap().syspath = "/sys/devices/test-extron-second".into();
        devices.push(scaler);
        devices.reverse();
        let error = select_startup(&devices).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        let message = error.to_string();
        assert!(message.contains("Ambiguous Extron scaler"));
        assert!(message.contains("found 2:"));
        assert!(message.contains("/dev/ttyACM7"));
        assert!(message.contains("/dev/ttyACM9"));
    }

    #[test]
    fn scaler_auto_requires_one_and_none_disables_selection() {
        let devices = inventory();
        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selection = super::SelectionConfig {
            scaler: ScalerSpec::Auto,
            ..Default::default()
        };
        let error = super::select_startup_devices(&devices, &mut capture, &selection).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(
            error
                .to_string()
                .contains("No matching Extron scaler endpoint")
        );

        let mut capture = Selector::new(DeviceRole::Capture, DeviceSpec::Auto);
        let selection = super::SelectionConfig {
            scaler: ScalerSpec::None,
            ..Default::default()
        };
        let (selected, _, _, _) =
            super::select_startup_devices(&devices, &mut capture, &selection).unwrap();
        assert!(selected.scaler.is_none());
    }

    #[test]
    fn scaler_none_rejects_protocol_and_baud_overrides() {
        let mut selection = super::SelectionConfig {
            scaler: ScalerSpec::None,
            ..Default::default()
        };
        assert!(super::validate_selection(&selection).is_ok());
        selection.scaler_protocol = Some(crate::hardware::ScalerProtocol::ExtronSis);
        assert!(super::validate_selection(&selection).is_err());
        selection.scaler_protocol = None;
        selection.scaler_baud_rate = Some(9_600);
        assert!(super::validate_selection(&selection).is_err());
    }

    #[test]
    fn rejects_each_missing_role() {
        for (index, role) in ["HID controller", "capture metadata", "video capture"]
            .into_iter()
            .enumerate()
        {
            let mut devices = inventory();
            devices.remove(index);
            let error = select_startup(&devices).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            let message = error.to_string();
            if role == "HID controller" {
                assert!(message.contains("No matching HID controller endpoint"));
                assert!(message.contains("\"--hid none\""));
            } else if role == "capture metadata" {
                assert!(message.contains("No supported capture metadata endpoint"));
                assert!(message.contains("\"--metadata none\""));
            } else {
                assert_eq!(message, format!("No {role} endpoint found"));
            }
        }
    }

    #[test]
    fn rejects_each_ambiguous_role_and_reports_all_candidate_paths() {
        for (index, role) in ["HID controller", "capture metadata", "video capture"]
            .into_iter()
            .enumerate()
        {
            let mut devices = inventory();
            let mut duplicate = inventory().remove(index);
            duplicate.devnode.set_extension("second");
            duplicate.usb.as_mut().unwrap().syspath.push("second-unit");
            devices.push(duplicate);
            let error = select_startup(&devices).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            let message = error.to_string();
            assert!(message.contains(&format!("Ambiguous {role}")));
            assert!(message.contains("found 2:"));
            assert!(message.contains(&devices[index].devnode.display().to_string()));
            assert!(message.contains(&devices[3].devnode.display().to_string()));
        }
    }

    #[test]
    fn empty_inventory_is_a_startup_error() {
        let error = select_startup(&[]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("HID controller"));
    }

    #[test]
    fn relative_motion_uses_auto_geometry_and_sensitivity() {
        use crate::application::geometry::VideoGeometry;
        use crate::hid_input::RelativeMotion;
        use wayland_video::Rectangle;

        let mut routing = KeyboardRouting::new();
        let id = routing.activate_relative();
        routing.presentation.mouse.update_layout(
            Some(Rectangle::new(0, 0, 3840, 2160).unwrap()),
            Some(VideoGeometry::capture((1920, 1080)).unwrap()),
        );
        routing
            .pointer
            .set_motion_scale(routing.presentation.mouse.motion_scale());
        let relative = |motion| pointer::PointerEvent::Relative {
            capture: id,
            event: pointer::RelativeEvent::Motion(motion),
        };

        routing.motion(relative(RelativeMotion { dx: 10.0, dy: 20.0 }));
        assert_eq!(
            routing.hid.inner_mut().events.last(),
            Some(&Some(InputEvent::RelativeMotion(RelativeMotion {
                dx: 5.0,
                dy: 10.0
            })))
        );

        routing.presentation.mouse.toggle_auto();
        routing
            .pointer
            .set_motion_scale(routing.presentation.mouse.motion_scale());
        routing.motion(relative(RelativeMotion { dx: 10.0, dy: 20.0 }));
        assert_eq!(
            routing.hid.inner_mut().events.last(),
            Some(&Some(InputEvent::RelativeMotion(RelativeMotion {
                dx: 10.0,
                dy: 20.0
            })))
        );
    }
}
