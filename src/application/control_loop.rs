//! Application control loop, recovery coordination, and presentation updates.

use super::actions::MenuTone;
use super::information::{Backend, DeviceIdentity, DeviceStatus, StatusUpdate, UiState};
use super::ui_bridge::{
    ApplicationSide, ClipboardContent, ClipboardWriteKind, ImagePurpose, UiEvent,
};
use super::ui_status::UiStatus;
use super::{
    ControlDevices, METADATA_BURST_MARGIN, Presentation, ResetContext, STALL_REDISCOVERY_TIMEOUT,
    SelectionState, StallRecoveryState, TARGET_DOWN_ALLOWANCE, actions, apply_capture_effect,
    apply_keyboard_effects, apply_pointer_event, apply_reset_effects, audio, browser,
    cancel_inactive_pointer, capture, capture_needs_recovery, check_hid_input, corruption,
    create_metadata_monitor, describe_device, discovery, geometry, handle_keyboard_input, hid,
    information, input_capture, keyboard, ocr, osd, paste, pointer, poll_jiggler, poll_video_reset,
    recovery, region_screenshot_request_count, region_selection, retained_capture_access, scaler,
    screenshot_request_count, select_capture, select_one, select_optional_one, sync_input_capture,
    take_audio_pause_effect, take_information_effect, target_down_edge, target_input, ui_bridge,
    ui_status,
};
use crate::device::Device;
use crate::hardware::{
    Ch9329HidTransport, DeviceFailure, Ms21xxMetadata, SignalState, ThreadedVideoMetadataMonitor,
    V4lCapture, VideoMetadataMonitor, VideoMetadataNotification, VideoMetadataState,
    VideoMetadataStatus, VideoMetadataSubmitError,
};
use crate::hid_input::ButtonState;
use crate::hid_key::HidKey;
use crate::hid_manager::HidManager;
use crate::hid_output_queue::{DeviceCommandSubmitError, ManagerState};
use crate::selection::HidSelection;
use crate::video_geometry::NormalizedRect;
use std::{
    io,
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};
use wayland_video::{
    FrameState, ImageCaptureRequest, PlaybackState, PlaybackStatus, Rectangle, ScreenshotRegion,
    ScreenshotRequest,
};

pub(super) struct Options {
    pub menu_key: crate::cli::MenuKey,
    pub screenshot_dir: PathBuf,
    pub ocr_languages: crate::ocr::LanguageSelection,
}

pub(super) fn run(
    control: &mut ApplicationSide,
    devices: ControlDevices,
    selection: SelectionState,
    audio: Option<audio::Control>,
    handoff: discovery::UiHandoff,
    options: Options,
) -> io::Result<()> {
    let mut runtime = ControlRuntime::new(control, devices, selection, audio, handoff, options)?;
    let result = runtime.run(control);
    runtime.shutdown();
    match result {
        // Window closing may race an otherwise valid playback start request.
        Err(error) if error.kind() == io::ErrorKind::BrokenPipe && control.is_closing() => Ok(()),
        result => result,
    }
}

/// Application coordination state owned by the control worker.
struct ControlRuntime {
    selection: SelectionState,
    capture: CaptureState,
    metadata: MetadataState,
    input: InputState,
    audio: Option<audio::Control>,
    scaler: Option<scaler::Control>,
    recovery: recovery::Recovery,
    presentation: Presentation,
    information_status: DeviceStatus,
    information_panel: information::Panel,
    compositor_gpu: Option<String>,
    screenshot_dir: PathBuf,
    ocr: ocr::Control,
    active_image_operation: Option<ImagePurpose>,
    pending_ocr_languages: Option<Vec<String>>,
    region_selection: Option<RegionSelectionSession>,
    area_action: Option<AreaActionSession>,
    latest_capture_area_selection: Option<NormalizedRect>,
}

struct RegionSelectionSession {
    dialog: region_selection::RegionSelection,
    previous_mode: ui_status::InputMode,
}

enum AreaAction {
    SaveFile,
    CopyImage,
}

struct AreaActionSession {
    rect: NormalizedRect,
    accent: u32,
    previous_mode: ui_status::InputMode,
    menu: Arc<actions::ActionMenu>,
    ocr_menu: bool,
    focus: ui_status::SelectionFocus,
    target_dimensions: (u32, u32),
}

const AREA_SELECTION_HINT: &str =
    "Drag or arrows/HJKL; Tab: corner/move; Enter: confirm; O: hide; Esc: cancel";

struct CaptureState {
    disabled: bool,
    path: Option<PathBuf>,
    identity: Option<(PathBuf, Option<u32>)>,
    usb: ui_status::UsbStatus,
    present: bool,
    usb_warning: capture::UsbWarning,
    initial: Option<PathBuf>,
    access_checked: bool,
    permission_error: Option<String>,
    geometry: geometry::SourceGeometry,
    video_rectangle: Option<Rectangle>,
    corruption: corruption::Recovery,
    stall_recovery: Option<StallRecoveryState>,
    stall_handover: bool,
    target_down_at: Option<Instant>,
    reset_pending: bool,
}

struct MetadataState {
    monitor: Option<ThreadedVideoMetadataMonitor>,
    device_present: bool,
    open_pending: bool,
    failure: Option<(DeviceFailure, String)>,
}

struct InputState {
    hid: target_input::TargetInput<hid::RuntimeHid>,
    control: hid::Control,
    state: ManagerState,
    previous_state: ManagerState,
    disabled: bool,
    keyboard: keyboard::Keyboard,
    pointer: pointer::Pointer,
    mode: ui_status::InputMode,
    capture: input_capture::Control,
}

#[derive(Default)]
struct Deadlines {
    target: Option<Instant>,
    corruption: Option<Instant>,
    audio: Option<Instant>,
    paste: Option<Instant>,
    jiggler: Option<Instant>,
}

impl CaptureState {
    fn new(device: Option<&Device>, disabled: bool) -> Self {
        let path = device.map(|device| device.devnode.clone());
        Self {
            disabled,
            initial: path.clone(),
            path,
            identity: device.map(|device| (device.devnode.clone(), device.usb_link_speed_kbps())),
            usb: capture::usb_status(device),
            present: device.is_some(),
            usb_warning: capture::UsbWarning::default(),
            access_checked: false,
            permission_error: None,
            geometry: geometry::SourceGeometry::default(),
            video_rectangle: None,
            corruption: corruption::Recovery::default(),
            stall_recovery: None,
            stall_handover: false,
            target_down_at: None,
            reset_pending: false,
        }
    }
}

impl InputState {
    fn open(
        control: &ApplicationSide,
        device: Option<&Device>,
        selection: &HidSelection,
        menu_key: crate::cli::MenuKey,
    ) -> io::Result<Self> {
        let (manager, hid_control, win98_workaround) = match device {
            Some(device) => {
                let (manager, control, workaround) = hid::open(
                    device.clone(),
                    control.wakeup(),
                    selection.protocol(),
                    selection.baud_rate(),
                )?;
                (hid::RuntimeHid::Active(manager), control, workaround)
            }
            None => (
                hid::RuntimeHid::Disabled,
                hid::Control::default(),
                Arc::new(AtomicBool::new(false)),
            ),
        };
        let mut pointer = pointer::Pointer::default();
        pointer.set_win98_workaround(win98_workaround);
        Ok(Self {
            hid: target_input::TargetInput::new(manager),
            control: hid_control,
            state: ManagerState::Closed,
            previous_state: ManagerState::Closed,
            disabled: device.is_none(),
            keyboard: keyboard::Keyboard::new(menu_key),
            pointer,
            mode: ui_status::InputMode::Absolute,
            capture: input_capture::Control::default(),
        })
    }
}

impl ControlRuntime {
    fn new(
        control: &mut ApplicationSide,
        devices: ControlDevices,
        selection: SelectionState,
        mut audio: Option<audio::Control>,
        handoff: discovery::UiHandoff,
        options: Options,
    ) -> io::Result<Self> {
        let Options {
            menu_key,
            screenshot_dir,
            ocr_languages,
        } = options;
        let ControlDevices {
            capture: capture_device,
            metadata: metadata_device,
            hid: hid_device,
            scaler: scaler_device,
        } = devices;
        if let Some(audio) = &mut audio {
            audio.attach(control);
        }
        let monitor = match &metadata_device {
            Some(device) => {
                let mut monitor = create_metadata_monitor(control, &selection.metadata)?;
                monitor.open(device.clone()).map_err(|error| {
                    io::Error::other(format!("Cannot submit metadata connection: {error:?}"))
                })?;
                Some(monitor)
            }
            None => None,
        };
        // Startup fixes whether a scaler stage exists. Later scans only reconnect
        // this owner; they never add a scaler to a running direct-capture topology.
        let scaler = scaler_device
            .map(|device| {
                scaler::Control::spawn(
                    device,
                    control.wakeup(),
                    selection.scaler.protocol(),
                    selection.scaler.baud_rate(),
                )
            })
            .transpose()?;
        let recovery = recovery::Recovery::spawn(control.wakeup())?;
        let mut input = InputState::open(control, hid_device.as_ref(), &selection.hid, menu_key)?;
        handoff
            .apply(&mut input.keyboard)
            .map_err(io::Error::other)?;
        let mut presentation = Presentation::new(Instant::now());
        presentation.information.capture_usb_speed_kbps = capture_device
            .as_ref()
            .and_then(Device::usb_link_speed_kbps);
        presentation.information.capture = capture_device.clone();
        presentation.information.metadata = metadata_device;
        presentation.information.hid = hid_device;
        let mut capture =
            CaptureState::new(capture_device.as_ref(), selection.capture.is_disabled());
        let capture_tracked = !capture.disabled;
        let metadata = MetadataState {
            device_present: presentation.information.metadata.is_some(),
            open_pending: monitor.is_some(),
            monitor,
            failure: None,
        };
        let mut information_status = DeviceStatus::new(
            [
                capture_tracked.then_some(Backend::VideoCapture),
                metadata.monitor.is_some().then_some(Backend::VideoMetadata),
                (!input.disabled).then_some(Backend::Hid),
                scaler.is_some().then_some(Backend::Scaler),
                audio.is_some().then_some(Backend::Audio),
            ]
            .into_iter()
            .flatten(),
        );
        information_status.set_presence(Backend::VideoCapture, capture.path.is_some());
        information_status.set_presence(Backend::VideoMetadata, metadata.device_present);
        information_status.set_presence(Backend::Hid, !input.disabled);
        information_status.set_presence(Backend::Scaler, scaler.is_some());
        information_status.set_presence(Backend::Audio, audio.is_some());
        if capture.usb_warning.update(capture_device.as_ref()) {
            information_status.open_manual();
        }
        Ok(Self {
            selection,
            capture,
            metadata,
            input,
            audio,
            scaler,
            recovery,
            presentation,
            information_status,
            information_panel: information::Panel::new(),
            compositor_gpu: None,
            screenshot_dir,
            ocr: ocr::Control::new(ocr_languages),
            active_image_operation: None,
            pending_ocr_languages: None,
            region_selection: None,
            area_action: None,
            latest_capture_area_selection: None,
        })
    }

    fn run(&mut self, control: &mut ApplicationSide) -> io::Result<()> {
        loop {
            let frame_hint = self.process_ui_events(control)?;
            if control.is_closing() {
                control.stop_playback()?;
                return Ok(());
            }
            let mut deadlines = Deadlines {
                target: self.poll_hid(control),
                ..Deadlines::default()
            };
            if let Some(device) = self.capture.initial.take() {
                control.start_playback(device)?;
            }
            let mut status = self.poll_metadata(frame_hint);
            deadlines.corruption = self.poll_video(control, &status)?;
            let metadata_failed = self.metadata.monitor.is_some()
                && status.state == VideoMetadataState::Failed
                && !self.metadata.open_pending;
            if let Some(devices) = self.recovery.take_inventory(Instant::now())? {
                self.apply_inventory(control, &devices, metadata_failed)?;
                status = self.metadata_status();
            }
            let video_geometry = self.update_geometry(control, &status);
            let playback_status = control.current_status();
            self.mark_recovered(playback_status.as_ref(), &status);
            let audio_now = Instant::now();
            let mut audio_reset_failure = None;
            let audio_view = if let Some(audio) = self.audio.as_mut() {
                let view = audio.update(control, audio_now)?;
                audio_reset_failure = audio.take_reset_failure();
                Some(view)
            } else {
                None
            };
            if let Some(message) = audio_reset_failure {
                self.presentation.osd.message(message, audio_now);
            }
            let audio_state = audio_view.map(|(state, _)| state);
            deadlines.audio = audio_view.and_then(|(_, deadline)| deadline);
            self.update_information(playback_status.as_ref(), &status, audio_state);
            let ui_status = self.video_status(playback_status.as_ref(), &status, audio_state);
            (deadlines.paste, deadlines.jiggler) = self.poll_input_tasks(control);
            self.poll_ocr(control);
            let (presentation_now, keep_osd_visible) =
                self.present(control, ui_status, video_geometry);
            self.wait_for_work(
                control,
                playback_status.as_ref(),
                metadata_failed,
                deadlines,
                presentation_now,
                keep_osd_visible,
            )?;
        }
    }

    fn process_ui_events(&mut self, control: &mut ApplicationSide) -> io::Result<bool> {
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
                        self.capture.video_rectangle = update.video_rectangle;
                    }
                    if update.status.failure.is_some()
                        || matches!(
                            update.status.state,
                            PlaybackState::Stopping | PlaybackState::Stopped
                        )
                    {
                        if self.region_selection.is_some() || self.area_action.is_some() {
                            self.cancel_local_selection(control);
                        }
                        self.ocr.cancel();
                        self.active_image_operation = None;
                        self.pending_ocr_languages = None;
                    }
                }
                UiEvent::CompositorGpu(gpu) => {
                    self.compositor_gpu = gpu;
                }
                UiEvent::Capture(update) => {
                    if let Some(effect) = self.input.capture.feedback(update, Instant::now())
                        && let Some(mode) = apply_capture_effect(
                            effect,
                            control,
                            &mut self.input.keyboard,
                            &mut self.input.pointer,
                            &mut self.presentation.osd,
                            &mut self.input.hid,
                            &mut self.input.state,
                        )
                    {
                        self.input.mode = mode;
                    }
                }
                UiEvent::AppLayout(app_layout) => {
                    log::info!("Local shortcut layout: {}", app_layout.name());
                    self.input
                        .keyboard
                        .set_app_layout(app_layout)
                        .map_err(io::Error::other)?;
                }
                UiEvent::KeyboardLayouts(layouts) => {
                    self.ocr.set_layouts(layouts, control.wakeup());
                }
                UiEvent::Keyboard(event) => {
                    self.handle_keyboard_event(control, event);
                }
                UiEvent::Pointer(event) => {
                    let now = Instant::now();
                    if self.region_selection.is_some() {
                        let outcome = self
                            .region_selection
                            .as_mut()
                            .and_then(|session| session.dialog.handle_pointer(event, now));
                        if outcome.is_some() {
                            self.finish_region_selection(control, outcome);
                        }
                    } else if self.area_action.is_some() {
                        // Keep the selected area visible while the action menu is open.
                    } else if self.zoom_controls_active() {
                        if event != pointer::PointerEvent::Leave {
                            self.input.hid.jiggler.activity(now);
                        }
                        self.handle_zoom_pointer(event);
                    } else {
                        if event != pointer::PointerEvent::Leave {
                            self.input.hid.jiggler.activity(now);
                        }
                        apply_pointer_event(
                            event,
                            &mut self.input.pointer,
                            &self.input.keyboard,
                            self.input.mode,
                            &self.input.capture,
                            &mut self.input.hid,
                            &mut self.input.state,
                        );
                    }
                }
                UiEvent::Clipboard(result) => {
                    self.presentation
                        .paste
                        .receive(result, &mut self.input.keyboard);
                }
                UiEvent::Screenshot(result) => match result {
                    Ok(path) => {
                        log::info!("Screenshot saved: {}", path.display());
                        let name = path
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| path.display().to_string());
                        self.presentation
                            .osd
                            .message(format!("Screenshot saved: {name}"), Instant::now());
                    }
                    Err(error) => {
                        log::warn!("Screenshot failed: {error}");
                        self.presentation
                            .osd
                            .message(format!("Screenshot failed: {error}"), Instant::now());
                    }
                },
                UiEvent::ImageResult { purpose, result } => {
                    if self.active_image_operation != Some(purpose) {
                        log::warn!("Ignoring unexpected image capture result");
                        continue;
                    }
                    match (purpose, result) {
                        (ImagePurpose::ClipboardImage, Ok(bytes)) => {
                            control.request_clipboard_write(ClipboardContent::Image(bytes));
                        }
                        (ImagePurpose::ClipboardImage, Err(error)) => {
                            self.active_image_operation = None;
                            log::warn!("Cannot capture selected area: {error}");
                            self.presentation
                                .osd
                                .message(format!("Copy image failed: {error}"), Instant::now());
                        }
                        (ImagePurpose::Ocr, Ok(bytes)) => {
                            let Some(languages) = self.pending_ocr_languages.take() else {
                                self.active_image_operation = None;
                                log::warn!("OCR image result arrived without a pending request");
                                continue;
                            };
                            match self.ocr.start_task(bytes, languages, control.wakeup()) {
                                Ok(()) => self
                                    .presentation
                                    .osd
                                    .message("Recognizing text...", Instant::now()),
                                Err(error) => {
                                    self.active_image_operation = None;
                                    log::warn!("Cannot start OCR: {error}");
                                    self.presentation
                                        .osd
                                        .message(format!("OCR failed: {error}"), Instant::now());
                                }
                            }
                        }
                        (ImagePurpose::Ocr, Err(error)) => {
                            self.active_image_operation = None;
                            self.pending_ocr_languages = None;
                            log::warn!("Cannot capture selected area for OCR: {error}");
                            self.presentation
                                .osd
                                .message(format!("OCR failed: {error}"), Instant::now());
                        }
                    }
                }
                UiEvent::ClipboardWrite { kind, result } => {
                    let operation = match kind {
                        ClipboardWriteKind::Image => ImagePurpose::ClipboardImage,
                        ClipboardWriteKind::Text => ImagePurpose::Ocr,
                    };
                    match (kind, result) {
                        (ClipboardWriteKind::Image, Ok(())) => {
                            log::info!("Area image copied to clipboard");
                            self.presentation
                                .osd
                                .message("Image copied to clipboard", Instant::now());
                        }
                        (ClipboardWriteKind::Image, Err(error)) => {
                            log::warn!("Cannot copy image to clipboard: {error}");
                            self.presentation
                                .osd
                                .message(format!("Copy image failed: {error}"), Instant::now());
                        }
                        (ClipboardWriteKind::Text, Ok(())) => {
                            log::info!("OCR text copied to clipboard");
                            self.presentation
                                .osd
                                .message("Text copied to clipboard", Instant::now());
                        }
                        (ClipboardWriteKind::Text, Err(error)) => {
                            log::warn!("Cannot copy text to clipboard: {error}");
                            self.presentation
                                .osd
                                .message(format!("Copy text failed: {error}"), Instant::now());
                        }
                    }
                    if self.active_image_operation == Some(operation) {
                        self.active_image_operation = None;
                    }
                }
                UiEvent::Closing => log::debug!("UI closing"),
            }
        }
        Ok(frame_hint)
    }

    fn handle_keyboard_event(
        &mut self,
        control: &mut ApplicationSide,
        event: keyboard::KeyboardEvent,
    ) {
        if matches!(
            event,
            keyboard::KeyboardEvent::Leave(_) | keyboard::KeyboardEvent::Overflow
        ) {
            self.presentation.view.end_drag();
        }
        if self.region_selection.is_some() {
            let now = Instant::now();
            let outcome = match event {
                keyboard::KeyboardEvent::Key { key, state, .. } => self
                    .region_selection
                    .as_mut()
                    .and_then(|session| session.dialog.handle_key(key, state, now)),
                keyboard::KeyboardEvent::Leave(_) => {
                    if let Some(session) = self.region_selection.as_mut() {
                        session.dialog.focus_lost();
                    }
                    None
                }
                keyboard::KeyboardEvent::Overflow => Some(region_selection::Outcome::Cancelled),
                keyboard::KeyboardEvent::Enter(_) => None,
            };
            self.input.keyboard.suppress(event, now);
            if outcome.is_some() {
                self.finish_region_selection(control, outcome);
            }
            return;
        }
        if self.area_action.is_some() {
            if matches!(
                event,
                keyboard::KeyboardEvent::Key {
                    key: HidKey::Escape,
                    state: ButtonState::Pressed,
                    ..
                }
            ) {
                let now = Instant::now();
                self.input.keyboard.suppress(event, now);
                self.escape_area_action();
                return;
            }
            if matches!(event, keyboard::KeyboardEvent::Overflow) {
                let now = Instant::now();
                self.input.keyboard.suppress(event, now);
                self.cancel_area_action(control);
                return;
            }
        }
        let effects = handle_keyboard_input(
            event,
            &mut self.input.keyboard,
            &mut self.input.mode,
            &mut self.input.hid,
            Instant::now(),
        );
        let scaler_connected = self.scaler.as_ref().is_some_and(scaler::Control::connected);
        let effects = apply_reset_effects(
            effects,
            ResetContext {
                control,
                keyboard: &mut self.input.keyboard,
                scaler: self.scaler.as_mut(),
                scaler_connected,
                audio: self.audio.as_mut(),
                hid_control: &mut self.input.control,
                hid: &mut self.input.hid,
                hid_state: &mut self.input.state,
                presentation: &mut self.presentation,
                corruption: &mut self.capture.corruption,
                stall_recovery: &mut self.capture.stall_recovery,
                stall_handover: &mut self.capture.stall_handover,
                video_pending: &mut self.capture.reset_pending,
            },
        );
        let (effects, audio_pause_toggle) = take_audio_pause_effect(effects);
        if audio_pause_toggle && let Some(audio) = &mut self.audio {
            let paused = audio.toggle_pause();
            if paused {
                log::info!("Audio paused");
                self.presentation
                    .osd
                    .message("Audio paused", Instant::now());
            } else {
                log::info!("Audio resumed");
                self.presentation
                    .osd
                    .message("Audio resumed", Instant::now());
            }
        }
        let (effects, show_information) = take_information_effect(effects);
        if show_information {
            self.information_status.open_manual();
        }
        let screenshot_requests = screenshot_request_count(&effects);
        let region_screenshot_requests = region_screenshot_request_count(&effects);
        let area_screenshot_requests = effects
            .iter()
            .filter(|effect| {
                matches!(
                    effect,
                    keyboard::Effect::Command(actions::Command::SaveAreaScreenshot)
                )
            })
            .count();
        let area_copy_image_requests = effects
            .iter()
            .filter(|effect| {
                matches!(
                    effect,
                    keyboard::Effect::Command(actions::Command::CopyAreaImage)
                )
            })
            .count();
        let start_area_ocr = effects.iter().any(|effect| {
            matches!(
                effect,
                keyboard::Effect::Command(actions::Command::StartAreaOcr)
            )
        });
        let ocr_commands: Vec<actions::Command> = effects
            .iter()
            .filter_map(|effect| match effect {
                keyboard::Effect::Command(
                    command @ (actions::Command::ToggleOcrLanguage(_)
                    | actions::Command::OcrNextPage
                    | actions::Command::OcrPreviousPage
                    | actions::Command::ConfirmOcr
                    | actions::Command::OpenOcrLanguagesHelp),
                ) => Some(command.clone()),
                _ => None,
            })
            .collect();
        if let Some(menu) = apply_keyboard_effects(
            effects,
            control,
            &mut self.input.mode,
            &mut self.presentation,
            &mut self.input.hid,
            &mut self.input.state,
            &mut self.input.pointer,
        ) {
            self.input.keyboard.show_menu(menu);
        }
        if screenshot_requests > 0 {
            let output_dimensions = self
                .capture
                .geometry
                .resolve_with_scaler(
                    self.presentation.scale.settings,
                    control
                        .current_status()
                        .and_then(|status| status.capture_dimensions),
                    self.scaler
                        .as_ref()
                        .and_then(|scaler| scaler.view.geometry()),
                )
                .zip(
                    control
                        .current_status()
                        .and_then(|status| status.capture_dimensions),
                )
                .map(|(geometry, capture)| geometry.transformation.screenshot_dimensions(capture));
            for _ in 0..screenshot_requests {
                control.request_screenshot(ScreenshotRequest {
                    directory: self.screenshot_dir.clone(),
                    output_dimensions,
                    region: None,
                });
            }
        }
        if area_screenshot_requests > 0 {
            self.finish_area_action(control, AreaAction::SaveFile);
        } else if area_copy_image_requests > 0 {
            self.finish_area_action(control, AreaAction::CopyImage);
        } else if start_area_ocr {
            self.open_ocr_languages(control);
        } else {
            self.handle_ocr_commands(control, ocr_commands);
        }
        self.reconcile_area_action(control);
        if region_screenshot_requests > 0 {
            self.start_capture_area_selection(control, Instant::now());
        }
        self.presentation
            .scale
            .panel
            .show_requested(&mut self.input.keyboard);
        self.presentation
            .mouse
            .panel
            .show_requested(&mut self.input.keyboard);
        self.presentation
            .view
            .panel
            .show_requested(&mut self.input.keyboard);
        sync_input_capture(
            &mut self.input.capture,
            &mut self.input.mode,
            control,
            &mut self.input.hid,
            &mut self.input.state,
        );
        let local_selection = self.local_selection_active();
        cancel_inactive_pointer(
            &mut self.input.pointer,
            &self.input.keyboard,
            self.input.mode,
            &self.input.capture,
            &mut self.input.hid,
            &mut self.input.state,
            local_selection,
        );
    }

    fn poll_hid(&mut self, control: &mut ApplicationSide) -> Option<Instant> {
        let target_deadline = hid::poll(
            &mut self.input.hid,
            &mut self.input.state,
            &mut self.input.control,
            Instant::now(),
        );
        if self.input.previous_state != self.input.state {
            if target_down_edge(self.input.previous_state, self.input.state) {
                self.capture.target_down_at = Some(Instant::now());
                log::info!("TARGET unavailable; extending the video stall recovery allowance");
            } else if self.input.state != ManagerState::WaitingForTarget {
                self.capture.target_down_at = None;
            }
            self.input.previous_state = self.input.state;
        }
        if self.input.control.take_reset_failure() {
            self.presentation
                .osd
                .message("HID reset failed", Instant::now());
        }
        sync_input_capture(
            &mut self.input.capture,
            &mut self.input.mode,
            control,
            &mut self.input.hid,
            &mut self.input.state,
        );
        if let Some(effect) = self.input.capture.expire(Instant::now())
            && let Some(mode) = apply_capture_effect(
                effect,
                control,
                &mut self.input.keyboard,
                &mut self.input.pointer,
                &mut self.presentation.osd,
                &mut self.input.hid,
                &mut self.input.state,
            )
        {
            self.input.mode = mode;
        }
        let repeat_effects = self.input.keyboard.process_deadlines(Instant::now());
        if !repeat_effects.is_empty()
            && let Some(menu) = apply_keyboard_effects(
                repeat_effects,
                control,
                &mut self.input.mode,
                &mut self.presentation,
                &mut self.input.hid,
                &mut self.input.state,
                &mut self.input.pointer,
            )
        {
            self.input.keyboard.show_menu(menu);
        }
        target_deadline
    }

    fn poll_metadata(&mut self, frame_hint: bool) -> VideoMetadataStatus {
        if frame_hint && let Some(monitor) = &mut self.metadata.monitor {
            monitor.request_burst_until(
                Instant::now() + corruption::STALL_GRACE + METADATA_BURST_MARGIN,
            );
        }
        if let Some(scaler) = &mut self.scaler {
            scaler.poll();
        }
        while let Some(notification) = self
            .metadata
            .monitor
            .as_mut()
            .and_then(|monitor| monitor.poll_notification())
        {
            match notification {
                VideoMetadataNotification::Failure(error) => {
                    self.metadata.failure = Some((error.failure(), error.reason().to_owned()));
                    log::warn!("Video metadata failed: {error:?}");
                }
                VideoMetadataNotification::StateChanged(state) => {
                    log::debug!("Video metadata: {state:?}");
                    if matches!(
                        state,
                        VideoMetadataState::Opening | VideoMetadataState::Ready
                    ) {
                        self.metadata.failure = None;
                    }
                    if matches!(
                        state,
                        VideoMetadataState::Ready | VideoMetadataState::Failed
                    ) {
                        self.metadata.open_pending = false;
                    }
                }
                VideoMetadataNotification::MetadataUpdated(_) => {}
            }
        }
        self.metadata_status()
    }

    fn metadata_status(&self) -> VideoMetadataStatus {
        self.metadata
            .monitor
            .as_ref()
            .map_or_else(VideoMetadataStatus::default, |monitor| {
                monitor.current_status()
            })
    }

    fn poll_video(
        &mut self,
        control: &mut ApplicationSide,
        status: &VideoMetadataStatus,
    ) -> io::Result<Option<Instant>> {
        let now = Instant::now();
        if let Some(stall) = &mut self.capture.stall_recovery
            && !stall.ready
            && now >= stall.deadline
        {
            stall.ready = true;
            log::warn!("Stall recovery: capture rediscovery timed out; using the last known path");
        }
        let target_down_until = self
            .capture
            .target_down_at
            .map(|down_at| down_at + TARGET_DOWN_ALLOWANCE);
        if let Some(until) = target_down_until
            && until > now
            && status.state == VideoMetadataState::Ready
            && let Some(monitor) = &mut self.metadata.monitor
        {
            monitor.request_burst_until(until + METADATA_BURST_MARGIN);
        }
        let restart_ready = self
            .capture
            .stall_recovery
            .as_ref()
            .is_none_or(|stall| stall.ready);
        poll_video_reset(
            &mut self.capture.reset_pending,
            control,
            self.capture.path.as_deref(),
            &mut self.presentation.osd,
        );
        let playback_before = control.current_status();
        let action = self.capture.corruption.update(
            now,
            playback_before.as_ref(),
            status,
            restart_ready,
            target_down_until,
        );
        let corruption_deadline = self.apply_corruption_action(control, action)?;
        if playback_before
            .as_ref()
            .is_some_and(|playback| playback.failure.is_some())
        {
            self.capture.stall_recovery = None;
            self.capture.stall_handover = false;
        }
        if self.capture.stall_handover
            && control
                .current_status()
                .is_none_or(|playback| playback.state == PlaybackState::Stopped)
        {
            self.capture.path = None;
            self.capture.stall_handover = false;
        }
        Ok(corruption_deadline)
    }

    fn apply_corruption_action(
        &mut self,
        control: &mut ApplicationSide,
        action: corruption::Action,
    ) -> io::Result<Option<Instant>> {
        Ok(match action {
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
                    self.capture.stall_recovery = Some(StallRecoveryState {
                        ready: false,
                        deadline: now + STALL_REDISCOVERY_TIMEOUT,
                    });
                }
                None
            }
            corruption::Action::Restart(reason) => {
                if let Some(path) = &self.capture.path {
                    match reason {
                        corruption::Reason::Corruption => {
                            log::info!(
                                "Restarting video capture after corrupted frames: {}",
                                path.display()
                            );
                        }
                        corruption::Reason::Stall => {
                            log::info!(
                                "Restarting video capture after stalled frames: {}",
                                path.display()
                            );
                        }
                    }
                    control.start_playback(path.clone())?;
                } else {
                    self.capture.corruption.abort();
                    log::warn!("Cannot restart video capture: no capture path available");
                }
                self.capture.stall_recovery = None;
                None
            }
        })
    }

    fn apply_inventory(
        &mut self,
        control: &mut ApplicationSide,
        devices: &[Device],
        metadata_failed: bool,
    ) -> io::Result<()> {
        // The scanner never selects a backend: reuse the matchers and owners
        // selected at startup, with fresh node paths.
        let capture_failed = capture_needs_recovery(control.current_status().as_ref());
        let scaler_candidates = self.selection.scaler.candidates(devices);
        let hid_candidates = self.selection.hid.candidates(devices);
        let capture_candidates = self.selection.capture.candidates(devices);
        self.information_status
            .set_presence(Backend::Scaler, !scaler_candidates.is_empty());
        self.information_status
            .set_presence(Backend::Hid, !hid_candidates.is_empty());
        self.information_status
            .set_presence(Backend::VideoCapture, !capture_candidates.is_empty());
        self.reconnect_scaler(&scaler_candidates);
        self.reconnect_hid(&hid_candidates)?;
        let selected_capture = select_capture(&self.selection.capture, &capture_candidates);
        let metadata_candidates = self.selection.metadata.candidates(devices);
        self.information_status
            .set_presence(Backend::VideoMetadata, !metadata_candidates.is_empty());
        self.update_capture_selection(control, &selected_capture, capture_failed)?;
        self.reconnect_metadata(&metadata_candidates, metadata_failed)?;
        Ok(())
    }

    fn update_capture_selection(
        &mut self,
        control: &mut ApplicationSide,
        selected_capture: &io::Result<Option<&Device>>,
        capture_failed: bool,
    ) -> io::Result<()> {
        let capture_selected = matches!(selected_capture, Ok(Some(_)));
        self.capture.present = capture_selected;
        if capture_selected {
            self.information_status.track(Backend::VideoCapture);
            self.information_status
                .set_presence(Backend::VideoCapture, true);
        }
        self.presentation.information.capture_usb_speed_kbps = match selected_capture {
            Ok(Some(device)) => device.usb_link_speed_kbps(),
            _ => None,
        };
        let newly_slow = match selected_capture {
            Ok(Some(device)) => self.capture.usb_warning.update(Some(device)),
            Ok(None) => self.capture.usb_warning.update(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                self.capture.usb_warning.update(None)
            }
            Err(_) => false,
        };
        if newly_slow {
            self.information_status.open_manual();
        }
        self.capture.usb = match selected_capture {
            Ok(Some(device)) => capture::usb_status(Some(device)),
            Ok(None) => capture::usb_status(None),
            Err(error) if error.kind() == io::ErrorKind::NotFound => capture::usb_status(None),
            Err(_) => ui_status::UsbStatus::Unknown,
        };
        if let Ok(selected) = selected_capture {
            let identity = selected
                .as_ref()
                .map(|device| (device.devnode.clone(), device.usb_link_speed_kbps()));
            if self.capture.identity != identity {
                if self.capture.identity.is_some() || identity.is_some() {
                    self.capture.corruption.rearmed();
                }
                self.capture.identity = identity;
            }
        }
        self.recover_stalled_capture(selected_capture);
        if capture_failed || self.capture.path.is_none() {
            match selected_capture {
                Ok(Some(device)) => {
                    self.presentation.information.capture = Some((*device).clone());
                    let path = device.devnode.clone();
                    self.capture.path = Some(path.clone());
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
        Ok(())
    }

    fn recover_stalled_capture(&mut self, selected_capture: &io::Result<Option<&Device>>) {
        if self.capture.stall_recovery.is_some() {
            match selected_capture {
                Ok(Some(device)) => {
                    self.presentation.information.capture = Some((*device).clone());
                    let path = device.devnode.clone();
                    if self.capture.path.as_ref() != Some(&path) {
                        log::info!(
                            "Stall recovery: refreshed video capture: {}",
                            describe_device(device)
                        );
                    }
                    self.capture.path = Some(path);
                    if let Some(stall) = &mut self.capture.stall_recovery {
                        stall.ready = true;
                    }
                }
                Ok(None) => {
                    log::info!(
                        "Stall recovery: video capture not found; deferring to startup recovery"
                    );
                    self.capture.stall_recovery = None;
                    self.capture.stall_handover = true;
                    self.capture.corruption.abort();
                }
                Err(error) => {
                    log::warn!("Stall recovery: cannot select video capture: {error}");
                    self.capture.stall_recovery = None;
                    self.capture.stall_handover = true;
                    self.capture.corruption.abort();
                }
            }
        }
    }

    fn reconnect_metadata(
        &mut self,
        metadata_candidates: &[&Device],
        metadata_failed: bool,
    ) -> io::Result<()> {
        let metadata_needs_open =
            self.metadata.monitor.is_some() && (!self.metadata.device_present || metadata_failed);
        if metadata_needs_open && let Some(monitor) = self.metadata.monitor.as_mut() {
            match select_one("capture metadata", metadata_candidates) {
                Ok(device) => match monitor.open(device.clone()) {
                    Ok(()) => {
                        self.presentation.information.metadata = Some(device.clone());
                        self.metadata.device_present = true;
                        self.metadata.open_pending = true;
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
        Ok(())
    }

    fn reconnect_scaler(&mut self, scaler_candidates: &[&Device]) {
        if let Some(scaler) = self
            .scaler
            .as_mut()
            .filter(|scaler| scaler.needs_recovery())
        {
            match select_optional_one("Scaler", scaler_candidates) {
                Ok(Some(device)) => match scaler.reopen(device.clone()) {
                    Ok(()) => log::info!("Reconnecting scaler: {}", describe_device(device)),
                    Err(crate::hardware::ScalerMonitorSubmitError::QueueFull) => {}
                    Err(error) => log::warn!("Cannot submit scaler reconnection: {error:?}"),
                },
                Ok(None) => log::debug!("Waiting for scaler control port"),
                Err(error) => log::warn!("Cannot select scaler replacement: {error}"),
            }
        }
    }

    fn reconnect_hid(&mut self, hid_candidates: &[&Device]) -> io::Result<()> {
        if self.input.control.needs_recovery(self.input.state) {
            let selected = if self.selection.hid.is_required() {
                select_one("HID controller", hid_candidates).map(Some)
            } else {
                select_optional_one("HID controller", hid_candidates)
            };
            match selected {
                Ok(Some(device)) => {
                    match self.input.control.reopen(
                        &mut self.input.hid,
                        &mut self.input.state,
                        device.clone(),
                    ) {
                        Ok(()) => {
                            self.presentation.information.hid = Some(device.clone());
                            log::info!("Reconnecting HID controller: {}", describe_device(device));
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
        Ok(())
    }

    fn update_geometry(
        &mut self,
        control: &ApplicationSide,
        status: &VideoMetadataStatus,
    ) -> Option<geometry::VideoGeometry> {
        if let Some(scaler) = &mut self.scaler {
            scaler.poll();
            if let Some(dimensions) = scaler.view.source_dimensions() {
                self.capture.geometry.update_dimensions(dimensions);
            }
        } else if let Some(latest) = &status.latest {
            self.capture.geometry.update(latest);
        }
        let scaler_connected = self.scaler.as_ref().is_some_and(scaler::Control::connected);
        if !scaler_connected
            && self
                .input
                .keyboard
                .menu()
                .is_some_and(|menu| actions::has_reset_scaler(&menu))
        {
            self.input.keyboard.cancel_gestures();
        }
        let video_geometry = self.capture.geometry.resolve_with_scaler(
            self.presentation.scale.settings,
            control
                .current_status()
                .and_then(|status| status.capture_dimensions),
            self.scaler
                .as_ref()
                .and_then(|scaler| scaler.view.geometry()),
        );
        self.presentation
            .mouse
            .update_layout(self.capture.video_rectangle, video_geometry);
        self.presentation
            .mouse
            .set_zoom(self.presentation.view.zoom());
        self.input
            .pointer
            .set_motion_scale(self.presentation.mouse.motion_scale());
        video_geometry
    }

    fn mark_recovered(
        &mut self,
        playback_status: Option<&PlaybackStatus>,
        status: &VideoMetadataStatus,
    ) {
        if playback_status.is_some_and(|playback| {
            playback.state == PlaybackState::Playing && playback.failure.is_none()
        }) && status.state == VideoMetadataState::Ready
            && !self.metadata.open_pending
            && self.input.control.is_connected(self.input.state)
            && self.scaler.as_ref().is_none_or(|scaler| scaler.connected())
        {
            self.recovery.recovered();
        }
    }

    fn update_information(
        &mut self,
        playback_status: Option<&PlaybackStatus>,
        status: &VideoMetadataStatus,
        audio_state: Option<ui_status::AudioStatus>,
    ) {
        if let Some(audio) = &self.audio {
            self.information_status
                .set_presence(Backend::Audio, audio.source_present());
        }
        let mut capture_update = information::capture_update(playback_status);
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
                self.capture
                    .path
                    .as_deref()
                    .and_then(crate::hardware::permission_denied)
                    .map(|error| error.to_string())
            },
            &mut self.capture.access_checked,
            &mut self.capture.permission_error,
        ) {
            capture_update =
                StatusUpdate::Settled(UiState::Problem(DeviceFailure::PermissionDenied));
            capture_reason = Some(access_error);
        }
        self.information_status.update_with_reason(
            Backend::VideoCapture,
            capture_update,
            capture_reason,
        );
        let metadata_kind = self.metadata.failure.as_ref().map(|(failure, _)| *failure);
        let metadata_reason = if status.state == VideoMetadataState::Failed {
            self.metadata
                .failure
                .as_ref()
                .map(|(_, reason)| reason.clone())
        } else {
            None
        };
        self.information_status.update_with_reason(
            Backend::VideoMetadata,
            information::metadata_update(status.state, metadata_kind),
            metadata_reason,
        );
        let hid_update = self.input.control.status_update(self.input.state);
        let hid_reason = self.input.control.status_reason(self.input.state);
        self.information_status
            .update_with_reason(Backend::Hid, hid_update, hid_reason);
        if let Some(scaler) = &self.scaler {
            self.information_status.update_with_reason(
                Backend::Scaler,
                scaler.status_update(),
                scaler.status_reason(),
            );
        }
        if let Some(audio_status) = audio_state {
            self.information_status
                .update(Backend::Audio, information::audio_update(audio_status));
        }
        self.apply_tones(playback_status, status, audio_state);
        self.update_information_details(playback_status, status, audio_state);
        self.information_panel
            .sync(&mut self.information_status, &mut self.input.keyboard);
    }

    fn apply_tones(
        &mut self,
        playback_status: Option<&PlaybackStatus>,
        status: &VideoMetadataStatus,
        audio_state: Option<ui_status::AudioStatus>,
    ) {
        if playback_status.is_some_and(|playback| {
            ui_status::playback_available(playback) && playback.frames != FrameState::Recent
        }) || matches!(self.capture.usb, ui_status::UsbStatus::BelowPreferred(_))
        {
            self.information_status
                .set_tone(Backend::VideoCapture, MenuTone::Attention);
        }
        if status.state == VideoMetadataState::Ready
            && status
                .latest
                .is_some_and(|reading| reading.signal == SignalState::Absent)
        {
            self.information_status
                .set_tone(Backend::VideoMetadata, MenuTone::Attention);
        }
        if self.input.state == ManagerState::WaitingForTarget {
            self.information_status
                .set_tone(Backend::Hid, MenuTone::Attention);
        }
        if self.scaler.as_ref().is_some_and(|scaler| {
            scaler.signal_present() == Some(false)
                || scaler.is_degraded()
                || (scaler.connected() && !scaler.mapping_available())
        }) {
            self.information_status
                .set_tone(Backend::Scaler, MenuTone::Attention);
        }
        if audio_state == Some(ui_status::AudioStatus::Paused) {
            self.information_status
                .set_tone(Backend::Audio, MenuTone::Unsupported);
        }
    }

    fn update_information_details(
        &mut self,
        playback_status: Option<&PlaybackStatus>,
        status: &VideoMetadataStatus,
        audio_state: Option<ui_status::AudioStatus>,
    ) {
        // State and visibility stay current every iteration; display identities
        // and text are only materialized for the visible panel.
        if self.information_status.is_visible() {
            self.information_status.set_device(
                Backend::VideoCapture,
                self.presentation
                    .information
                    .capture
                    .as_ref()
                    .map(|device| {
                        DeviceIdentity::from_device(
                            device,
                            V4lCapture::display_name(device).map(str::to_owned),
                        )
                    }),
            );
            self.information_status.set_device(
                Backend::VideoMetadata,
                self.presentation
                    .information
                    .metadata
                    .as_ref()
                    .map(|device| {
                        DeviceIdentity::from_device(
                            device,
                            Ms21xxMetadata::display_name(device).map(str::to_owned),
                        )
                    }),
            );
            self.information_status.set_device(
                Backend::Hid,
                self.presentation.information.hid.as_ref().map(|device| {
                    DeviceIdentity::from_device(
                        device,
                        Ch9329HidTransport::display_name(device).map(str::to_owned),
                    )
                }),
            );
            self.information_status.set_device(
                Backend::Scaler,
                self.scaler.as_ref().map(|scaler| {
                    DeviceIdentity::from_device(scaler.device(), scaler.display_name())
                }),
            );
            self.information_status.set_device(
                Backend::Audio,
                self.audio.as_ref().map(|audio| {
                    let source = audio.source();
                    DeviceIdentity {
                        path: None,
                        usb_id: source.usb_id(),
                        name: source.description.clone(),
                    }
                }),
            );
            self.information_status.set_info(
                Backend::VideoCapture,
                information::capture_info(
                    playback_status,
                    self.presentation.information.capture_usb_speed_kbps,
                    self.presentation
                        .information
                        .capture
                        .as_ref()
                        .and_then(V4lCapture::preferred_usb_link_speed_kbps),
                    self.compositor_gpu.as_deref(),
                ),
            );
            self.information_status
                .set_info(Backend::VideoMetadata, information::metadata_info(status));
            self.information_status
                .set_info(Backend::Hid, information::hid_info(self.input.state));
            if let Some(scaler) = &self.scaler {
                self.information_status
                    .set_info(Backend::Scaler, scaler.status_lines());
            }
            self.information_status
                .set_info(Backend::Audio, information::audio_info(audio_state));
            self.information_status.set_usb_note(information::usb_note(
                self.presentation.information.capture_usb_speed_kbps,
                self.presentation
                    .information
                    .capture
                    .as_ref()
                    .and_then(V4lCapture::preferred_usb_link_speed_kbps),
            ));
        }
    }

    fn video_status(
        &self,
        playback_status: Option<&PlaybackStatus>,
        status: &VideoMetadataStatus,
        audio_state: Option<ui_status::AudioStatus>,
    ) -> UiStatus {
        let mut ui_status = UiStatus::from_video(playback_status, status);
        ui_status.audio = audio_state;
        if let Some(scaler) = &self.scaler {
            scaler
                .view
                .apply_ui(&mut ui_status, status, playback_status);
        }
        ui_status.usb = self.capture.usb;
        ui_status.capture_present = self.capture.present;
        ui_status.resolve_capture_problem(playback_status);
        ui_status
    }

    fn zoom_controls_active(&self) -> bool {
        self.presentation
            .view
            .controls_visible(self.input.keyboard.menu().as_ref())
    }

    fn local_selection_active(&self) -> bool {
        self.region_selection.is_some() || self.area_action.is_some() || self.zoom_controls_active()
    }

    fn handle_zoom_pointer(&mut self, event: pointer::PointerEvent) {
        use crate::hid_input::{ButtonState, MouseButton};
        use pointer::{PointerEvent, RelativeEvent};

        let ctrl = self.input.keyboard.is_held(HidKey::LeftCtrl)
            || self.input.keyboard.is_held(HidKey::RightCtrl);
        let rectangle = self.capture.video_rectangle;
        match event {
            PointerEvent::Motion(location) => {
                self.presentation
                    .view
                    .drag_absolute(location.position, location.rectangle);
            }
            PointerEvent::Button {
                location,
                button,
                state,
            } => {
                if button == MouseButton::Left {
                    match state {
                        ButtonState::Pressed => {
                            if let Some(location) = location {
                                let (left, top, width, height) = location.rectangle;
                                let (x, y) = location.position;
                                if width > 0
                                    && height > 0
                                    && x >= f64::from(left)
                                    && x < f64::from(left + width)
                                    && y >= f64::from(top)
                                    && y < f64::from(top + height)
                                {
                                    self.presentation.view.start_drag(Some((x, y)));
                                }
                            }
                        }
                        ButtonState::Released => self.presentation.view.end_drag(),
                    }
                }
            }
            PointerEvent::Wheel { location, delta } => {
                self.handle_zoom_wheel(delta, ctrl, location.view_point());
            }
            PointerEvent::Relative { capture, event } => {
                if self.input.capture.active_id() != Some(capture) {
                    return;
                }
                match event {
                    RelativeEvent::Motion(motion) => {
                        self.presentation
                            .view
                            .drag_relative((motion.dx, motion.dy), rectangle);
                    }
                    RelativeEvent::Button {
                        button: MouseButton::Left,
                        state: ButtonState::Pressed,
                    } => self.presentation.view.start_drag(None),
                    RelativeEvent::Button {
                        button: MouseButton::Left,
                        state: ButtonState::Released,
                    } => self.presentation.view.end_drag(),
                    RelativeEvent::Wheel { delta } => self.handle_zoom_wheel(delta, ctrl, None),
                    RelativeEvent::Button { .. } => {}
                }
            }
            PointerEvent::Leave => self.presentation.view.end_drag(),
        }
    }

    fn handle_zoom_wheel(&mut self, delta: f64, ctrl: bool, view_point: Option<(f64, f64)>) {
        if ctrl {
            self.presentation.view.wheel_zoom(delta, view_point);
            self.presentation
                .mouse
                .set_zoom(self.presentation.view.zoom());
            self.input
                .pointer
                .set_motion_scale(self.presentation.mouse.motion_scale());
        } else {
            self.presentation.view.wheel_scroll(delta);
        }
    }

    fn start_capture_area_selection(&mut self, control: &mut ApplicationSide, now: Instant) {
        let initial = self.latest_capture_area_selection;
        self.start_region_selection(control, now, initial);
    }

    fn start_region_selection(
        &mut self,
        control: &mut ApplicationSide,
        now: Instant,
        initial: Option<NormalizedRect>,
    ) {
        if self.local_selection_active() {
            return;
        }
        let target_dimensions = control
            .current_status()
            .and_then(|status| status.capture_dimensions);
        let Some(target_dimensions) = target_dimensions else {
            self.presentation
                .osd
                .message("No video available for area selection", now);
            return;
        };
        if self.capture.video_rectangle.is_none() {
            self.presentation
                .osd
                .message("No video available for area selection", now);
            return;
        }
        let previous_mode = self.input.mode;
        self.region_selection = Some(RegionSelectionSession {
            dialog: region_selection::RegionSelection::with_rect(
                region_selection::Request {
                    accent: region_selection::SCREENSHOT_ACCENT,
                    hint: "Drag or arrows/HJKL; Tab: corner/move; Enter: confirm; O: hide; Esc: cancel"
                        .into(),
                },
                initial,
                target_dimensions,
            ),
            previous_mode,
        });
        self.input.mode = ui_status::InputMode::Absolute;
        self.input.keyboard.neutralize_holds();
        cancel_inactive_pointer(
            &mut self.input.pointer,
            &self.input.keyboard,
            self.input.mode,
            &self.input.capture,
            &mut self.input.hid,
            &mut self.input.state,
            true,
        );
        check_hid_input(self.input.hid.release_all(), &mut self.input.state);
        sync_input_capture(
            &mut self.input.capture,
            &mut self.input.mode,
            control,
            &mut self.input.hid,
            &mut self.input.state,
        );
    }

    fn finish_region_selection(
        &mut self,
        control: &mut ApplicationSide,
        outcome: Option<region_selection::Outcome>,
    ) {
        let Some(session) = self.region_selection.take() else {
            return;
        };
        if let Some(region_selection::Outcome::Confirmed(rect)) = outcome {
            self.latest_capture_area_selection = Some(rect);
            let menu = actions::area_action_menu();
            self.input.keyboard.show_menu(Arc::clone(&menu));
            self.area_action = Some(AreaActionSession {
                rect,
                accent: session.dialog.accent(),
                previous_mode: session.previous_mode,
                menu,
                ocr_menu: false,
                focus: session.dialog.focus(),
                target_dimensions: session.dialog.target_dimensions(),
            });
            return;
        }
        self.restore_local_input(control, session.previous_mode);
    }

    fn cancel_local_selection(&mut self, control: &mut ApplicationSide) {
        let previous_mode = self
            .region_selection
            .as_ref()
            .map(|session| session.previous_mode)
            .or_else(|| {
                self.area_action
                    .as_ref()
                    .map(|session| session.previous_mode)
            })
            .unwrap_or(self.input.mode);
        self.region_selection.take();
        self.area_action.take();
        self.input.keyboard.cancel_gestures();
        self.restore_local_input(control, previous_mode);
    }

    fn reconcile_area_action(&mut self, control: &mut ApplicationSide) {
        let active = self.area_action.as_ref().is_some_and(|session| {
            self.input
                .keyboard
                .menu()
                .is_some_and(|menu| Arc::ptr_eq(&menu, &session.menu))
        });
        if self.area_action.is_some() && !active {
            self.cancel_area_action(control);
        }
    }

    fn escape_area_action(&mut self) {
        let Some(session) = self.area_action.as_mut() else {
            return;
        };
        if session.ocr_menu {
            session.ocr_menu = false;
            let menu = actions::area_action_menu();
            self.set_area_menu(menu);
            return;
        }
        let Some(session) = self.area_action.take() else {
            return;
        };
        self.region_selection = Some(RegionSelectionSession {
            dialog: region_selection::RegionSelection::with_rect_and_focus(
                region_selection::Request {
                    accent: session.accent,
                    hint: AREA_SELECTION_HINT.into(),
                },
                Some(session.rect),
                session.target_dimensions,
                session.focus,
            ),
            previous_mode: session.previous_mode,
        });
    }

    fn cancel_area_action(&mut self, control: &mut ApplicationSide) {
        let Some(session) = self.area_action.take() else {
            return;
        };
        self.restore_local_input(control, session.previous_mode);
    }

    fn finish_area_action(&mut self, control: &mut ApplicationSide, action: AreaAction) {
        let Some(session) = self.area_action.take() else {
            return;
        };
        self.restore_local_input(control, session.previous_mode);
        match action {
            AreaAction::SaveFile => match self.region_screenshot_request(control, session.rect) {
                Ok(request) => control.request_screenshot(request),
                Err(error) => {
                    log::warn!("Cannot capture selected area: {error}");
                    self.presentation
                        .osd
                        .message(format!("Cannot capture selection: {error}"), Instant::now());
                }
            },
            AreaAction::CopyImage => {
                if self.active_image_operation.is_some() {
                    self.presentation
                        .osd
                        .message("Image capture busy", Instant::now());
                    return;
                }
                match self.region_image_request(control, session.rect) {
                    Ok(request) => {
                        self.active_image_operation = Some(ImagePurpose::ClipboardImage);
                        control.request_clipboard_image(request);
                    }
                    Err(error) => {
                        log::warn!("Cannot encode selected area for clipboard: {error}");
                        self.presentation
                            .osd
                            .message(format!("Copy image failed: {error}"), Instant::now());
                    }
                }
            }
        }
    }

    fn set_area_menu(&mut self, menu: Arc<actions::ActionMenu>) {
        if let Some(session) = self.area_action.as_mut() {
            session.menu = Arc::clone(&menu);
        }
        self.input.keyboard.show_menu(menu);
    }

    fn open_ocr_languages(&mut self, control: &mut ApplicationSide) {
        let Some(session) = self.area_action.as_mut() else {
            return;
        };
        session.ocr_menu = true;
        let menu = self.ocr.open_menu(control.wakeup());
        self.set_area_menu(menu);
    }

    fn handle_ocr_commands(
        &mut self,
        control: &mut ApplicationSide,
        commands: Vec<actions::Command>,
    ) {
        for command in commands {
            match command {
                actions::Command::ToggleOcrLanguage(code) => self.ocr.toggle(&code),
                actions::Command::OcrNextPage => {
                    let menu = self.ocr.change_page(true);
                    self.set_area_menu(menu);
                }
                actions::Command::OcrPreviousPage => {
                    let menu = self.ocr.change_page(false);
                    self.set_area_menu(menu);
                }
                actions::Command::OpenOcrLanguagesHelp => {
                    if let Err(error) = browser::open_url(crate::ocr::OCR_LANGUAGES_URL) {
                        log::warn!("Cannot open OCR language help: {error}");
                        self.presentation
                            .osd
                            .message("Cannot open OCR language help", Instant::now());
                    }
                }
                actions::Command::ConfirmOcr => match self.ocr.selected_languages() {
                    Ok(_) if self.active_image_operation.is_some() => {
                        self.presentation
                            .osd
                            .message("Image capture busy", Instant::now());
                    }
                    Ok(languages) => self.finish_ocr_request(control, languages),
                    Err(error) => {
                        log::warn!("Cannot start OCR: {error}");
                        self.presentation.osd.message(error, Instant::now());
                    }
                },
                _ => {}
            }
        }
    }

    fn finish_ocr_request(&mut self, control: &mut ApplicationSide, languages: Vec<String>) {
        let Some(session) = self.area_action.take() else {
            return;
        };
        self.input.keyboard.cancel_gestures();
        self.restore_local_input(control, session.previous_mode);
        match self.region_image_request(control, session.rect) {
            Ok(request) => {
                self.active_image_operation = Some(ImagePurpose::Ocr);
                self.pending_ocr_languages = Some(languages);
                control.request_ocr_image(request);
            }
            Err(error) => {
                log::warn!("Cannot capture selected area for OCR: {error}");
                self.presentation
                    .osd
                    .message(format!("OCR failed: {error}"), Instant::now());
            }
        }
    }

    fn restore_local_input(
        &mut self,
        control: &mut ApplicationSide,
        previous_mode: ui_status::InputMode,
    ) {
        self.input.mode = previous_mode;
        sync_input_capture(
            &mut self.input.capture,
            &mut self.input.mode,
            control,
            &mut self.input.hid,
            &mut self.input.state,
        );
        cancel_inactive_pointer(
            &mut self.input.pointer,
            &self.input.keyboard,
            self.input.mode,
            &self.input.capture,
            &mut self.input.hid,
            &mut self.input.state,
            false,
        );
    }

    fn region_crop(
        &mut self,
        control: &ApplicationSide,
        selection: NormalizedRect,
    ) -> Result<((u32, u32), ScreenshotRegion), String> {
        let current = control
            .current_status()
            .ok_or_else(|| "No active video playback".to_owned())?;
        let capture = current
            .capture_dimensions
            .ok_or_else(|| "No capture dimensions available".to_owned())?;
        let scaler_geometry = self
            .scaler
            .as_ref()
            .and_then(|scaler| scaler.view.geometry());
        let geometry = self
            .capture
            .geometry
            .resolve_with_scaler(
                self.presentation.scale.settings,
                Some(capture),
                scaler_geometry,
            )
            .ok_or_else(|| "Cannot resolve video geometry".to_owned())?;
        let frame = geometry.transformation.screenshot_dimensions(capture);
        let (x, y, width, height) = selection
            .pixel_bounds(frame)
            .ok_or_else(|| "Selection has no usable area".to_owned())?;
        Ok((
            frame,
            ScreenshotRegion {
                x,
                y,
                width,
                height,
            },
        ))
    }

    fn region_screenshot_request(
        &mut self,
        control: &ApplicationSide,
        selection: NormalizedRect,
    ) -> Result<ScreenshotRequest, String> {
        let (frame, region) = self.region_crop(control, selection)?;
        Ok(ScreenshotRequest {
            directory: self.screenshot_dir.clone(),
            output_dimensions: Some(frame),
            region: Some(region),
        })
    }

    fn region_image_request(
        &mut self,
        control: &ApplicationSide,
        selection: NormalizedRect,
    ) -> Result<ImageCaptureRequest, String> {
        let (frame, region) = self.region_crop(control, selection)?;
        Ok(ImageCaptureRequest {
            output_dimensions: Some(frame),
            region: Some(region),
        })
    }

    fn poll_ocr(&mut self, control: &mut ApplicationSide) {
        if self.ocr.poll_discovery()
            && self
                .area_action
                .as_ref()
                .is_some_and(|session| session.ocr_menu)
        {
            let menu = self.ocr.menu();
            self.set_area_menu(menu);
        }
        let Some(result) = self.ocr.poll() else {
            return;
        };
        match result {
            Ok(text) if !text.trim().is_empty() => {
                log::info!("OCR recognized {} characters", text.chars().count());
                control.request_clipboard_write(ClipboardContent::Text(text));
            }
            Ok(_) => {
                if self.active_image_operation == Some(ImagePurpose::Ocr) {
                    self.active_image_operation = None;
                }
                self.presentation
                    .osd
                    .message("No text recognized", Instant::now());
            }
            Err(error) if error == "OCR cancelled" => {
                if self.active_image_operation == Some(ImagePurpose::Ocr) {
                    self.active_image_operation = None;
                }
                log::debug!("OCR cancelled");
            }
            Err(error) => {
                if self.active_image_operation == Some(ImagePurpose::Ocr) {
                    self.active_image_operation = None;
                }
                log::warn!("OCR failed: {error}");
                self.presentation
                    .osd
                    .message(format!("OCR failed: {error}"), Instant::now());
            }
        }
    }

    fn poll_input_tasks(
        &mut self,
        control: &mut ApplicationSide,
    ) -> (Option<Instant>, Option<Instant>) {
        if let Some(session) = &mut self.region_selection {
            session.dialog.process_deadline(Instant::now());
        }
        if !self.zoom_controls_active() {
            self.presentation.view.cancel_mouse_interaction();
        }
        let local_selection = self.local_selection_active();
        cancel_inactive_pointer(
            &mut self.input.pointer,
            &self.input.keyboard,
            self.input.mode,
            &self.input.capture,
            &mut self.input.hid,
            &mut self.input.state,
            local_selection,
        );
        if let Some(outcome) = self.input.hid.poll_paste(self.input.state, Instant::now()) {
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
                    if self.input.state == ManagerState::Ready {
                        check_hid_input(self.input.hid.release_all(), &mut self.input.state);
                    }
                    log::warn!("Paste stopped: {error}");
                    "Paste stopped: HID error".to_owned()
                }
            };
            check_hid_input(
                self.input
                    .hid
                    .set_key_delay_enabled(self.input.capture.active_id().is_none()),
                &mut self.input.state,
            );
            self.presentation.osd.message(message, Instant::now());
        }
        let paste_deadline = self.input.hid.paste.deadline();
        let jiggler_deadline = poll_jiggler(
            &mut self.input.hid,
            &mut self.input.state,
            &self.input.keyboard,
            &self.input.pointer,
            Instant::now(),
        );
        sync_input_capture(
            &mut self.input.capture,
            &mut self.input.mode,
            control,
            &mut self.input.hid,
            &mut self.input.state,
        );
        (paste_deadline, jiggler_deadline)
    }

    fn present(
        &mut self,
        control: &mut ApplicationSide,
        mut ui_status: UiStatus,
        video_geometry: Option<geometry::VideoGeometry>,
    ) -> (Instant, bool) {
        self.reconcile_area_action(control);
        ui_status.mouse = self.input.pointer.status;
        ui_status.keyboard = self.input.keyboard.status();
        ui_status.keyboard_leds = self.input.control.keyboard_leds(self.input.state);
        (ui_status.host, ui_status.target) = hid::indicators(self.input.state);
        ui_status.input_suspended = self.input.hid.is_suspended();
        ui_status.jiggler_enabled = self.input.hid.jiggler.is_enabled();
        ui_status.show_local_mouse_cursor =
            self.presentation.show_local_mouse_cursor || self.input.disabled;
        ui_status.zoom_controls = self.zoom_controls_active();
        ui_status.viewport = self.presentation.view.viewport();
        ui_status.region_selection = self
            .region_selection
            .as_ref()
            .map(|session| ui_status::RegionSelectionStatus {
                accent: session.dialog.accent(),
                rect: session.dialog.rect(),
                focus: Some(session.dialog.focus()),
                pointer_handle: session.dialog.pointer_handle(),
            })
            .or_else(|| {
                self.area_action
                    .as_ref()
                    .map(|session| ui_status::RegionSelectionStatus {
                        accent: session.accent,
                        rect: Some(session.rect),
                        focus: None,
                        pointer_handle: None,
                    })
            });
        self.presentation
            .paste
            .discard_if_hidden(&self.input.keyboard);
        ui_status.show_abs_mouse_area = self
            .presentation
            .scale
            .panel
            .is_visible(self.input.keyboard.menu().as_ref());
        ui_status.menu = self.input.keyboard.menu().map(|menu| {
            let menu = self
                .information_panel
                .present(menu, &self.information_status);
            let menu = self.presentation.scale.present(
                menu,
                video_geometry,
                self.scaler
                    .as_ref()
                    .map(|scaler| (scaler.view.model(), scaler.view.geometry_status())),
            );
            let menu = self.presentation.mouse.present(menu);
            let menu = self.presentation.view.present(menu);
            self.presentation
                .osd
                .annotate_menu(menu)
                .with_checks(|action| match action {
                    actions::Action::Command(actions::Command::ToggleInputSuspension) => {
                        Some(self.input.hid.is_suspended())
                    }
                    actions::Action::Command(actions::Command::ToggleJiggler) => {
                        Some(self.input.hid.jiggler.is_enabled())
                    }
                    actions::Action::Command(actions::Command::ToggleAudioPause) => {
                        Some(self.audio.as_ref().is_some_and(audio::Control::paused))
                    }
                    actions::Action::Command(actions::Command::ToggleLocalMouseCursor) => {
                        Some(self.presentation.show_local_mouse_cursor)
                    }
                    actions::Action::Command(actions::Command::ToggleWin98Workaround) => {
                        Some(self.input.pointer.win98_workaround())
                    }
                    actions::Action::Command(actions::Command::ToggleOcrLanguage(code)) => {
                        Some(self.ocr.is_selected(code))
                    }
                    _ => None,
                })
        });
        ui_status.input_mode = self
            .input
            .capture
            .mode_status(self.input.mode, self.input.state == ManagerState::Ready);
        let keep_osd_visible = osd::keep_visible(&ui_status);
        let presentation_now = Instant::now();
        let paste_progress = self.input.hid.paste.progress();
        let selection_line = self
            .region_selection
            .as_ref()
            .and_then(|session| session.dialog.osd_line());
        ui_status.osd = self.presentation.osd.update(
            presentation_now,
            &ui_status,
            keep_osd_visible,
            selection_line
                .as_deref()
                .or(paste_progress.as_deref())
                .or_else(|| self.input.keyboard.passthrough_prompt()),
        );
        control.present(ui_status, video_geometry);
        (presentation_now, keep_osd_visible)
    }

    fn wait_for_work(
        &mut self,
        control: &ApplicationSide,
        playback_status: Option<&PlaybackStatus>,
        metadata_failed: bool,
        deadlines: Deadlines,
        presentation_now: Instant,
        keep_osd_visible: bool,
    ) -> io::Result<()> {
        let timeout = self.recovery.update(
            Instant::now(),
            capture_needs_recovery(playback_status)
                || (!self.capture.disabled && self.capture.path.is_none())
                || (self.metadata.monitor.is_some() && !self.metadata.device_present)
                || (metadata_failed && !self.metadata.open_pending)
                || self.input.control.needs_recovery(self.input.state)
                || self
                    .scaler
                    .as_ref()
                    .is_some_and(|scaler| scaler.needs_recovery())
                || self
                    .capture
                    .stall_recovery
                    .as_ref()
                    .is_some_and(|stall| !stall.ready),
        )?;
        let corruption_wait = deadlines
            .corruption
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let keyboard_wait = self
            .input
            .keyboard
            .deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let selection_wait = self
            .region_selection
            .as_ref()
            .and_then(|session| session.dialog.deadline())
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let osd_wait = self
            .presentation
            .osd
            .deadline(presentation_now, keep_osd_visible)
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let capture_wait = self
            .input
            .capture
            .deadline()
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let target_wait = deadlines
            .target
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let jiggler_wait = deadlines
            .jiggler
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        let audio_wait = deadlines
            .audio
            .map(|deadline| deadline.saturating_duration_since(Instant::now()));
        control.wait(
            timeout
                .into_iter()
                .chain(corruption_wait)
                .chain(keyboard_wait)
                .chain(selection_wait)
                .chain(osd_wait)
                .chain(capture_wait)
                .chain(target_wait)
                .chain(jiggler_wait)
                .chain(audio_wait)
                .chain(
                    deadlines
                        .paste
                        .map(|deadline| deadline.saturating_duration_since(Instant::now())),
                )
                .min(),
        )?;
        Ok(())
    }

    fn shutdown(mut self) {
        // These joins run on control, independently of native playback teardown.
        if let Some(audio) = &self.audio {
            audio.request_shutdown();
        }
        self.input.hid.request_shutdown();
        if let Some(monitor) = &mut self.metadata.monitor {
            monitor.request_shutdown();
        }
        if let Some(scaler) = &mut self.scaler {
            scaler.request_shutdown();
        }
        self.recovery.shutdown();
        drop(self.input.hid);
        drop(self.metadata.monitor);
        drop(self.scaler);
    }
}

#[cfg(test)]
mod tests {
    use super::super::SelectionConfig;
    use super::super::test_support::{
        inventory, playback_status, publish_playback, start_test_playback,
    };
    use super::*;
    use crate::hid_key::HidKey;
    use crate::selection::{CaptureSpec, HidSpec, MetadataSpec, ScalerSpec};
    use std::path::Path;
    use wayland_video::PlaybackFailure;

    fn capture_runtime(
        control: &mut ui_bridge::ApplicationSide,
        devices: &[Device],
    ) -> super::ControlRuntime {
        let config = SelectionConfig {
            capture: CaptureSpec::AutoOrNone,
            metadata: MetadataSpec::None,
            hid: HidSpec::None,
            scaler: ScalerSpec::None,
            audio: crate::selection::AudioSpec::None,
            ..Default::default()
        };
        let mut session = discovery::DiscoverySession::new(config);
        let outcome = session.probe(devices).unwrap();
        let startup = session.into_startup(outcome.ready.unwrap()).unwrap();
        super::ControlRuntime::new(
            control,
            startup.devices,
            startup.selection,
            None,
            discovery::UiHandoff::default(),
            super::Options {
                menu_key: crate::cli::MenuKey::Named(HidKey::ScrollLock),
                screenshot_dir: PathBuf::from("."),
                ocr_languages: crate::ocr::LanguageSelection::Auto,
            },
        )
        .unwrap()
    }

    #[test]
    fn runtime_inventory_cannot_add_an_absent_optional_capture() {
        let (mut control, mut ui) = ui_bridge::bridge();
        let mut runtime = capture_runtime(&mut control, &[]);
        for devices in [Vec::new(), inventory()] {
            runtime
                .apply_inventory(&mut control, &devices, false)
                .unwrap();
            assert!(ui.poll_request().is_none());
            assert!(runtime.capture.disabled);
            assert!(!runtime.capture.present);
            assert!(runtime.capture.path.is_none());
            assert!(
                runtime
                    .information_status
                    .line(Backend::VideoCapture)
                    .is_none()
            );
            assert!(runtime.metadata.monitor.is_none());
            assert!(runtime.scaler.is_none());
        }
        runtime.shutdown();
    }

    #[test]
    fn runtime_capture_waits_for_bound_type_then_reconnects_at_a_new_path() {
        let (mut control, mut ui) = ui_bridge::bridge();
        let devices = inventory();
        let mut runtime = capture_runtime(&mut control, &devices);
        runtime.capture.initial = None;
        let stream = start_test_playback(&mut control, &mut ui, &devices[2].devnode);
        let mut stopped = playback_status(PlaybackState::Stopped);
        stopped.failure = Some(PlaybackFailure::Disconnected("USB removed".into()));
        ui.publish(ui_bridge::PlaybackUpdate {
            stream,
            status: stopped,
            frame_hint: false,
            video_rectangle: None,
        });
        runtime.process_ui_events(&mut control).unwrap();
        let mut different = devices.clone();
        different[2].usb.as_mut().unwrap().id = crate::device::UsbId {
            vendor_id: 0x534d,
            product_id: 0x2109,
        };
        for inventory in [Vec::new(), different] {
            runtime
                .apply_inventory(&mut control, &inventory, false)
                .unwrap();
            assert!(ui.poll_request().is_none());
            assert!(!runtime.capture.present);
        }
        let mut returned = devices.clone();
        returned[2].devnode = "/dev/video99".into();
        returned[2].usb.as_mut().unwrap().syspath = "/sys/other-port".into();
        // Two same-type endpoints remain ambiguous; do not choose either.
        let mut ambiguous = returned.clone();
        ambiguous.push(devices[2].clone());
        runtime
            .apply_inventory(&mut control, &ambiguous, false)
            .unwrap();
        assert!(ui.poll_request().is_none());

        runtime
            .apply_inventory(&mut control, &returned, false)
            .unwrap();
        let new_stream = match ui.poll_request().unwrap() {
            ui_bridge::UiRequest::StartPlayback { stream, device } => {
                assert_eq!(device, returned[2].devnode);
                stream
            }
            other => panic!("Expected playback start, got {other:?}"),
        };
        publish_playback(&mut control, &ui, new_stream, PlaybackState::Playing);
        runtime
            .apply_inventory(&mut control, &returned, false)
            .unwrap();
        assert!(ui.poll_request().is_none());
        assert!(runtime.capture.present);
        runtime.shutdown();
    }

    #[test]
    fn runtime_slow_usb_opens_information_once_per_link_cycle() {
        let (mut control, mut ui) = ui_bridge::bridge();
        let mut devices = inventory();
        let mut runtime = capture_runtime(&mut control, &devices);
        runtime.capture.path = None;
        runtime.capture.initial = None;
        devices[2].usb.as_mut().unwrap().link_speed_kbps = Some(480_000);

        runtime
            .apply_inventory(&mut control, &devices, false)
            .unwrap();
        assert!(runtime.information_status.is_visible());
        assert!(ui.poll_request().is_some());

        runtime.information_status.dismiss();
        runtime
            .apply_inventory(&mut control, &devices, false)
            .unwrap();
        assert!(!runtime.information_status.is_visible());

        devices[2].usb.as_mut().unwrap().link_speed_kbps = Some(5_000_000);
        runtime
            .apply_inventory(&mut control, &devices, false)
            .unwrap();
        devices[2].usb.as_mut().unwrap().link_speed_kbps = Some(480_000);
        runtime
            .apply_inventory(&mut control, &devices, false)
            .unwrap();
        assert!(runtime.information_status.is_visible());
        runtime.shutdown();
    }

    #[test]
    fn runtime_missing_stalled_capture_hands_over_after_playback_stops() {
        let (mut control, mut ui) = ui_bridge::bridge();
        let mut runtime = capture_runtime(&mut control, &inventory());
        let path = Path::new("/dev/video-stalled");
        let stream = start_test_playback(&mut control, &mut ui, path);
        publish_playback(&mut control, &ui, stream, PlaybackState::Stopping);
        runtime.capture.path = Some(path.to_path_buf());
        runtime.capture.stall_recovery = Some(super::StallRecoveryState {
            ready: false,
            deadline: Instant::now() + super::STALL_REDISCOVERY_TIMEOUT,
        });
        runtime.apply_inventory(&mut control, &[], false).unwrap();
        assert!(runtime.capture.stall_recovery.is_none());
        assert!(runtime.capture.stall_handover);
        assert_eq!(runtime.capture.path.as_deref(), Some(path));

        let status = runtime.metadata_status();
        runtime.poll_video(&mut control, &status).unwrap();
        assert_eq!(runtime.capture.path.as_deref(), Some(path));
        publish_playback(&mut control, &ui, stream, PlaybackState::Stopped);
        runtime.poll_video(&mut control, &status).unwrap();
        assert!(runtime.capture.path.is_none());
        assert!(!runtime.capture.stall_handover);
        assert!(ui.poll_request().is_none());
        runtime.shutdown();
    }

    #[test]
    fn zoom_menu_mouse_controls_pan_and_ctrl_wheel_changes_preset() {
        use crate::application::geometry::VideoGeometry;
        use crate::application::pointer::{Location, PointerEvent};
        use crate::hid_input::{ButtonState, MouseButton};
        use crate::video_geometry::Viewport;

        let (mut control, mut ui) = ui_bridge::bridge();
        let mut runtime = capture_runtime(&mut control, &inventory());
        runtime.capture.initial = None;
        runtime.capture.geometry.update_dimensions((1024, 768));
        let path = Path::new("/dev/video24");
        let stream = start_test_playback(&mut control, &mut ui, path);
        let video = Rectangle::new(0, 0, 800, 600).unwrap();
        ui.publish(ui_bridge::PlaybackUpdate {
            stream,
            status: playback_status(PlaybackState::Playing),
            frame_hint: false,
            video_rectangle: Some(video),
        });
        runtime.process_ui_events(&mut control).unwrap();

        let keyboard = ui.keyboard_notifier();
        let pointer = ui.pointer_notifier();
        let id = keyboard::KeyboardId(1);
        let location = |x: f64, y: f64| Location {
            position: (x, y),
            rectangle: video.bounds(),
            geometry: VideoGeometry::capture((800, 600)).unwrap(),
            viewport: Viewport::fit(),
        };
        let zoom_menu = Arc::clone(&runtime.presentation.view.panel.definition);
        runtime.input.keyboard.show_menu(zoom_menu);
        runtime.presentation.view.zoom_in();
        runtime.presentation.view.zoom_in();
        assert_eq!(runtime.presentation.view.zoom(), 1.5);
        keyboard(keyboard::KeyboardEvent::Enter(id));
        keyboard(keyboard::KeyboardEvent::Key {
            keyboard: id,
            key: HidKey::LeftCtrl,
            state: ButtonState::Pressed,
        });
        let anchor = (0.25, 0.25);
        let frame_point = runtime
            .presentation
            .view
            .viewport()
            .view_point_to_frame(anchor.0, anchor.1);
        pointer(PointerEvent::Wheel {
            location: location(200.0, 150.0),
            delta: 1.0,
        });
        runtime.process_ui_events(&mut control).unwrap();
        assert_eq!(runtime.presentation.view.zoom(), 2.0);
        let point = runtime
            .presentation
            .view
            .viewport()
            .view_point_to_frame(anchor.0, anchor.1);
        assert!((point.0 - frame_point.0).abs() < 1e-12);
        assert!((point.1 - frame_point.1).abs() < 1e-12);

        let before_drag = runtime.presentation.view.viewport().crop().bounds().0;
        pointer(PointerEvent::Button {
            location: Some(location(400.0, 300.0)),
            button: MouseButton::Left,
            state: ButtonState::Pressed,
        });
        pointer(PointerEvent::Motion(location(500.0, 300.0)));
        pointer(PointerEvent::Button {
            location: Some(location(500.0, 300.0)),
            button: MouseButton::Left,
            state: ButtonState::Released,
        });
        runtime.process_ui_events(&mut control).unwrap();
        assert!(runtime.presentation.view.viewport().crop().bounds().0 < before_drag);

        keyboard(keyboard::KeyboardEvent::Key {
            keyboard: id,
            key: HidKey::LeftCtrl,
            state: ButtonState::Released,
        });
        runtime.input.keyboard.cancel_gestures();
        runtime.poll_input_tasks(&mut control);
        let after_close = runtime.presentation.view.viewport();
        pointer(PointerEvent::Wheel {
            location: location(400.0, 300.0),
            delta: 1.0,
        });
        runtime.process_ui_events(&mut control).unwrap();
        assert_eq!(runtime.presentation.view.viewport(), after_close);
    }

    #[test]
    fn region_selection_requests_cropped_screenshot_and_restores_input_mode() {
        use crate::application::geometry::VideoGeometry;
        use crate::application::pointer::{Location, PointerEvent};
        use crate::hid_input::{ButtonState, MouseButton};

        let (mut control, mut ui) = ui_bridge::bridge();
        let mut runtime = capture_runtime(&mut control, &inventory());
        runtime.capture.initial = None;
        runtime.capture.geometry.update_dimensions((1024, 768));
        let path = Path::new("/dev/video24");
        let stream = start_test_playback(&mut control, &mut ui, path);
        let video = Rectangle::new(0, 0, 800, 600).unwrap();
        ui.publish(ui_bridge::PlaybackUpdate {
            stream,
            status: playback_status(PlaybackState::Playing),
            frame_hint: false,
            video_rectangle: Some(video),
        });
        runtime.process_ui_events(&mut control).unwrap();
        runtime.input.mode = ui_status::InputMode::Relative;

        let notify = ui.pointer_notifier();
        let location = |x: f64, y: f64| Location {
            position: (x, y),
            rectangle: video.bounds(),
            geometry: VideoGeometry::capture((800, 600)).unwrap(),
            viewport: crate::video_geometry::Viewport::fit(),
        };
        let button = |x: f64, y: f64, state| PointerEvent::Button {
            location: Some(location(x, y)),
            button: MouseButton::Left,
            state,
        };

        runtime.start_capture_area_selection(&mut control, Instant::now());
        assert!(runtime.region_selection.is_some());
        assert_eq!(runtime.input.mode, ui_status::InputMode::Absolute);

        notify(button(200.0, 150.0, ButtonState::Pressed));
        notify(PointerEvent::Motion(location(600.0, 450.0)));
        notify(button(600.0, 450.0, ButtonState::Released));
        runtime.process_ui_events(&mut control).unwrap();
        assert!(
            runtime
                .region_selection
                .as_ref()
                .is_some_and(|session| { session.dialog.rect().is_some() })
        );

        notify(button(400.0, 300.0, ButtonState::Pressed));
        notify(button(400.0, 300.0, ButtonState::Released));
        notify(button(400.0, 300.0, ButtonState::Pressed));
        runtime.process_ui_events(&mut control).unwrap();
        assert!(runtime.region_selection.is_none());
        assert!(runtime.area_action.is_some());
        assert_eq!(runtime.input.mode, ui_status::InputMode::Absolute);
        assert_eq!(
            runtime.input.keyboard.menu().map(|menu| menu.title.clone()),
            Some("Area".into())
        );
        assert_eq!(ui.take_screenshot_request(), None);

        runtime.handle_keyboard_event(
            &mut control,
            keyboard::KeyboardEvent::Enter(keyboard::KeyboardId(1)),
        );
        runtime.handle_keyboard_event(
            &mut control,
            keyboard::KeyboardEvent::Key {
                keyboard: keyboard::KeyboardId(1),
                key: HidKey::S,
                state: ButtonState::Pressed,
            },
        );
        assert!(runtime.area_action.is_none());
        assert_eq!(runtime.input.mode, ui_status::InputMode::Relative);
        assert_eq!(
            ui.take_screenshot_request(),
            Some(ScreenshotRequest {
                directory: PathBuf::from("."),
                output_dimensions: Some((1440, 1080)),
                region: Some(ScreenshotRegion {
                    x: 360,
                    y: 270,
                    width: 720,
                    height: 540,
                }),
            })
        );
        runtime.handle_keyboard_event(
            &mut control,
            keyboard::KeyboardEvent::Key {
                keyboard: keyboard::KeyboardId(1),
                key: HidKey::S,
                state: ButtonState::Released,
            },
        );

        runtime.start_capture_area_selection(&mut control, Instant::now());
        assert_eq!(
            runtime
                .region_selection
                .as_ref()
                .and_then(|session| session.dialog.rect()),
            Some(NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap())
        );
        runtime.handle_keyboard_event(
            &mut control,
            keyboard::KeyboardEvent::Key {
                keyboard: keyboard::KeyboardId(1),
                key: HidKey::Enter,
                state: ButtonState::Pressed,
            },
        );
        runtime.handle_keyboard_event(
            &mut control,
            keyboard::KeyboardEvent::Key {
                keyboard: keyboard::KeyboardId(1),
                key: HidKey::Enter,
                state: ButtonState::Released,
            },
        );
        assert!(runtime.region_selection.is_none());
        assert!(runtime.area_action.is_some());
        runtime.handle_keyboard_event(
            &mut control,
            keyboard::KeyboardEvent::Key {
                keyboard: keyboard::KeyboardId(1),
                key: HidKey::I,
                state: ButtonState::Pressed,
            },
        );
        assert!(runtime.area_action.is_none());
        assert_eq!(runtime.input.mode, ui_status::InputMode::Relative);
        assert_eq!(ui.take_screenshot_request(), None);
        assert_eq!(
            runtime.active_image_operation,
            Some(ui_bridge::ImagePurpose::ClipboardImage)
        );
        assert_eq!(
            ui.take_image_request(),
            Some(ui_bridge::ImageRequest {
                request: ImageCaptureRequest {
                    output_dimensions: Some((1440, 1080)),
                    region: Some(ScreenshotRegion {
                        x: 360,
                        y: 270,
                        width: 720,
                        height: 540,
                    }),
                },
                purpose: ui_bridge::ImagePurpose::ClipboardImage,
            })
        );
        runtime.handle_keyboard_event(
            &mut control,
            keyboard::KeyboardEvent::Key {
                keyboard: keyboard::KeyboardId(1),
                key: HidKey::I,
                state: ButtonState::Released,
            },
        );
        ui.publish_image_result(ui_bridge::ImagePurpose::ClipboardImage, Ok(vec![1]));
        runtime.process_ui_events(&mut control).unwrap();
        assert_eq!(
            runtime.active_image_operation,
            Some(ui_bridge::ImagePurpose::ClipboardImage)
        );
        assert_eq!(
            ui.take_clipboard_write_request(),
            Some(ui_bridge::ClipboardContent::Image(vec![1]))
        );
        ui.publish_clipboard_write(ui_bridge::ClipboardWriteKind::Image, Ok(()));
        runtime.process_ui_events(&mut control).unwrap();
        assert_eq!(runtime.active_image_operation, None);

        runtime.start_capture_area_selection(&mut control, Instant::now());
        assert_eq!(
            runtime
                .region_selection
                .as_ref()
                .and_then(|session| session.dialog.rect()),
            Some(NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap())
        );
        runtime.handle_keyboard_event(
            &mut control,
            keyboard::KeyboardEvent::Key {
                keyboard: keyboard::KeyboardId(1),
                key: HidKey::Escape,
                state: ButtonState::Pressed,
            },
        );
        assert!(runtime.region_selection.is_none());
        assert!(runtime.area_action.is_none());
        assert_eq!(runtime.input.mode, ui_status::InputMode::Relative);
        assert_eq!(ui.take_screenshot_request(), None);
        runtime.shutdown();
    }

    #[test]
    fn ocr_confirmation_requests_cropped_image_for_ocr_and_restores_input() {
        use crate::ocr::Catalog;

        let (mut control, mut ui) = ui_bridge::bridge();
        let mut runtime = capture_runtime(&mut control, &inventory());
        runtime.capture.initial = None;
        runtime.capture.geometry.update_dimensions((1024, 768));
        let path = Path::new("/dev/video24");
        let stream = start_test_playback(&mut control, &mut ui, path);
        let video = Rectangle::new(0, 0, 800, 600).unwrap();
        ui.publish(ui_bridge::PlaybackUpdate {
            stream,
            status: playback_status(PlaybackState::Playing),
            frame_hint: false,
            video_rectangle: Some(video),
        });
        runtime.process_ui_events(&mut control).unwrap();
        runtime.input.mode = ui_status::InputMode::Relative;
        let menu = actions::area_action_menu();
        runtime.input.keyboard.show_menu(Arc::clone(&menu));
        runtime.area_action = Some(super::AreaActionSession {
            rect: NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap(),
            accent: region_selection::SCREENSHOT_ACCENT,
            previous_mode: ui_status::InputMode::Relative,
            menu,
            ocr_menu: false,
            focus: ui_status::SelectionFocus::TopLeft,
            target_dimensions: (1440, 1080),
        });
        runtime.input.mode = ui_status::InputMode::Absolute;
        runtime
            .ocr
            .install_catalog_for_test(Catalog::build(&["English".into()], Ok(vec!["eng".into()])));
        assert!(!runtime.ocr.is_selected("eng"));
        runtime.ocr.toggle("eng");
        runtime.handle_ocr_commands(&mut control, vec![actions::Command::ConfirmOcr]);
        assert!(runtime.area_action.is_none());
        assert_eq!(runtime.input.mode, ui_status::InputMode::Relative);
        assert_eq!(runtime.pending_ocr_languages, Some(vec!["eng".into()]));
        assert_eq!(
            ui.take_image_request(),
            Some(ui_bridge::ImageRequest {
                request: ImageCaptureRequest {
                    output_dimensions: Some((1440, 1080)),
                    region: Some(ScreenshotRegion {
                        x: 360,
                        y: 270,
                        width: 720,
                        height: 540,
                    }),
                },
                purpose: ui_bridge::ImagePurpose::Ocr,
            })
        );
        assert_eq!(
            runtime.active_image_operation,
            Some(ui_bridge::ImagePurpose::Ocr)
        );
        let menu = actions::area_action_menu();
        runtime.input.keyboard.show_menu(Arc::clone(&menu));
        runtime.area_action = Some(super::AreaActionSession {
            rect: NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap(),
            accent: region_selection::SCREENSHOT_ACCENT,
            previous_mode: ui_status::InputMode::Relative,
            menu,
            ocr_menu: true,
            focus: ui_status::SelectionFocus::TopLeft,
            target_dimensions: (1440, 1080),
        });
        runtime.handle_ocr_commands(&mut control, vec![actions::Command::ConfirmOcr]);
        assert!(runtime.area_action.is_some());
        assert_eq!(ui.take_image_request(), None);
        assert_eq!(runtime.pending_ocr_languages, Some(vec!["eng".into()]));
        runtime.shutdown();
    }

    #[test]
    fn escape_returns_from_area_menu_to_region_selection_before_cancelling() {
        let (mut control, mut ui) = ui_bridge::bridge();
        let mut runtime = capture_runtime(&mut control, &inventory());
        runtime.capture.initial = None;
        runtime.capture.geometry.update_dimensions((1024, 768));
        let path = Path::new("/dev/video24");
        let stream = start_test_playback(&mut control, &mut ui, path);
        let video = Rectangle::new(0, 0, 800, 600).unwrap();
        ui.publish(ui_bridge::PlaybackUpdate {
            stream,
            status: playback_status(PlaybackState::Playing),
            frame_hint: false,
            video_rectangle: Some(video),
        });
        runtime.process_ui_events(&mut control).unwrap();
        runtime.input.mode = ui_status::InputMode::Relative;
        runtime.start_capture_area_selection(&mut control, Instant::now());

        let key = |runtime: &mut super::ControlRuntime,
                   control: &mut ui_bridge::ApplicationSide,
                   key: HidKey,
                   state: ButtonState| {
            runtime.handle_keyboard_event(
                control,
                keyboard::KeyboardEvent::Key {
                    keyboard: keyboard::KeyboardId(1),
                    key,
                    state,
                },
            );
        };
        key(
            &mut runtime,
            &mut control,
            HidKey::Right,
            ButtonState::Pressed,
        );
        key(
            &mut runtime,
            &mut control,
            HidKey::Right,
            ButtonState::Released,
        );
        key(
            &mut runtime,
            &mut control,
            HidKey::Tab,
            ButtonState::Pressed,
        );
        key(
            &mut runtime,
            &mut control,
            HidKey::Tab,
            ButtonState::Released,
        );
        key(
            &mut runtime,
            &mut control,
            HidKey::Enter,
            ButtonState::Pressed,
        );
        key(
            &mut runtime,
            &mut control,
            HidKey::Enter,
            ButtonState::Released,
        );
        let rect = runtime
            .latest_capture_area_selection
            .expect("confirmed rectangle should be remembered");
        assert!(runtime.area_action.is_some());
        assert_eq!(runtime.input.mode, ui_status::InputMode::Absolute);

        // Escape from the OCR submenu returns to the Area menu first.
        runtime.area_action.as_mut().unwrap().ocr_menu = true;
        key(
            &mut runtime,
            &mut control,
            HidKey::Escape,
            ButtonState::Pressed,
        );
        key(
            &mut runtime,
            &mut control,
            HidKey::Escape,
            ButtonState::Released,
        );
        assert!(runtime.area_action.is_some());
        assert!(runtime.region_selection.is_none());
        assert_eq!(
            runtime.input.keyboard.menu().map(|menu| menu.title.clone()),
            Some("Area".into())
        );

        // Escape from the Area menu returns to the rectangle selector.
        key(
            &mut runtime,
            &mut control,
            HidKey::Escape,
            ButtonState::Pressed,
        );
        key(
            &mut runtime,
            &mut control,
            HidKey::Escape,
            ButtonState::Released,
        );
        assert!(runtime.area_action.is_none());
        let selection = runtime
            .region_selection
            .as_ref()
            .expect("Area menu escape should return to selection");
        assert_eq!(selection.dialog.rect(), Some(rect));
        assert_eq!(
            selection.dialog.focus(),
            ui_status::SelectionFocus::BottomRight
        );
        assert_eq!(selection.previous_mode, ui_status::InputMode::Relative);
        assert_eq!(runtime.input.mode, ui_status::InputMode::Absolute);

        // Escape from the selector itself cancels and restores input mode.
        key(
            &mut runtime,
            &mut control,
            HidKey::Escape,
            ButtonState::Pressed,
        );
        key(
            &mut runtime,
            &mut control,
            HidKey::Escape,
            ButtonState::Released,
        );
        assert!(runtime.region_selection.is_none());
        assert!(runtime.area_action.is_none());
        assert_eq!(runtime.input.mode, ui_status::InputMode::Relative);
        runtime.shutdown();
    }

    #[test]
    fn focus_loss_keeps_region_selection_and_area_menu() {
        let (mut control, mut ui) = ui_bridge::bridge();
        let mut runtime = capture_runtime(&mut control, &inventory());
        runtime.capture.initial = None;
        runtime.capture.geometry.update_dimensions((1024, 768));
        let path = Path::new("/dev/video24");
        let stream = start_test_playback(&mut control, &mut ui, path);
        let video = Rectangle::new(0, 0, 800, 600).unwrap();
        ui.publish(ui_bridge::PlaybackUpdate {
            stream,
            status: playback_status(PlaybackState::Playing),
            frame_hint: false,
            video_rectangle: Some(video),
        });
        runtime.process_ui_events(&mut control).unwrap();
        runtime.input.mode = ui_status::InputMode::Relative;
        runtime.start_capture_area_selection(&mut control, Instant::now());
        let key = |runtime: &mut super::ControlRuntime,
                   control: &mut ui_bridge::ApplicationSide,
                   key: HidKey,
                   state: ButtonState| {
            runtime.handle_keyboard_event(
                control,
                keyboard::KeyboardEvent::Key {
                    keyboard: keyboard::KeyboardId(1),
                    key,
                    state,
                },
            );
        };
        key(
            &mut runtime,
            &mut control,
            HidKey::Right,
            ButtonState::Pressed,
        );
        key(
            &mut runtime,
            &mut control,
            HidKey::Right,
            ButtonState::Released,
        );
        let rect = runtime.region_selection.as_ref().unwrap().dialog.rect();
        assert!(rect.is_some());

        runtime.handle_keyboard_event(
            &mut control,
            keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)),
        );
        assert_eq!(
            runtime
                .region_selection
                .as_ref()
                .and_then(|session| session.dialog.rect()),
            rect
        );
        assert_eq!(runtime.input.mode, ui_status::InputMode::Absolute);

        runtime.handle_keyboard_event(
            &mut control,
            keyboard::KeyboardEvent::Enter(keyboard::KeyboardId(1)),
        );
        key(
            &mut runtime,
            &mut control,
            HidKey::Enter,
            ButtonState::Pressed,
        );
        key(
            &mut runtime,
            &mut control,
            HidKey::Enter,
            ButtonState::Released,
        );
        assert!(runtime.area_action.is_some());

        runtime.handle_keyboard_event(
            &mut control,
            keyboard::KeyboardEvent::Leave(keyboard::KeyboardId(1)),
        );
        assert!(runtime.area_action.is_some());
        assert_eq!(
            runtime.input.keyboard.menu().map(|menu| menu.title.clone()),
            Some("Area".into())
        );
        runtime.shutdown();
    }

    #[test]
    fn replacing_area_menu_cancels_area_session_without_closing_replacement() {
        let (mut control, _ui) = ui_bridge::bridge();
        let mut runtime = capture_runtime(&mut control, &[]);
        let menu = actions::area_action_menu();
        runtime.input.keyboard.show_menu(Arc::clone(&menu));
        runtime.area_action = Some(super::AreaActionSession {
            rect: NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap(),
            accent: region_selection::SCREENSHOT_ACCENT,
            previous_mode: ui_status::InputMode::Relative,
            menu,
            ocr_menu: false,
            focus: ui_status::SelectionFocus::TopLeft,
            target_dimensions: (1440, 1080),
        });
        runtime.input.mode = ui_status::InputMode::Absolute;

        let replacement = actions::main_menu();
        runtime.input.keyboard.show_menu(Arc::clone(&replacement));
        runtime.present(&mut control, UiStatus::default(), None);

        assert!(runtime.area_action.is_none());
        assert_eq!(runtime.input.mode, ui_status::InputMode::Relative);
        assert!(
            runtime
                .input
                .keyboard
                .menu()
                .is_some_and(|menu| Arc::ptr_eq(&menu, &replacement))
        );
        runtime.shutdown();
    }

    #[test]
    fn runtime_event_batch_preserves_playback_hint_and_latest_status() {
        let (mut control, mut ui) = ui_bridge::bridge();
        let mut runtime = capture_runtime(&mut control, &[]);
        let stream = start_test_playback(&mut control, &mut ui, Path::new("/dev/video-events"));
        for (state, frame_hint) in [
            (PlaybackState::Starting, true),
            (PlaybackState::Playing, false),
        ] {
            ui.publish(ui_bridge::PlaybackUpdate {
                stream,
                status: playback_status(state),
                frame_hint,
                video_rectangle: None,
            });
        }
        assert!(runtime.process_ui_events(&mut control).unwrap());
        assert_eq!(
            control.current_status().unwrap().state,
            PlaybackState::Playing
        );
        assert!(!runtime.process_ui_events(&mut control).unwrap());
        ui.closing_notifier()();
        runtime.run(&mut control).unwrap();
        runtime.shutdown();
    }
}
