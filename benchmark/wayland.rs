//! Protocol bindings and event routing for the benchmark's shared connection.

use super::color_window::ColorWindow;
use smithay_client_toolkit::{
    compositor::{CompositorHandler, CompositorState},
    delegate_dispatch2, delegate_registry,
    output::{OutputHandler, OutputState},
    reexports::protocols::wp::viewporter::client::{wp_viewport, wp_viewporter},
    registry::{ProvidesRegistryState, RegistryState},
    registry_handlers,
    shell::{
        WaylandSurface,
        xdg::{
            XdgShell,
            window::{Window, WindowConfigure, WindowDecorations, WindowHandler},
        },
    },
    shm::{Shm, ShmHandler},
};
use std::io;
use wayland_client::{
    Connection, QueueHandle, delegate_noop,
    globals::GlobalList,
    protocol::{wl_output, wl_surface},
};

/// Dispatch state for the caller-owned connection and event loop.
/// New Wayland components can join this state without creating another connection.
pub struct WaylandState {
    registry: RegistryState,
    outputs: OutputState,
    shm: Shm,
    pub color_window: ColorWindow,
}

impl WaylandState {
    pub fn new(globals: &GlobalList, qh: &QueueHandle<Self>, fullscreen: bool) -> io::Result<Self> {
        let compositor = CompositorState::bind(globals, qh).map_err(io::Error::other)?;
        let shell = XdgShell::bind(globals, qh).map_err(io::Error::other)?;
        let shm = Shm::bind(globals, qh).map_err(io::Error::other)?;
        let window = shell.create_window(
            compositor.create_surface(qh),
            WindowDecorations::RequestServer,
            qh,
        );
        window.set_title("KVM benchmark — color target");
        window.set_app_id("waykvmviewer.benchmark");
        window.set_min_size(Some((160, 90)));
        if fullscreen {
            window.set_fullscreen(None);
        }
        let viewporter: wp_viewporter::WpViewporter =
            globals.bind(qh, 1..=1, ()).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("Target requires wp_viewporter: {error}"),
                )
            })?;
        let viewport = viewporter.get_viewport(window.wl_surface(), qh, ());
        viewporter.destroy();
        let color_window = ColorWindow::new(window, viewport, &shm)?;
        Ok(Self {
            registry: RegistryState::new(globals),
            outputs: OutputState::new(globals, qh),
            shm,
            color_window,
        })
    }
}

impl WindowHandler for WaylandState {
    fn request_close(&mut self, _: &Connection, _: &QueueHandle<Self>, window: &Window) {
        self.color_window.request_close(window);
    }

    fn configure(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _: u32,
    ) {
        self.color_window.configure(window, configure);
    }
}

impl CompositorHandler for WaylandState {
    // The tiny buffer is stretched to logical window dimensions by wp_viewporter;
    // keeping buffer scale 1 also handles HiDPI without allocating larger images.
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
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

impl OutputHandler for WaylandState {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.outputs
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl ShmHandler for WaylandState {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for WaylandState {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry
    }
    registry_handlers![OutputState];
}

delegate_registry!(WaylandState);
delegate_dispatch2!(WaylandState);
delegate_noop!(WaylandState: ignore wp_viewporter::WpViewporter);
delegate_noop!(WaylandState: ignore wp_viewport::WpViewport);
