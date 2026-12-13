//! Synchronized, input-transparent text panels above the content surface.

use super::{
    Ui,
    buffers::SurfaceBuffer,
    render::{self, Key, Panel, Request},
    text::TextContent,
};
use smithay_client_toolkit::{
    compositor::{CompositorState, Region},
    subcompositor::SubcompositorState,
};
use std::io;
use wayland_client::{
    Proxy, QueueHandle,
    protocol::{wl_subsurface, wl_surface},
};

const MARGIN: u32 = 12;

#[derive(Clone, Copy)]
pub(super) enum Placement {
    Center,
    Bottom,
    Fill,
}

pub(super) struct TextPanel {
    id: Panel,
    text: Option<TextContent>,
    placement: Placement,
    subsurface: wl_subsurface::WlSubsurface,
    surface: wl_surface::WlSurface,
    // These buffers are read-only until the compositor releases them.
    in_use: Vec<SurfaceBuffer>,
    visibility: u64,
    requested: Option<Key>,
    dirty: bool,
    shown: bool,
}

impl TextPanel {
    pub(super) fn new(
        parent: &wl_surface::WlSurface,
        compositor: &CompositorState,
        subcompositor: &SubcompositorState,
        qh: &QueueHandle<Ui>,
        placement: Placement,
        id: Panel,
    ) -> io::Result<Self> {
        let (subsurface, surface) = subcompositor.create_subsurface(parent.clone(), qh);
        subsurface.set_sync();
        subsurface.place_above(parent);
        let region = Region::new(compositor).map_err(io::Error::other)?;
        surface.set_input_region(Some(region.wl_region()));
        Ok(Self {
            id,
            text: None,
            placement,
            subsurface,
            surface,
            in_use: Vec::with_capacity(2),
            visibility: 0,
            requested: None,
            dirty: true,
            shown: false,
        })
    }

    pub(super) fn set_text(&mut self, text: Option<TextContent>) {
        if self.text == text {
            return;
        }
        if self.text.is_some() != text.is_some() {
            // Internal epoch: late frames from a previous showing cannot remap
            // a panel that has since been hidden and shown again.
            self.visibility = self
                .visibility
                .checked_add(1)
                .expect("Panel visibility epoch exhausted");
        }
        self.text = text;
        self.dirty = true;
    }

    pub(super) fn surface(&self) -> &wl_surface::WlSurface {
        &self.surface
    }

    pub(super) fn place_above(&self, other: &Self) {
        self.place_above_surface(&other.surface);
    }

    pub(super) fn place_above_surface(&self, surface: &wl_surface::WlSurface) {
        self.subsurface.place_above(surface);
    }

    /// Only transfer ownership, attach completed buffers and commit. No shaping,
    /// pixel writes, or waiting for the worker/compositor occurs on this thread.
    pub(super) fn update(
        &mut self,
        renderer: &render::Worker,
        window: (u32, u32),
        scale: i32,
    ) -> io::Result<bool> {
        let mut index = 0;
        while index < self.in_use.len() {
            if self.in_use[index].released() {
                renderer.recycle(self.id, self.in_use.swap_remove(index));
            } else {
                index += 1;
            }
        }
        let key = Key {
            window,
            scale,
            visibility: self.visibility,
        };
        if self.dirty || self.requested != Some(key) {
            renderer.request(
                self.id,
                self.text.as_ref().map(|content| Request {
                    key,
                    content: content.clone(),
                    placement: self.placement,
                }),
            );
            self.requested = Some(key);
            self.dirty = false;
        }
        if self.text.is_none() {
            if !self.shown {
                return Ok(false);
            }
            self.surface.attach(None, 0, 0);
            self.surface.commit();
            if matches!(self.id, Panel::Menu) {
                log::debug!("Menu panel hidden");
            }
            self.shown = false;
            return Ok(true);
        }
        let Some(ready) = renderer.take_ready(self.id) else {
            return Ok(false);
        };
        if ready.key != key {
            renderer.recycle(self.id, ready.buffer);
            return Ok(false);
        }
        if self.surface.version() >= 3 {
            self.surface.set_buffer_scale(scale);
        }
        self.subsurface.set_position(
            i32::try_from(ready.layout.position.0).map_err(io::Error::other)?,
            i32::try_from(ready.layout.position.1).map_err(io::Error::other)?,
        );
        ready.buffer.attach(&self.surface)?;
        self.surface.damage(
            0,
            0,
            i32::try_from(ready.layout.size.0).map_err(io::Error::other)?,
            i32::try_from(ready.layout.size.1).map_err(io::Error::other)?,
        );
        self.surface.commit();
        self.in_use.push(ready.buffer);
        if matches!(self.id, Panel::Menu) {
            log::debug!(
                "Menu panel attached: size {:?} position {:?}",
                ready.layout.size,
                ready.layout.position
            );
        }
        self.shown = true;
        Ok(true)
    }
}

impl Drop for TextPanel {
    fn drop(&mut self) {
        self.subsurface.destroy();
        self.surface.destroy();
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct PanelLayout {
    pub(super) size: (u32, u32),
    pub(super) position: (u32, u32),
}

impl PanelLayout {
    pub(super) fn new(window: (u32, u32), wanted: (u32, u32), placement: Placement) -> Self {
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
