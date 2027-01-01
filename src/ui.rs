//! Native Wayland window, text panels, and embedded capture video.

use crate::application::{
    actions::ActionMenu,
    app_layout::{self, AppLayout, AppLayoutChoice},
    geometry::{self, Transformation, VideoGeometry},
    input_capture::{EndReason, Request as CaptureRequest, Update as CaptureUpdate},
    keyboard::KeyboardEvent,
    pointer::{Layout, PointerEvent},
    ui_status::{UiStatus, VideoProblem},
};
use crate::{
    cli::MenuKey,
    compositor::{CompositorFeedback, CompositorFeedbackState},
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_dispatch2, delegate_registry,
    dispatch2::Dispatch2,
    output::{OutputHandler, OutputState},
    reexports::{
        calloop::{
            EventLoop,
            ping::{Ping, make_ping},
        },
        calloop_wayland_source::WaylandSource,
    },
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    seat::{SeatState, pointer::PointerData},
    shell::{
        WaylandSurface,
        xdg::{
            XdgShell, XdgSurface,
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{Shm, ShmHandler},
    subcompositor::SubcompositorState,
};
use std::{
    io,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::{GlobalList, registry_queue_init},
    protocol::{wl_output, wl_surface},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_dmabuf_feedback_v1, zwp_linux_dmabuf_v1, zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_video::{
    CaptureConfig, HardwarePlaybackConfig, ImageCaptureRequest, Playback, PlaybackFailure,
    PlaybackPath, PlaybackState, PlaybackStatus, Rectangle, ScreenshotRequest, ViewCrop,
};

mod background;
mod buffers;
mod clipboard;
mod decorations;
mod input_capture;
mod keyboard;
mod menu;
mod panel;
mod render;
mod scale_overlay;
mod selection_overlay;
mod solid_overlay;
mod status;
mod text;

use background::Background;
use decorations::{Decorations, LocalPointer};
use menu::Menu;
use panel::{Placement, TextPanel};
use scale_overlay::ScaleOverlay;
use selection_overlay::SelectionOverlay;
use solid_overlay::OverlayHost;
use text::{Span, TextAlignment, TextContent, Tone};

const INITIAL_SIZE: (u32, u32) = (960, 540);

/// Application control for the current window. Recovery policy stays with the
/// caller; replacing a stopped playback creates a fresh worker and frame state.
pub struct Viewer<'a> {
    playback: &'a mut Option<Playback>,
    ui: &'a mut Ui,
    connection: &'a Connection,
    globals: &'a GlobalList,
    ping: &'a Ping,
}

impl Viewer<'_> {
    /// Wake the event loop and its control callback from a caller-owned worker.
    /// Repeated calls coalesce; this callback does not access UI state.
    pub fn wakeup(&self) -> impl Fn() + Send + 'static {
        let ping = self.ping.clone();
        move || ping.ping()
    }

    pub fn start(
        &mut self,
        order: Vec<PlaybackPath>,
        gpu: HardwarePlaybackConfig,
        prepare_capture: impl FnOnce() -> io::Result<CaptureConfig> + Send + 'static,
    ) -> io::Result<()> {
        if let Some(playback) = self.playback.as_ref() {
            let status = playback.current_status();
            if matches!(status.failure, Some(PlaybackFailure::CleanupFailed(_))) {
                return Err(io::Error::other(
                    "Previous playback teardown failed; cannot start a replacement",
                ));
            }
            assert_eq!(
                status.state,
                PlaybackState::Stopped,
                "Stop the previous playback before starting a replacement"
            );
        }
        drop(self.playback.take());
        let mut playback = Playback::new(
            self.connection,
            self.globals,
            self.ui.window.wl_surface(),
            self.ui.video_rectangle()?,
            self.ui.view_crop(),
        )?;
        playback.place_below(self.ui.video_problem.surface())?;
        let ping = self.ping.clone();
        playback.start(order, gpu, prepare_capture, move || ping.ping())?;
        *self.playback = Some(playback);
        self.ui.playback_status = None;
        self.ui.redraw = true;
        Ok(())
    }

    pub(crate) fn request_clipboard(&mut self, mode: crate::application::paste::PasteMode) {
        self.ui
            .clipboard
            .request(mode, self.ui.keyboards.clipboard_source());
    }

    pub(crate) fn take_clipboard(
        &mut self,
    ) -> Option<Result<crate::application::paste::ClipboardText, String>> {
        self.ui.clipboard.take_completed()
    }

    pub fn current_status(&self) -> Option<PlaybackStatus> {
        self.playback.as_ref().map(Playback::current_status)
    }

    pub(crate) fn compositor_feedback(&self) -> Option<&CompositorFeedback> {
        self.ui.compositor_feedback.snapshot()
    }

    pub fn current_video_rectangle(&self) -> Option<Rectangle> {
        self.ui
            .pointer_layout
            .map(|layout| layout.rectangle)
            .or_else(|| self.ui.video_rectangle().ok())
    }

    pub fn last_frame_at(&self) -> Option<Instant> {
        self.playback.as_ref().and_then(Playback::last_frame_at)
    }

    pub(crate) fn request_screenshot(&mut self, request: ScreenshotRequest) -> Result<(), String> {
        self.playback
            .as_ref()
            .ok_or_else(|| "No active video playback".to_owned())?
            .request_screenshot(request)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn take_screenshot_result(&mut self) -> Option<Result<PathBuf, String>> {
        self.playback
            .as_ref()
            .and_then(Playback::take_screenshot_result)
    }

    pub(crate) fn request_image(&mut self, request: ImageCaptureRequest) -> Result<(), String> {
        self.playback
            .as_ref()
            .ok_or_else(|| "No active video playback".to_owned())?
            .request_image(request)
            .map_err(|error| error.to_string())
    }

    pub(crate) fn take_image_result(&mut self) -> Option<Result<Vec<u8>, String>> {
        self.playback.as_ref().and_then(Playback::take_image_result)
    }

    pub(crate) fn set_clipboard_image(&mut self, bytes: Vec<u8>) -> Result<(), String> {
        let (seat, serial) = self.ui.keyboards.clipboard_write_target()?;
        self.ui.clipboard.write_image(&seat, serial, bytes)
    }

    pub(crate) fn set_clipboard_text(&mut self, text: String) -> Result<(), String> {
        let (seat, serial) = self.ui.keyboards.clipboard_write_target()?;
        self.ui.clipboard.write_text(&seat, serial, text)
    }

    /// Consume the current stream's coalesced arrival-timing hint.
    pub fn take_frame_hint(&self) -> bool {
        self.playback
            .as_ref()
            .is_some_and(Playback::take_frame_hint)
    }

    /// Apply application-resolved presentation state; performs no device I/O.
    pub fn set_status(&mut self, status: UiStatus) {
        self.ui.apply_status(&status);
    }

    /// Apply one application-resolved geometry snapshot; resizing does not change it.
    pub fn set_video_geometry(&mut self, geometry: VideoGeometry) {
        if self.ui.video_geometry != Some(geometry) {
            let previous = self.ui.video_geometry.map(|value| value.transformation);
            if previous != Some(geometry.transformation) {
                log::info!(
                    "Video display aspect ratio: {}",
                    geometry.transformation.display_aspect(),
                );
            }
            self.ui.video_geometry = Some(geometry);
            self.ui.redraw = true;
        }
    }

    pub fn request_shutdown(&self) {
        if let Some(playback) = self.playback.as_ref() {
            playback.request_shutdown();
        }
    }

    pub fn close(&mut self) {
        self.ui.close = true;
    }

    pub(crate) fn toggle_fullscreen(&mut self) {
        self.ui.fullscreen = !self.ui.fullscreen;
        if self.ui.fullscreen {
            self.ui.window.set_fullscreen(None);
        } else {
            self.ui.window.unset_fullscreen();
        }
    }

    pub(crate) fn set_input_capture(&mut self, request: CaptureRequest) {
        let seat = self.ui.keyboards.focused_seat();
        let pointer = self
            .ui
            .pointers
            .iter()
            .find(|pointer| {
                pointer
                    .pointer()
                    .data::<PointerData<()>>()
                    .is_some_and(|data| Some(data.seat()) == seat.as_ref())
            })
            .map(|pointer| pointer.pointer().clone());
        self.ui
            .input_capture
            .request(request, self.ui.window.wl_surface(), seat, pointer);
    }

    pub(crate) fn is_closing(&self) -> bool {
        self.ui.close
    }
}

/// Own the window and dispatch Wayland events until the compositor requests close.
/// Call on the application's UI thread after startup device selection.
pub fn run(
    prepare_capture: impl FnOnce() -> io::Result<CaptureConfig> + Send + 'static,
) -> io::Result<()> {
    crate::application::run_playback(prepare_capture)
}

/// Drives a window with caller-owned playback policy. The callback must stay
/// nonblocking; its returned timeout bounds the wait until the next callback.
/// The caller supplies presentation state through Viewer::set_status().
/// Callback errors close the window through normal playback teardown.
/// List configured XKB layout names for `--app-layout list`.
pub(crate) fn list_app_layouts() -> io::Result<String> {
    let mut names = String::new();
    for name in keyboard::configured_layout_names()? {
        names.push_str(&name);
        names.push('\n');
    }
    Ok(names)
}

/// Configured XKB layout names for OCR language ordering.
pub(crate) fn configured_app_layout_names() -> io::Result<Vec<String>> {
    keyboard::configured_layout_names()
}

/// Frontend callbacks and session-local layout settings supplied by the caller.
pub(crate) struct Frontend {
    pub(crate) keyboard_event: Box<dyn Fn(KeyboardEvent) + Send>,
    pub(crate) app_layout_event: Box<dyn Fn(AppLayout) + Send>,
    pub(crate) layout_names_event: Box<dyn Fn(Vec<String>) + Send>,
    pub(crate) app_layout: AppLayoutChoice,
    pub(crate) menu_key: MenuKey,
    pub(crate) pointer_event: Box<dyn Fn(PointerEvent) + Send>,
    pub(crate) capture_event: Box<dyn Fn(CaptureUpdate) + Send>,
}

pub fn run_with(
    mut control: impl FnMut(&mut Viewer<'_>) -> io::Result<Option<Duration>>,
) -> io::Result<()> {
    run_with_lifecycle(
        move |viewer| {
            if viewer.is_closing() {
                Ok(None)
            } else {
                control(viewer)
            }
        },
        || {},
        UiStatus::default(),
        Frontend {
            keyboard_event: Box::new(|_| {}),
            app_layout_event: Box::new(|_| {}),
            layout_names_event: Box::new(|_| {}),
            app_layout: AppLayoutChoice::Auto,
            menu_key: MenuKey::Named(crate::hid_key::HidKey::ScrollLock),
            pointer_event: Box::new(|_| {}),
            capture_event: Box::new(|_| {}),
        },
    )
}

/// The application bridge also runs during teardown, to receive closing and
/// final playback state. Notify close once, before waiting for native cleanup.
pub(crate) fn run_with_lifecycle(
    mut control: impl FnMut(&mut Viewer<'_>) -> io::Result<Option<Duration>>,
    notify_closing: impl FnOnce(),
    initial_status: UiStatus,
    frontend: Frontend,
) -> io::Result<()> {
    let Frontend {
        keyboard_event,
        app_layout_event,
        layout_names_event,
        app_layout,
        menu_key,
        pointer_event,
        capture_event,
    } = frontend;
    let connection = Connection::connect_to_env().map_err(|error| {
        io::Error::new(
            io::ErrorKind::NotConnected,
            format!("Cannot connect to the Wayland compositor: {error}"),
        )
    })?;
    let (globals, queue) = registry_queue_init::<Ui>(&connection).map_err(io::Error::other)?;
    let qh = queue.handle();
    let mut event_loop = EventLoop::<Ui>::try_new()?;
    let (ping, source) = make_ping()?;
    event_loop
        .handle()
        .insert_source(source, |_, _, _| {})
        .map_err(|error| io::Error::other(error.to_string()))?;

    let compositor = CompositorState::bind(&globals, &qh).map_err(io::Error::other)?;
    let subcompositor = SubcompositorState::bind(compositor.wl_compositor().clone(), &globals, &qh)
        .map_err(io::Error::other)?;
    let shell = XdgShell::bind(&globals, &qh).map_err(io::Error::other)?;
    let shm = Shm::bind(&globals, &qh).map_err(io::Error::other)?;
    let window = shell.create_window(
        compositor.create_surface(&qh),
        WindowDecorations::RequestServer,
        &qh,
    );
    window.set_title("waykvmviewer");
    window.set_app_id("io.github.dionorgua.waykvmviewer");
    window.set_min_size(Some((160, 90)));
    let background = Background::new(&globals, &qh, &shm, window.wl_surface())?;
    let renderer = render::Worker::spawn(Shm::from(shm.wl_shm().clone()), ping.clone())?;
    let video_problem = TextPanel::new(
        window.wl_surface(),
        &compositor,
        &subcompositor,
        &qh,
        Placement::Fill,
        render::Panel::VideoProblem,
    )?;
    let scale_overlay = ScaleOverlay::new(
        &globals,
        &qh,
        &shm,
        window.wl_surface(),
        &compositor,
        &subcompositor,
    )?;
    scale_overlay.place_above(video_problem.surface());
    let selection_overlay = SelectionOverlay::new(OverlayHost {
        globals: &globals,
        qh: &qh,
        shm: &shm,
        parent: window.wl_surface(),
        compositor: &compositor,
        subcompositor: &subcompositor,
    })?;
    selection_overlay.place_above_surface(scale_overlay.top_surface());
    let mut osd = TextPanel::new(
        window.wl_surface(),
        &compositor,
        &subcompositor,
        &qh,
        Placement::Bottom,
        render::Panel::Osd,
    )?;
    osd.place_above_surface(selection_overlay.top_surface());
    let video_tone = status::video_tone(initial_status.video);
    let osd_lines = status::lines(&initial_status, &AppLayout::us());
    osd.set_text(if initial_status.osd.visible {
        Some(TextContent::new(osd_lines.clone(), TextAlignment::Left))
    } else {
        None
    });
    let menu = TextPanel::new(
        window.wl_surface(),
        &compositor,
        &subcompositor,
        &qh,
        Placement::Center,
        render::Panel::Menu,
    )?;
    menu.place_above(&osd);
    let surface_feedback = request_dmabuf_feedback(&globals, &qh, window.wl_surface());

    let mut ui = Ui {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seats: SeatState::new(&globals, &qh),
        compositor,
        pointers: Vec::new(),
        hide_content_cursor: false,
        keyboards: keyboard::Keyboards::default(),
        clipboard: clipboard::Clipboard::new(&globals, &qh, event_loop.handle()),
        input_capture: input_capture::Capture::new(&globals, &qh, capture_event),
        keyboard_event,
        app_layout_event,
        layout_names_event,
        app_layout_choice: app_layout,
        menu_key,
        app_layout: AppLayout::us(),
        app_layout_selected: false,
        pointer_event,
        pointer_layout: None,
        shm,
        window,
        background,
        renderer,
        video_problem,
        scale_overlay,
        selection_overlay,
        show_abs_mouse_area: false,
        video_problem_state: None,
        osd,
        menu,
        menu_definition: None,
        playback_status: None,
        compositor_feedback: CompositorFeedbackState::default(),
        _dmabuf_feedback: surface_feedback,
        video_geometry: None,
        video_tone,
        osd_lines,
        status: UiStatus::default(),
        decorations: Decorations::new(Arc::new(subcompositor)),
        size: WindowSize::default(),
        scale: 1,
        configured: false,
        fullscreen: false,
        maximized: false,
        redraw: false,
        close: false,
        error: None,
    };
    // SeatState::new binds initial seats without calling new_seat; that
    // callback handles only later registry additions.
    for seat in ui.seats.seats() {
        ui.clipboard.add_seat(seat, &qh);
    }
    ui.apply_status(&initial_status);
    // Finish fallible window setup before starting a worker. This local is
    // dropped before Ui, keeping its window alive through playback shutdown.
    let mut playback: Option<Playback> = None;
    let mut notify_closing = Some(notify_closing);
    // xdg-shell requires an empty initial commit before its first configure.
    ui.window.commit();
    // Resolve initial per-surface DMA-BUF feedback before automatic GPU
    // selection can start playback. Supported compositors answer before the
    // sync roundtrip completes; absence of the feedback object leaves the
    // inventory order untouched.
    let mut queue = queue;
    if ui._dmabuf_feedback.is_some() {
        queue.roundtrip(&mut ui).map_err(io::Error::other)?;
    }
    WaylandSource::new(connection.clone(), queue)
        .insert(event_loop.handle())
        .map_err(io::Error::other)?;
    loop {
        if ui.close {
            ui.input_capture.end(EndReason::Closing);
            if let Some(notify) = notify_closing.take() {
                notify();
            }
        }
        if let Some(playback) = &mut playback {
            match playback.poll() {
                Ok(commit) => ui.redraw |= commit,
                Err(error) => ui.fail(error),
            }
            let current = playback.current_status();
            if ui.playback_status.as_ref() != Some(&current) {
                if current.capture_dimensions
                    != ui
                        .playback_status
                        .as_ref()
                        .and_then(|status| status.capture_dimensions)
                {
                    ui.redraw = true;
                }
                if current.failure.as_ref()
                    != ui
                        .playback_status
                        .as_ref()
                        .and_then(|status| status.failure.as_ref())
                    && let Some(error) = &current.failure
                {
                    log::error!("Video playback failed: {error}");
                }
                log::debug!(
                    "Video playback: {:?}, frames: {:?}",
                    current.state,
                    current.frames
                );
                ui.playback_status = Some(current);
            }
        }
        ui.clipboard.expire(Instant::now());
        let timeout = match control(&mut Viewer {
            playback: &mut playback,
            ui: &mut ui,
            connection: &connection,
            globals: &globals,
            ping: &ping,
        }) {
            Ok(timeout) => timeout,
            Err(error) => {
                ui.fail(error);
                None
            }
        };
        let timeout = timeout
            .into_iter()
            .chain(
                ui.clipboard
                    .deadline()
                    .map(|deadline| deadline.saturating_duration_since(Instant::now())),
            )
            .min();
        if !ui.close && ui.configured {
            match ui.draw() {
                Err(error) => ui.fail(error),
                Ok(false) => {}
                Ok(true) => match ui.video_rectangle() {
                    Ok(rectangle) => {
                        let crop = ui.view_crop();
                        if let Some(playback) = &playback {
                            playback.set_presentation(rectangle, crop);
                        }
                        ui.pointer_layout = ui.geometry().map(|geometry| Layout {
                            rectangle,
                            geometry,
                            viewport: ui.status.viewport,
                        });
                    }
                    Err(error) => ui.fail(error),
                },
            }
        }
        // Cursor hit testing uses the same layout just committed for input.
        ui.refresh_cursors(&connection);
        if ui.close {
            ui.input_capture.end(EndReason::Closing);
            ui.renderer.request_shutdown();
            if let Some(notify) = notify_closing.take() {
                notify();
            }
            if let Some(playback) = &playback {
                playback.request_shutdown();
            }
            if playback
                .as_ref()
                .is_none_or(|playback| playback.current_status().state == PlaybackState::Stopped)
            {
                break;
            }
        }
        // Apply worker/control updates before waiting, so a final notification
        // is drawn even when no further events or periodic timeout follow it.
        if let Err(error) = event_loop.dispatch(timeout, &mut ui) {
            // Dispatch cannot continue after connection failure. Request stop
            // while the window/display are still owned, then join below.
            ui.fail(io::Error::other(error));
            break;
        }
    }
    ui.input_capture.end(EndReason::Closing);
    if let Some(notify) = notify_closing.take() {
        notify();
    }
    if let Some(playback) = &playback {
        playback.request_shutdown();
    }
    drop(playback);
    ui.error.take().map_or(Ok(()), Err)
}

struct Ui {
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    compositor: CompositorState,
    pointers: Vec<LocalPointer>,
    hide_content_cursor: bool,
    keyboards: keyboard::Keyboards,
    clipboard: clipboard::Clipboard,
    input_capture: input_capture::Capture,
    keyboard_event: Box<dyn Fn(KeyboardEvent) + Send>,
    app_layout_event: Box<dyn Fn(AppLayout) + Send>,
    layout_names_event: Box<dyn Fn(Vec<String>) + Send>,
    app_layout_choice: AppLayoutChoice,
    menu_key: MenuKey,
    app_layout: AppLayout,
    app_layout_selected: bool,
    pointer_event: Box<dyn Fn(PointerEvent) + Send>,
    pointer_layout: Option<Layout>,
    shm: Shm,
    background: Background,
    renderer: render::Worker,
    video_problem: TextPanel,
    scale_overlay: ScaleOverlay,
    selection_overlay: SelectionOverlay,
    show_abs_mouse_area: bool,
    video_problem_state: Option<VideoProblem>,
    osd: TextPanel,
    menu: TextPanel,
    menu_definition: Option<Arc<ActionMenu>>,
    playback_status: Option<PlaybackStatus>,
    compositor_feedback: CompositorFeedbackState,
    _dmabuf_feedback: Option<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1>,
    video_geometry: Option<VideoGeometry>,
    video_tone: Tone,
    osd_lines: [Vec<Span>; 3],
    status: UiStatus,
    decorations: Decorations,
    window: Window,
    size: WindowSize,
    scale: i32,
    configured: bool,
    // Latest requested state, reconciled with each compositor configure.
    fullscreen: bool,
    maximized: bool,
    redraw: bool,
    close: bool,
    // Retain the first UI error until playback has stopped.
    error: Option<io::Error>,
}

impl Ui {
    fn geometry(&self) -> Option<VideoGeometry> {
        self.video_geometry.or_else(|| {
            self.playback_status
                .as_ref()
                .and_then(|status| status.capture_dimensions)
                .and_then(VideoGeometry::capture)
        })
    }

    fn video_rectangle(&self) -> io::Result<Rectangle> {
        self.size
            .video_rectangle(self.geometry().map(|geometry| geometry.transformation))
    }

    fn view_crop(&self) -> Option<ViewCrop> {
        let viewport = self.status.viewport;
        if viewport.is_fit() {
            return None;
        }
        let (x, y, width, height) = viewport.crop().bounds();
        let x = x.clamp(0.0, 1.0);
        let y = y.clamp(0.0, 1.0);
        let width = width.min(1.0 - x);
        let height = height.min(1.0 - y);
        ViewCrop::new(x, y, width, height).ok()
    }

    fn fail(&mut self, error: io::Error) {
        self.error.get_or_insert(error);
        self.close = true;
    }

    fn apply_status(&mut self, status: &UiStatus) {
        let viewport_changed = self.status.viewport != status.viewport;
        self.status = status.clone();
        if viewport_changed {
            self.redraw = true;
        }
        self.show_abs_mouse_area = status.show_abs_mouse_area;
        self.hide_content_cursor = decorations::content_cursor_hidden(status);
        if self.menu_definition != status.menu {
            if let Err(error) = self.set_menu(status.menu.as_deref().map(Menu::from)) {
                self.fail(error);
            } else {
                self.menu_definition = status.menu.clone();
            }
        }
        let video_problem = status.video_problem;
        if video_problem != self.video_problem_state {
            let text = video_problem.map(|problem| {
                let mut content = TextContent::new(
                    [vec![Span::colored(
                        status::problem_text(problem),
                        Tone::Dimmed,
                    )]],
                    TextAlignment::CenterBoth,
                );
                content.double_size = true;
                content
            });
            self.video_problem.set_text(text);
            self.video_problem_state = video_problem;
        }
        let tone = status::video_tone(status.video);
        if tone != self.video_tone {
            log::info!(
                "VIDEO LED: {} -> {} ({:?})",
                self.video_tone.color_name(),
                tone.color_name(),
                status.video,
            );
            self.video_tone = tone;
        }
        self.refresh_osd();
    }

    /// Resolve the session app layout once from the first usable keymap. The
    /// application receives one copy for shortcut matching; the UI keeps another
    /// for OSD key labels.
    fn select_app_layout_once(&mut self) {
        if self.app_layout_selected {
            return;
        }
        let Some(keymap) = self.keyboards.layout_keymap().cloned() else {
            return;
        };
        let keymap = match crate::text_input::TextKeymap::parse(&keymap) {
            Ok(keymap) => keymap,
            Err(error) => {
                log::warn!("Cannot parse the keyboard layout for local shortcuts: {error}");
                return;
            }
        };
        let layout_names = app_layout::layout_names(&keymap)
            .map(str::to_owned)
            .collect::<Vec<_>>();
        let required = app_layout::required_characters(self.menu_key.character());
        match app_layout::select(&keymap, self.app_layout_choice.clone(), &required) {
            Ok(selection) => {
                if let Some(warning) = selection.warning {
                    log::warn!("{warning}");
                }
                self.app_layout = selection.layout;
                self.app_layout_selected = true;
                (self.app_layout_event)(self.app_layout.clone());
                (self.layout_names_event)(layout_names);
                self.refresh_osd();
            }
            Err(error) => self.fail(io::Error::new(
                io::ErrorKind::InvalidInput,
                error.to_string(),
            )),
        }
    }

    fn refresh_osd(&mut self) {
        let lines = status::lines(&self.status, &self.app_layout);
        if lines != self.osd_lines {
            self.osd.set_text(if lines.iter().all(Vec::is_empty) {
                None
            } else {
                Some(TextContent::new(lines.clone(), TextAlignment::Left))
            });
            self.osd_lines = lines;
        }
    }

    /// Replace the one displayed menu, or hide it with None. Control logic owns
    /// key handling and which menu to supply; rendering retains no menu stack.
    fn set_menu(&mut self, menu: Option<Menu>) -> io::Result<()> {
        let lines = menu.map(Menu::into_styled_lines).transpose()?;
        let content = lines.map(|lines| {
            log::debug!("Menu content set: {} lines", lines.len());
            TextContent::new(
                lines
                    .into_iter()
                    .map(|line| vec![Span::colored(line.text, line.tone)]),
                TextAlignment::Left,
            )
        });
        if content.is_none() {
            log::debug!("Menu content cleared");
        }
        self.menu.set_text(content);
        Ok(())
    }

    fn draw(&mut self) -> io::Result<bool> {
        self.renderer.check()?;
        let mut commit = false;
        let area = if self.show_abs_mouse_area {
            self.geometry()
                .and_then(|geometry| geometry.transformation.active_area())
                .and_then(|area| self.status.viewport.frame_rect_to_visible_view(area))
                .map(|area| self.video_rectangle().map(|rectangle| (rectangle, area)))
                .transpose()?
        } else {
            None
        };
        commit |= self.scale_overlay.update(area)?;
        let region_selection = self.status.region_selection.map(|mut selection| {
            selection.rect = selection
                .rect
                .and_then(|rect| self.status.viewport.frame_rect_to_visible_view(rect));
            selection
        });
        let selection_video = self.video_rectangle().ok();
        commit |= self
            .selection_overlay
            .update(region_selection, selection_video)?;
        // Release events wake Wayland dispatch. Recycle only then, never by a
        // periodic check. Panels submit only changed requests and take ready buffers.
        for panel in [&mut self.video_problem, &mut self.osd, &mut self.menu] {
            commit |= panel.update(&self.renderer, self.size.current, self.scale)?;
        }
        let layout_changed = self.redraw;
        if layout_changed {
            self.background
                .apply(self.window.wl_surface(), self.size.current)?;
            let (x, y, width, height) = self.decorations.draw(self.size.current)?;
            self.window
                .xdg_surface()
                .set_window_geometry(x, y, width, height);
            self.redraw = false;
            commit = true;
        }
        // Synchronized child updates need a parent commit, but OSD-only commits
        // neither repaint nor damage the root's retained solid-color buffer.
        if commit {
            self.window.commit();
        }
        Ok(layout_changed)
    }
}

struct WindowSize {
    current: (u32, u32),
    normal: (u32, u32),
}

impl Default for WindowSize {
    fn default() -> Self {
        Self {
            current: INITIAL_SIZE,
            normal: INITIAL_SIZE,
        }
    }
}

impl WindowSize {
    fn video_rectangle(&self, transformation: Option<Transformation>) -> io::Result<Rectangle> {
        // Before preparation there is no image; use the full content area.
        let aspect = transformation.map_or_else(
            || f64::from(self.current.0) / f64::from(self.current.1),
            Transformation::display_aspect,
        );
        geometry::video_rectangle(self.current, aspect).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cannot fit video in the current window",
            )
        })
    }

    fn configure(&mut self, configure: &WindowConfigure) {
        let constrained =
            configure.is_maximized() || configure.is_fullscreen() || configure.is_tiled();
        let fallback = if constrained {
            self.current
        } else {
            self.normal
        };
        self.current = (
            configure.new_size.0.map_or(fallback.0, |width| width.get()),
            configure
                .new_size
                .1
                .map_or(fallback.1, |height| height.get()),
        );
        if !constrained {
            self.normal = self.current;
        }
    }
}

impl WindowHandler for Ui {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &Window) {
        self.close = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &Window,
        mut configure: WindowConfigure,
        _: u32,
    ) {
        log::debug!("Window configure: {configure:?}");
        if let Err(error) = self.decorations.configure(
            &self.window,
            &self.compositor,
            &self.shm,
            qh,
            &mut configure,
            self.scale,
        ) {
            self.fail(error);
            return;
        }
        self.size.configure(&configure);
        self.fullscreen = configure.is_fullscreen();
        self.maximized = configure.is_maximized();
        self.configured = true;
        self.redraw = true;
    }
}

impl CompositorHandler for Ui {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        surface: &wl_surface::WlSurface,
        factor: i32,
    ) {
        if surface == self.window.wl_surface() {
            self.scale = if surface.version() >= 3 {
                factor.max(1)
            } else {
                1
            };
            self.decorations.set_scale(self.scale);
            self.redraw = true;
        }
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {}

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for Ui {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }

    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for Ui {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for Ui {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }

    registry_handlers![OutputState, SeatState];
}

struct DmabufGlobalData;
struct DmabufFeedbackData;

impl Dispatch2<ZwpLinuxDmabufV1, Ui> for DmabufGlobalData {
    fn event(
        &self,
        _: &mut Ui,
        _: &ZwpLinuxDmabufV1,
        _: zwp_linux_dmabuf_v1::Event,
        _: &Connection,
        _: &QueueHandle<Ui>,
    ) {
    }
}

impl Dispatch2<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1, Ui> for DmabufFeedbackData {
    fn event(
        &self,
        state: &mut Ui,
        _: &zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &Connection,
        _: &QueueHandle<Ui>,
    ) {
        state.compositor_feedback.handle_event(event);
    }
}

fn request_dmabuf_feedback(
    globals: &GlobalList,
    qh: &QueueHandle<Ui>,
    surface: &wl_surface::WlSurface,
) -> Option<zwp_linux_dmabuf_feedback_v1::ZwpLinuxDmabufFeedbackV1> {
    let dmabuf = globals
        .bind::<ZwpLinuxDmabufV1, Ui, _>(qh, 3..=6, DmabufGlobalData)
        .ok()?;
    if dmabuf.version() < 4 {
        return None;
    }
    Some(dmabuf.get_surface_feedback(surface, qh, DmabufFeedbackData))
}

delegate_registry!(Ui);
delegate_dispatch2!(Ui);

#[cfg(test)]
mod tests {
    use super::{INITIAL_SIZE, VideoGeometry, WindowConfigure, WindowSize};
    use crate::application::geometry::{
        AbsMouseArea, AspectRatio, AspectSelection, ScaleMode, ScaleSettings, Transformation,
    };
    use smithay_client_toolkit::reexports::csd_frame::WindowState;

    fn configure(size: (Option<u32>, Option<u32>), state: WindowState) -> WindowConfigure {
        let mut configure = WindowConfigure::default();
        configure.new_size = (
            size.0.map(|width| width.try_into().unwrap()),
            size.1.map(|height| height.try_into().unwrap()),
        );
        configure.state = state;
        configure
    }

    #[test]
    fn unspecified_initial_size_uses_the_default() {
        let mut size = WindowSize::default();
        size.configure(&WindowConfigure::default());
        assert_eq!(size.current, INITIAL_SIZE);
    }

    #[test]
    fn restore_uses_the_last_normal_size_when_the_compositor_leaves_it_unspecified() {
        let mut size = WindowSize::default();
        size.configure(&configure((Some(800), Some(600)), WindowState::empty()));
        for state in [
            WindowState::MAXIMIZED,
            WindowState::FULLSCREEN,
            WindowState::TILED,
        ] {
            size.configure(&configure((Some(1920), Some(1080)), state));
            assert_eq!(size.current, (1920, 1080));
            size.configure(&WindowConfigure::default());
            assert_eq!(size.current, (800, 600));
        }
    }

    #[test]
    fn explicit_restore_dimensions_override_the_saved_size() {
        let mut size = WindowSize::default();
        size.configure(&configure((Some(1920), Some(1080)), WindowState::MAXIMIZED));
        size.configure(&configure((Some(700), None), WindowState::empty()));
        assert_eq!(size.current, (700, INITIAL_SIZE.1));
    }

    #[test]
    fn video_layout_uses_capture_fallback_until_source_aspect_is_supplied() {
        let mut size = WindowSize::default();
        size.configure(&configure((Some(1024), Some(768)), WindowState::empty()));
        assert_eq!(
            size.video_rectangle(None).unwrap(),
            wayland_video::Rectangle::new(0, 0, 1024, 768).unwrap()
        );
        assert_eq!(
            size.video_rectangle(
                VideoGeometry::capture((1920, 1080)).map(|geometry| geometry.transformation)
            )
            .unwrap(),
            wayland_video::Rectangle::new(0, 96, 1024, 576).unwrap()
        );
        assert_eq!(
            size.video_rectangle(
                VideoGeometry::capture((1024, 768)).map(|geometry| geometry.transformation)
            )
            .unwrap(),
            wayland_video::Rectangle::new(0, 0, 1024, 768).unwrap()
        );
    }

    #[test]
    fn resize_and_restore_recalculate_the_same_source_aspect() {
        let mut size = WindowSize::default();
        size.configure(&configure((Some(800), Some(600)), WindowState::empty()));
        let source = VideoGeometry::capture((1024, 768)).map(|geometry| geometry.transformation);
        let normal = size.video_rectangle(source).unwrap();
        assert_eq!(
            normal,
            wayland_video::Rectangle::new(0, 0, 800, 600).unwrap()
        );
        for state in [WindowState::MAXIMIZED, WindowState::FULLSCREEN] {
            size.configure(&configure((Some(1920), Some(1080)), state));
            assert_eq!(
                size.video_rectangle(source).unwrap(),
                wayland_video::Rectangle::new(240, 0, 1440, 1080).unwrap()
            );
            size.configure(&WindowConfigure::default());
            assert_eq!(size.video_rectangle(source).unwrap(), normal);
        }
    }

    #[test]
    fn video_layout_uses_the_full_frame_aspect_instead_of_content_aspect_or_osd_units() {
        let transformation = ScaleSettings {
            aspect: AspectSelection::FourThree,
            mode: ScaleMode::PreserveCaptureAspect,
        }
        .calculate((1920, 1080), None)
        .unwrap();
        let size = WindowSize::default();
        assert_eq!(
            size.video_rectangle(Some(transformation)).unwrap().bounds(),
            (0, 0, 960, 540),
        );
    }

    #[test]
    fn video_layout_uses_virtual_abs_area_proportions_without_cropping() {
        let size = WindowSize::default();
        let transformation = Transformation::new(
            AbsMouseArea::new(-0.125, -0.25, 1.25, 1.5).unwrap(),
            AspectRatio::FOUR_THREE,
        )
        .unwrap();
        assert_eq!(
            size.video_rectangle(Some(transformation)).unwrap().bounds(),
            (48, 0, 864, 540),
        );
        assert_eq!(
            transformation.abs_mouse_area().bounds(),
            (-0.125, -0.25, 1.25, 1.5)
        );
    }
}
