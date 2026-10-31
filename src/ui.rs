//! Native Wayland window, text panels, and embedded capture video.

use crate::application::{
    actions::ActionMenu,
    geometry,
    keyboard::KeyboardEvent,
    pointer::PointerEvent,
    ui_status::{UiStatus, VideoProblem},
};
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_dispatch2, delegate_registry,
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
    seat::{SeatState, pointer::ThemedPointer},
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
    sync::Arc,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::{GlobalList, registry_queue_init},
    protocol::{wl_output, wl_shm, wl_surface},
};
use wayland_video::{
    CaptureConfig, Playback, PlaybackFailure, PlaybackState, PlaybackStatus, Rectangle,
};

mod buffers;
mod decorations;
mod keyboard;
mod menu;
mod panel;
mod status;
mod text;

use buffers::SurfaceBuffers;
use decorations::Decorations;
use menu::Menu;
use panel::{Placement, TextPanel};
use text::{Span, TextAlignment, TextRenderer, Tone};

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
        )?;
        playback.place_below(self.ui.video_problem.surface())?;
        let ping = self.ping.clone();
        playback.start(prepare_capture, move || ping.ping())?;
        *self.playback = Some(playback);
        self.ui.playback_status = None;
        self.ui.redraw = true;
        Ok(())
    }

    pub fn current_status(&self) -> Option<PlaybackStatus> {
        self.playback.as_ref().map(Playback::current_status)
    }

    pub fn last_frame_at(&self) -> Option<Instant> {
        self.playback.as_ref().and_then(Playback::last_frame_at)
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

    /// Application-selected source dimensions. Resizes keep this intended aspect;
    /// without an override the layout uses the prepared capture dimensions.
    pub fn set_video_dimensions(&mut self, dimensions: (u32, u32)) -> io::Result<()> {
        if dimensions.0 == 0 || dimensions.1 == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Video dimensions must be nonzero",
            ));
        }
        if self.ui.video_dimensions != Some(dimensions) {
            let previous = self.ui.video_dimensions.and_then(geometry::aspect_ratio);
            if let Some((width, height)) = geometry::aspect_ratio(dimensions)
                && previous != Some((width, height))
            {
                log::info!(
                    "Video display aspect ratio: {width}:{height} (source {}x{})",
                    dimensions.0,
                    dimensions.1,
                );
            }
            self.ui.video_dimensions = Some(dimensions);
            self.ui.redraw = true;
        }
        Ok(())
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
        |_| {},
        |_| {},
    )
}

/// The application bridge also runs during teardown, to receive closing and
/// final playback state. Notify close once, before waiting for native cleanup.
pub(crate) fn run_with_lifecycle(
    mut control: impl FnMut(&mut Viewer<'_>) -> io::Result<Option<Duration>>,
    notify_closing: impl FnOnce(),
    keyboard_event: impl Fn(KeyboardEvent) + Send + 'static,
    pointer_event: impl Fn(PointerEvent) + Send + 'static,
) -> io::Result<()> {
    let connection = Connection::connect_to_env().map_err(|error| {
        io::Error::new(
            io::ErrorKind::NotConnected,
            format!("Cannot connect to the Wayland compositor: {error}"),
        )
    })?;
    let (globals, queue) = registry_queue_init::<Ui>(&connection).map_err(io::Error::other)?;
    let qh = queue.handle();
    let mut event_loop = EventLoop::<Ui>::try_new()?;
    WaylandSource::new(connection.clone(), queue)
        .insert(event_loop.handle())
        .map_err(io::Error::other)?;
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
    window.set_app_id("waykvmviewer");
    window.set_min_size(Some((160, 90)));
    let mut text = TextRenderer::new()?;
    let video_problem = TextPanel::new(
        window.wl_surface(),
        &compositor,
        &subcompositor,
        &qh,
        Placement::Fill,
    )?;
    let mut osd = TextPanel::new(
        window.wl_surface(),
        &compositor,
        &subcompositor,
        &qh,
        Placement::Bottom,
    )?;
    osd.place_above(&video_problem);
    let initial_status = UiStatus::default();
    let video_tone = status::video_tone(initial_status.video);
    let osd_lines = status::lines(&initial_status);
    osd.set_text(Some(text.block(osd_lines.clone(), TextAlignment::Left)));
    let menu = TextPanel::new(
        window.wl_surface(),
        &compositor,
        &subcompositor,
        &qh,
        Placement::Center,
    )?;
    menu.place_above(&osd);

    let mut ui = Ui {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seats: SeatState::new(&globals, &qh),
        compositor,
        pointers: Vec::new(),
        keyboards: keyboard::Keyboards::default(),
        keyboard_event: Box::new(keyboard_event),
        pointer_event: Box::new(pointer_event),
        pointer_layout: None,
        shm,
        window,
        background: SurfaceBuffers::new(wl_shm::Format::Xrgb8888),
        video_problem,
        video_problem_state: None,
        osd,
        menu,
        menu_definition: None,
        text,
        playback_status: None,
        video_dimensions: None,
        video_tone,
        osd_lines,
        decorations: Decorations::new(Arc::new(subcompositor)),
        size: WindowSize::default(),
        scale: 1,
        configured: false,
        fullscreen: false,
        redraw: false,
        close: false,
        error: None,
    };
    ui.apply_status(&initial_status);
    ui.set_menu(None)?;
    // Finish fallible window setup before starting a worker. This local is
    // dropped before Ui, keeping its window alive through playback shutdown.
    let mut playback: Option<Playback> = None;
    let mut notify_closing = Some(notify_closing);
    // xdg-shell requires an empty initial commit before its first configure.
    ui.window.commit();
    loop {
        if ui.close
            && let Some(notify) = notify_closing.take()
        {
            notify();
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
        if !ui.close && ui.configured && ui.redraw {
            if let Err(error) = ui.draw() {
                ui.fail(error);
            } else if !ui.redraw {
                match ui.video_rectangle() {
                    Ok(rectangle) => {
                        if let Some(playback) = &playback {
                            playback.set_rectangle(rectangle);
                        }
                        ui.pointer_layout = ui
                            .video_dimensions
                            .or_else(|| {
                                ui.playback_status
                                    .as_ref()
                                    .and_then(|status| status.capture_dimensions)
                            })
                            .map(|dimensions| (rectangle, dimensions));
                    }
                    Err(error) => ui.fail(error),
                }
            }
        }
        if ui.close {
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
    pointers: Vec<ThemedPointer>,
    keyboards: keyboard::Keyboards,
    keyboard_event: Box<dyn Fn(KeyboardEvent) + Send>,
    pointer_event: Box<dyn Fn(PointerEvent) + Send>,
    pointer_layout: Option<(Rectangle, (u32, u32))>,
    shm: Shm,
    background: SurfaceBuffers,
    video_problem: TextPanel,
    video_problem_state: Option<VideoProblem>,
    osd: TextPanel,
    menu: TextPanel,
    menu_definition: Option<Arc<ActionMenu>>,
    text: TextRenderer,
    playback_status: Option<PlaybackStatus>,
    video_dimensions: Option<(u32, u32)>,
    video_tone: Tone,
    osd_lines: [Vec<Span>; 3],
    decorations: Decorations,
    window: Window,
    size: WindowSize,
    scale: i32,
    configured: bool,
    // Latest requested state, reconciled with each compositor configure.
    fullscreen: bool,
    redraw: bool,
    close: bool,
    // Retain the first UI error until playback has stopped.
    error: Option<io::Error>,
}

impl Ui {
    fn video_rectangle(&self) -> io::Result<Rectangle> {
        self.size.video_rectangle(self.video_dimensions.or_else(|| {
            self.playback_status
                .as_ref()
                .and_then(|status| status.capture_dimensions)
        }))
    }

    fn fail(&mut self, error: io::Error) {
        self.error.get_or_insert(error);
        self.close = true;
    }

    fn apply_status(&mut self, status: &UiStatus) {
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
                self.text
                    .block(
                        [vec![Span::text(status::problem_text(problem))]],
                        TextAlignment::CenterBoth,
                    )
                    .double_size()
            });
            self.video_problem.set_text(text);
            self.video_problem_state = video_problem;
            self.redraw = true;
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
        let lines = status::lines(status);
        if lines != self.osd_lines {
            self.osd.set_text(if lines.iter().all(Vec::is_empty) {
                None
            } else {
                Some(self.text.block(lines.clone(), TextAlignment::Left))
            });
            self.osd_lines = lines;
            self.redraw = true;
        }
    }

    /// Replace the one displayed menu, or hide it with None. Control logic owns
    /// key handling and which menu to supply; rendering retains no menu stack.
    fn set_menu(&mut self, menu: Option<Menu>) -> io::Result<()> {
        let lines = menu.map(Menu::into_lines).transpose()?;
        let block = lines.map(|lines| {
            self.text.block(
                lines.into_iter().map(|line| vec![Span::text(line)]),
                TextAlignment::Left,
            )
        });
        self.menu.set_text(block);
        self.redraw = true;
        Ok(())
    }

    fn draw(&mut self) -> io::Result<()> {
        let Some(background) =
            self.background
                .prepare(&self.shm, self.size.current, self.scale, |pixels, _| {
                    pixels.fill(0x0020_2a35_u32.to_ne_bytes())
                })?
        else {
            return Ok(());
        };
        let Some(video_problem) =
            self.video_problem
                .prepare(&self.shm, &mut self.text, self.size.current, self.scale)?
        else {
            return Ok(());
        };
        let Some(osd) =
            self.osd
                .prepare(&self.shm, &mut self.text, self.size.current, self.scale)?
        else {
            return Ok(());
        };
        let Some(menu) =
            self.menu
                .prepare(&self.shm, &mut self.text, self.size.current, self.scale)?
        else {
            return Ok(());
        };
        // Prepare every buffer before attaching any. An attached but uncommitted
        // buffer would stay busy if another surface deferred the root commit.
        let (x, y, width, height) = self.decorations.draw(self.size.current)?;
        let surface = self.window.wl_surface();
        if surface.version() >= 3 {
            surface.set_buffer_scale(self.scale);
        }
        background.attach_to(surface).map_err(io::Error::other)?;
        surface.damage(0, 0, i32::MAX, i32::MAX);
        video_problem.attach()?;
        osd.attach()?;
        menu.attach()?;
        self.window
            .xdg_surface()
            .set_window_geometry(x, y, width, height);
        // Apply matching content, panels, decorations, and geometry together.
        self.window.commit();
        self.redraw = false;
        Ok(())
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
    fn video_rectangle(&self, dimensions: Option<(u32, u32)>) -> io::Result<Rectangle> {
        // Before preparation there is no image; use the full content area.
        geometry::video_rectangle(self.current, dimensions.unwrap_or(self.current)).ok_or_else(
            || {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Cannot fit video in the current window",
                )
            },
        )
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
        if let Err(error) =
            self.decorations
                .configure(&self.window, &self.shm, qh, &mut configure, self.scale)
        {
            self.fail(error);
            return;
        }
        self.size.configure(&configure);
        self.fullscreen = configure.is_fullscreen();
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

delegate_registry!(Ui);
delegate_dispatch2!(Ui);

#[cfg(test)]
mod tests {
    use super::{INITIAL_SIZE, WindowConfigure, WindowSize};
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
            size.video_rectangle(Some((1920, 1080))).unwrap(),
            wayland_video::Rectangle::new(0, 96, 1024, 576).unwrap()
        );
        assert_eq!(
            size.video_rectangle(Some((1024, 768))).unwrap(),
            wayland_video::Rectangle::new(0, 0, 1024, 768).unwrap()
        );
    }

    #[test]
    fn resize_and_restore_recalculate_the_same_source_aspect() {
        let mut size = WindowSize::default();
        size.configure(&configure((Some(800), Some(600)), WindowState::empty()));
        let source = Some((1024, 768));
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
}
