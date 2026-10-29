//! Synchronized, input-transparent text panels above the content surface.

use super::{
    Ui,
    buffers::SurfaceBuffers,
    text::{PADDING, TextBlock, TextRenderer},
};
use smithay_client_toolkit::{
    compositor::{CompositorState, Region},
    shm::{Shm, slot::Buffer},
    subcompositor::SubcompositorState,
};
use std::io;
use wayland_client::{
    Proxy, QueueHandle,
    protocol::{wl_shm, wl_subsurface, wl_surface},
};

const MARGIN: u32 = 12;

#[derive(Clone, Copy)]
pub(super) enum Placement {
    Center,
    Bottom,
    Fill,
}

pub(super) struct TextPanel {
    buffers: SurfaceBuffers,
    text: Option<TextBlock>,
    placement: Placement,
    subsurface: wl_subsurface::WlSubsurface,
    surface: wl_surface::WlSurface,
}

impl TextPanel {
    pub(super) fn new(
        parent: &wl_surface::WlSurface,
        compositor: &CompositorState,
        subcompositor: &SubcompositorState,
        qh: &QueueHandle<Ui>,
        placement: Placement,
    ) -> io::Result<Self> {
        let (subsurface, surface) = subcompositor.create_subsurface(parent.clone(), qh);
        subsurface.set_sync();
        subsurface.place_above(parent);
        let region = Region::new(compositor).map_err(io::Error::other)?;
        surface.set_input_region(Some(region.wl_region()));
        Ok(Self {
            buffers: SurfaceBuffers::new(wl_shm::Format::Argb8888),
            text: None,
            placement,
            subsurface,
            surface,
        })
    }

    pub(super) fn set_text(&mut self, text: Option<TextBlock>) {
        self.text = text;
    }

    pub(super) fn surface(&self) -> &wl_surface::WlSurface {
        &self.surface
    }

    /// Both panels must have the same parent surface.
    pub(super) fn place_above(&self, other: &Self) {
        self.subsurface.place_above(&other.surface);
    }

    /// Prepare without attaching: any busy panel defers the entire root commit.
    pub(super) fn prepare(
        &mut self,
        shm: &Shm,
        renderer: &mut TextRenderer,
        window_size: (u32, u32),
        scale: i32,
    ) -> io::Result<Option<PreparedPanel<'_>>> {
        let Some(text) = &mut self.text else {
            return Ok(Some(PreparedPanel {
                surface: &self.surface,
                update: PanelUpdate::Hide,
            }));
        };
        let width = renderer.width(text, scale).saturating_add(2 * PADDING);
        let layout = PanelLayout::new(window_size, (width, text.height()), self.placement);
        let buffer = self
            .buffers
            .prepare(shm, layout.size, scale, |pixels, size| {
                renderer.paint(text, pixels, size, scale);
            })?;
        Ok(buffer.map(|buffer| PreparedPanel {
            surface: &self.surface,
            update: PanelUpdate::Show {
                buffer,
                subsurface: &self.subsurface,
                layout,
                scale,
            },
        }))
    }
}

impl Drop for TextPanel {
    fn drop(&mut self) {
        self.subsurface.destroy();
        self.surface.destroy();
    }
}

pub(super) struct PreparedPanel<'a> {
    surface: &'a wl_surface::WlSurface,
    update: PanelUpdate<'a>,
}

enum PanelUpdate<'a> {
    Show {
        buffer: &'a Buffer,
        subsurface: &'a wl_subsurface::WlSubsurface,
        layout: PanelLayout,
        scale: i32,
    },
    Hide,
}

impl PreparedPanel<'_> {
    /// Commit the synchronized child; the caller commits its parent afterward.
    pub(super) fn attach(self) -> io::Result<()> {
        match self.update {
            PanelUpdate::Hide => self.surface.attach(None, 0, 0),
            PanelUpdate::Show {
                buffer,
                subsurface,
                layout,
                scale,
            } => {
                if self.surface.version() >= 3 {
                    self.surface.set_buffer_scale(scale);
                }
                subsurface.set_position(
                    i32::try_from(layout.position.0).map_err(io::Error::other)?,
                    i32::try_from(layout.position.1).map_err(io::Error::other)?,
                );
                buffer.attach_to(self.surface).map_err(io::Error::other)?;
                self.surface.damage(0, 0, i32::MAX, i32::MAX);
            }
        }
        self.surface.commit();
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq)]
struct PanelLayout {
    size: (u32, u32),
    position: (u32, u32),
}

impl PanelLayout {
    fn new(window: (u32, u32), wanted: (u32, u32), placement: Placement) -> Self {
        let window = (window.0.max(1), window.1.max(1));
        let margins = (
            MARGIN.min((window.0 - 1) / 2),
            MARGIN.min((window.1 - 1) / 2),
        );
        let size = match placement {
            Placement::Fill => window,
            _ => (
                wanted.0.clamp(1, window.0 - 2 * margins.0),
                wanted.1.clamp(1, window.1 - 2 * margins.1),
            ),
        };
        Self {
            size,
            position: (
                (window.0 - size.0) / 2,
                match placement {
                    Placement::Center | Placement::Fill => (window.1 - size.1) / 2,
                    Placement::Bottom => window.1 - size.1 - margins.1,
                },
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PanelLayout, Placement};

    #[test]
    fn fill_covers_the_content_without_margins_at_every_window_size() {
        for window in [(960, 540), (1920, 1080), (160, 90), (1, 1)] {
            assert_eq!(
                PanelLayout::new(window, (80, 40), Placement::Fill),
                PanelLayout {
                    size: window,
                    position: (0, 0)
                }
            );
        }
    }

    #[test]
    fn panel_is_centered_near_the_bottom_and_stays_inside_small_windows() {
        assert_eq!(
            PanelLayout::new((960, 540), (880, 88), Placement::Bottom),
            PanelLayout {
                size: (880, 88),
                position: (40, 440)
            }
        );
        for (window, placement) in [(160, 90), (1, 1), (23, 23)]
            .into_iter()
            .flat_map(|window| {
                [Placement::Center, Placement::Bottom].map(|placement| (window, placement))
            })
        {
            let layout = PanelLayout::new(window, (880, 88), placement);
            assert!(layout.size.0 > 0 && layout.size.1 > 0);
            assert!(layout.position.0 + layout.size.0 <= window.0);
            assert!(layout.position.1 + layout.size.1 <= window.1);
            assert!(
                layout
                    .position
                    .0
                    .abs_diff(window.0 - layout.position.0 - layout.size.0)
                    <= 1
            );
        }
        assert_eq!(
            PanelLayout::new((960, 540), (240, 136), Placement::Center).position,
            (360, 202)
        );
    }
}
