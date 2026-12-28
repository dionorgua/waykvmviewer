//! Input-transparent solid-color subsurfaces sized with viewport rectangles.

use super::buffers::SurfaceBuffer;
use smithay_client_toolkit::{
    compositor::{CompositorState, Region},
    reexports::protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter},
    shm::Shm,
    subcompositor::SubcompositorState,
};
use std::{io, mem};
use wayland_client::{
    QueueHandle,
    globals::GlobalList,
    protocol::{wl_shm, wl_subsurface, wl_surface},
};
use wayland_video::Rectangle;

#[derive(Clone, Copy)]
pub(super) struct OverlayHost<'a> {
    pub(super) globals: &'a GlobalList,
    pub(super) qh: &'a QueueHandle<super::Ui>,
    pub(super) shm: &'a Shm,
    pub(super) parent: &'a wl_surface::WlSurface,
    pub(super) compositor: &'a CompositorState,
    pub(super) subcompositor: &'a SubcompositorState,
}

struct Part {
    buffer: SurfaceBuffer,
    viewport: WpViewport,
    subsurface: wl_subsurface::WlSubsurface,
    surface: wl_surface::WlSurface,
    bounds: Option<Rectangle>,
    color: u32,
}

pub(super) struct SolidOverlay {
    shm: wl_shm::WlShm,
    color: u32,
    parts: Vec<Part>,
    retired: Vec<SurfaceBuffer>,
}

fn create_buffer(shm: &wl_shm::WlShm, color: u32) -> io::Result<SurfaceBuffer> {
    let shm = Shm::from(shm.clone());
    let mut buffer = SurfaceBuffer::new(&shm, (1, 1), 1, wl_shm::Format::Argb8888)?;
    let bytes = color.to_ne_bytes();
    buffer.paint(|pixels_out, _| pixels_out.fill(bytes))?;
    Ok(buffer)
}

impl SolidOverlay {
    pub(super) fn new(host: OverlayHost<'_>, count: usize, color: u32) -> io::Result<Self> {
        let viewporter: wp_viewporter::WpViewporter = host
            .globals
            .bind(host.qh, 1..=1, ())
            .map_err(io::Error::other)?;
        let region = Region::new(host.compositor).map_err(io::Error::other)?;
        let result = (|| {
            let mut parts = Vec::with_capacity(count);
            for _ in 0..count {
                let buffer = create_buffer(host.shm.wl_shm(), color)?;
                let (subsurface, surface) = host
                    .subcompositor
                    .create_subsurface(host.parent.clone(), host.qh);
                subsurface.set_sync();
                surface.set_input_region(Some(region.wl_region()));
                let viewport = viewporter.get_viewport(&surface, host.qh, ());
                parts.push(Part {
                    buffer,
                    viewport,
                    subsurface,
                    surface,
                    bounds: None,
                    color,
                });
            }
            Ok(Self {
                shm: host.shm.wl_shm().clone(),
                color,
                parts,
                retired: Vec::new(),
            })
        })();
        viewporter.destroy();
        result
    }

    pub(super) fn place_above_surface(&self, sibling: &wl_surface::WlSurface) {
        let mut below = sibling;
        for part in &self.parts {
            part.subsurface.place_above(below);
            below = &part.surface;
        }
    }

    pub(super) fn top_surface(&self) -> &wl_surface::WlSurface {
        &self
            .parts
            .last()
            .expect("Solid overlay always has at least one part")
            .surface
    }

    pub(super) fn set_color(&mut self, color: u32) {
        self.color = color;
    }

    pub(super) fn update(&mut self, bounds: &[Option<Rectangle>]) -> io::Result<bool> {
        if bounds.len() != self.parts.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Solid overlay part count mismatch",
            ));
        }
        self.retired.retain(|buffer| !buffer.released());
        let mut changed = false;
        for (part, target) in self.parts.iter_mut().zip(bounds) {
            let color_changed = part.color != self.color;
            if color_changed {
                let replacement = create_buffer(&self.shm, self.color)?;
                let old = mem::replace(&mut part.buffer, replacement);
                part.color = self.color;
                self.retired.push(old);
            }
            match (*target, part.bounds) {
                (None, Some(_)) => {
                    part.surface.attach(None, 0, 0);
                    part.surface.commit();
                    part.bounds = None;
                    changed = true;
                }
                (None, None) => {}
                (Some(target), current) => {
                    if current == Some(target) && !color_changed {
                        continue;
                    }
                    if (current.is_none() || color_changed) && !part.buffer.released() {
                        continue;
                    }
                    if current.is_none() || color_changed {
                        part.buffer.attach(&part.surface)?;
                    }
                    let (x, y, width, height) = target.bounds();
                    part.subsurface.set_position(x, y);
                    part.viewport.set_destination(width, height);
                    part.surface.damage(0, 0, width, height);
                    part.surface.commit();
                    part.bounds = Some(target);
                    changed = true;
                }
            }
        }
        Ok(changed)
    }
}

impl Drop for Part {
    fn drop(&mut self) {
        self.viewport.destroy();
        self.subsurface.destroy();
        self.surface.destroy();
    }
}
