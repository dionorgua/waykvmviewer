//! A private event queue prevents application callbacks from obtaining and
//! explicitly destroying the surface borrowed by GStreamer.

use smithay_client_toolkit::shm::{
    Shm,
    slot::{Buffer, SlotPool},
};
use std::io;
use wayland_client::{
    Connection, EventQueue, Proxy, delegate_noop,
    globals::GlobalList,
    protocol::{wl_compositor, wl_region, wl_shm, wl_subcompositor, wl_subsurface, wl_surface},
};

pub(crate) struct TargetEvents;
delegate_noop!(TargetEvents: ignore wl_compositor::WlCompositor);
delegate_noop!(TargetEvents: ignore wl_subcompositor::WlSubcompositor);
delegate_noop!(TargetEvents: ignore wl_shm::WlShm);
delegate_noop!(TargetEvents: ignore wl_region::WlRegion);
delegate_noop!(TargetEvents: ignore wl_subsurface::WlSubsurface);
delegate_noop!(TargetEvents: ignore wl_surface::WlSurface);

pub(crate) struct Target {
    pub(crate) surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    // Retain the transparent host buffer and its mapping for the host's lifetime.
    buffer: Buffer,
    _pool: SlotPool,
    pub(crate) connection: Connection,
}

impl Target {
    pub(crate) fn new(
        connection: &Connection,
        globals: &GlobalList,
        parent: &wl_surface::WlSurface,
    ) -> io::Result<(Self, EventQueue<TargetEvents>)> {
        let backend = connection.backend();
        if !parent.is_alive()
            || !globals.registry().is_alive()
            || parent.backend().upgrade().as_ref() != Some(&backend)
            || globals.registry().backend().upgrade().as_ref() != Some(&backend)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Video parent and registry must be live objects on the supplied Wayland connection",
            ));
        }

        let events = connection.new_event_queue();
        let qh = events.handle();
        let compositor: wl_compositor::WlCompositor =
            globals.bind(&qh, 3..=6, ()).map_err(io::Error::other)?;
        let subcompositor: wl_subcompositor::WlSubcompositor =
            globals.bind(&qh, 1..=1, ()).map_err(io::Error::other)?;
        let shm: wl_shm::WlShm = globals.bind(&qh, 1..=1, ()).map_err(io::Error::other)?;
        let mut pool = SlotPool::new(4, &Shm::from(shm)).map_err(io::Error::other)?;
        let (buffer, canvas) = pool
            .create_buffer(1, 1, 4, wl_shm::Format::Argb8888)
            .map_err(io::Error::other)?;
        canvas.fill(0);

        let surface = compositor.create_surface(&qh, ());
        let subsurface = subcompositor.get_subsurface(&surface, parent, &qh, ());
        // The video subtree updates independently of root-window/UI redraws.
        subsurface.set_desync();
        subsurface.place_above(parent);
        subcompositor.destroy();
        let target = Self {
            surface,
            subsurface,
            buffer,
            _pool: pool,
            connection: connection.clone(),
        };
        let region = compositor.create_region(&qh, ());
        target.surface.set_input_region(Some(&region));
        region.destroy();
        // A mapped host is required for visible descendants. Its transparent
        // 1x1 buffer does not clip the larger GStreamer-owned child surfaces.
        target
            .buffer
            .attach_to(&target.surface)
            .map_err(io::Error::other)?;
        target.surface.commit();
        Ok((target, events))
    }

    pub(crate) fn place_below(&self, sibling: &wl_surface::WlSurface) -> io::Result<()> {
        if !sibling.is_alive()
            || sibling.backend().upgrade().as_ref() != Some(&self.connection.backend())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Video sibling must be a live surface on the same Wayland connection",
            ));
        }
        self.subsurface.place_below(sibling);
        Ok(())
    }
}

impl Drop for Target {
    fn drop(&mut self) {
        self.subsurface.destroy();
        self.surface.destroy();
    }
}
