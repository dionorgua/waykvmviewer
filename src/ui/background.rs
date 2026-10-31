//! A retained solid pixel stretched to the logical window size.

use super::{Ui, buffers::SurfaceBuffer};
use smithay_client_toolkit::{
    reexports::protocols::wp::viewporter::client::{wp_viewport, wp_viewporter},
    shm::Shm,
};
use std::io;
use wayland_client::{
    Proxy, QueueHandle, delegate_noop,
    globals::GlobalList,
    protocol::{wl_shm, wl_surface},
};

pub(super) struct Background {
    pixel: SurfaceBuffer,
    viewport: wp_viewport::WpViewport,
    size: Option<(u32, u32)>,
}

impl Background {
    pub(super) fn new(
        globals: &GlobalList,
        qh: &QueueHandle<Ui>,
        shm: &Shm,
        surface: &wl_surface::WlSurface,
    ) -> io::Result<Self> {
        let viewporter: wp_viewporter::WpViewporter =
            globals.bind(qh, 1..=1, ()).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    format!("Window background requires wp_viewporter: {error}"),
                )
            })?;
        let viewport = viewporter.get_viewport(surface, qh, ());
        viewporter.destroy();
        let mut pixel = SurfaceBuffer::new(shm, (1, 1), 1, wl_shm::Format::Xrgb8888)?;
        pixel.paint(|pixels, _| pixels.fill(0x0020_2a35_u32.to_ne_bytes()))?;
        Ok(Self {
            pixel,
            viewport,
            size: None,
        })
    }

    pub(super) fn apply(
        &mut self,
        surface: &wl_surface::WlSurface,
        size: (u32, u32),
    ) -> io::Result<()> {
        if self.size == Some(size) {
            return Ok(());
        }
        let width = i32::try_from(size.0).map_err(io::Error::other)?;
        let height = i32::try_from(size.1).map_err(io::Error::other)?;
        if width <= 0 || height <= 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Empty window background",
            ));
        }
        if self.size.is_none() {
            // The 1x1 buffer stays at scale 1 even on HiDPI outputs.
            if surface.version() >= 3 {
                surface.set_buffer_scale(1);
            }
            self.pixel.attach(surface)?;
        }
        self.viewport.set_destination(width, height);
        surface.damage(0, 0, width, height);
        self.size = Some(size);
        Ok(())
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        self.viewport.destroy();
    }
}

delegate_noop!(Ui: ignore wp_viewporter::WpViewporter);
delegate_noop!(Ui: ignore wp_viewport::WpViewport);
