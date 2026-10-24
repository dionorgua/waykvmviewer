//! Native Wayland window ownership and background presentation.

use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    reexports::{calloop::EventLoop, calloop_wayland_source::WaylandSource},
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
use std::{io, sync::Arc};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    globals::registry_queue_init,
    protocol::{wl_output, wl_surface},
};

mod background;
mod decorations;

use background::Background;
use decorations::Decorations;

const INITIAL_SIZE: (u32, u32) = (960, 540);

/// Own the window and dispatch Wayland events until the compositor requests close.
/// Call on the application's UI thread after startup device selection.
pub fn run() -> io::Result<()> {
    let connection = Connection::connect_to_env().map_err(|error| {
        io::Error::new(
            io::ErrorKind::NotConnected,
            format!("Cannot connect to the Wayland compositor: {error}"),
        )
    })?;
    let (globals, queue) = registry_queue_init::<Ui>(&connection).map_err(io::Error::other)?;
    let qh = queue.handle();
    let mut event_loop = EventLoop::<Ui>::try_new()?;
    WaylandSource::new(connection, queue)
        .insert(event_loop.handle())
        .map_err(io::Error::other)?;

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

    let mut ui = Ui {
        registry: RegistryState::new(&globals),
        outputs: OutputState::new(&globals, &qh),
        seats: SeatState::new(&globals, &qh),
        compositor,
        pointers: Vec::new(),
        shm,
        window,
        background: Background::default(),
        decorations: Decorations::new(Arc::new(subcompositor)),
        size: WindowSize::default(),
        scale: 1,
        configured: false,
        redraw: false,
        close: false,
        error: None,
    };
    // xdg-shell requires an empty initial commit before its first configure.
    ui.window.commit();
    while !ui.close {
        event_loop
            .dispatch(None, &mut ui)
            .map_err(io::Error::other)?;
        if let Some(error) = ui.error.take() {
            return Err(error);
        }
        if !ui.close && ui.configured && ui.redraw {
            ui.draw()?;
        }
    }
    Ok(())
}

struct Ui {
    registry: RegistryState,
    outputs: OutputState,
    seats: SeatState,
    compositor: CompositorState,
    pointers: Vec<ThemedPointer>,
    shm: Shm,
    background: Background,
    decorations: Decorations,
    window: Window,
    size: WindowSize,
    scale: i32,
    configured: bool,
    redraw: bool,
    close: bool,
    // Return callback errors at the event-loop boundary.
    error: Option<io::Error>,
}

impl Ui {
    fn draw(&mut self) -> io::Result<()> {
        let ready = self.background.attach(
            &self.shm,
            self.window.wl_surface(),
            self.size.current,
            self.scale,
        )?;
        if ready {
            let (x, y, width, height) = self.decorations.draw(self.size.current)?;
            self.window
                .xdg_surface()
                .set_window_geometry(x, y, width, height);
            // Respond to the acknowledged configure with matching geometry and
            // buffer in one commit. Busy buffers defer the entire root commit.
            self.window.commit();
        }
        self.redraw = !ready;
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
            self.error = Some(error);
            return;
        }
        self.size.configure(&configure);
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
}
