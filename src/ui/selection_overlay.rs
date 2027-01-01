//! Accent-colored region selection dimming, border, and active handle overlay.

use super::{
    buffers::SurfaceBuffer,
    solid_overlay::{OverlayHost, SolidOverlay},
};
use crate::{
    application::ui_status::{RegionSelectionStatus, SelectionFocus, SelectionHandle},
    video_geometry::NormalizedRect,
};
use smithay_client_toolkit::{compositor::Region, shm::Shm};
use std::io;
use wayland_client::protocol::{wl_shm, wl_subsurface, wl_surface};
use wayland_video::Rectangle;

const DIM_COLOR: u32 = 0x6600_0000;
const ACTIVE_HANDLE_COLOR: u32 = 0xffffb020;
const HANDLE_SIZE: i32 = 10;
const EDGE_HANDLE_THICKNESS: i32 = 4;
const EDGE_HANDLE_LENGTH: i32 = 24;
const MAX_DIM_BUFFERS: usize = 2;

pub(super) struct SelectionOverlay {
    dim: SelectionDim,
    border: SolidOverlay,
    handle: SolidOverlay,
}

impl SelectionOverlay {
    pub(super) fn new(host: OverlayHost<'_>) -> io::Result<Self> {
        Ok(Self {
            dim: SelectionDim::new(host)?,
            border: SolidOverlay::new(host, 4, 0)?,
            handle: SolidOverlay::new(host, 1, ACTIVE_HANDLE_COLOR)?,
        })
    }

    pub(super) fn place_above_surface(&self, sibling: &wl_surface::WlSurface) {
        self.dim.place_above_surface(sibling);
        self.border.place_above_surface(self.dim.top_surface());
        self.handle.place_above_surface(self.border.top_surface());
    }

    pub(super) fn top_surface(&self) -> &wl_surface::WlSurface {
        self.handle.top_surface()
    }

    pub(super) fn update(
        &mut self,
        selection: Option<RegionSelectionStatus>,
        video: Option<Rectangle>,
    ) -> io::Result<bool> {
        if let Some(selection) = selection {
            let move_focus =
                selection.pointer_handle.is_none() && selection.focus == Some(SelectionFocus::Move);
            let color = if move_focus {
                ACTIVE_HANDLE_COLOR
            } else {
                selection.accent
            };
            self.border.set_color(0xff00_0000 | (color & 0x00ff_ffff));
        }
        let selection_rect = selection.zip(video).and_then(|(selection, video)| {
            selection.rect.and_then(|rect| {
                selection_rect(video, rect).map(|bounds| (selection, video, bounds))
            })
        });
        let border = selection_rect.map_or([None; 4], |(_, _video, (left, top, width, height))| {
            border_rectangles(left, top, width, height)
        });
        let handle = selection_rect.and_then(|(selection, _video, bounds)| {
            let pointer = selection.pointer_handle;
            let keyboard = match selection.focus {
                Some(SelectionFocus::TopLeft) => Some(SelectionHandle::TopLeft),
                Some(SelectionFocus::BottomRight) => Some(SelectionHandle::BottomRight),
                Some(SelectionFocus::Move) | None => None,
            };
            pointer
                .or(keyboard)
                .and_then(|handle| handle_rect(bounds, handle))
        });
        let mut changed = self
            .dim
            .update(selection_rect.map(|(_, video, bounds)| (video, bounds)))?;
        changed |= self.border.update(&border)?;
        changed |= self.handle.update(&[handle])?;
        Ok(changed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DimKey {
    video: (i32, i32, i32, i32),
    hole: (i32, i32, i32, i32),
}

struct DimBuffer {
    size: (u32, u32),
    buffer: SurfaceBuffer,
}

/// Single-surface translucent dim layer. Separate adjacent translucent
/// subsurfaces can overlap by a physical pixel under fractional scaling,
/// producing a dark seam; one ARGB buffer with a transparent selection hole
/// avoids that.
struct SelectionDim {
    shm: wl_shm::WlShm,
    surface: wl_surface::WlSurface,
    subsurface: wl_subsurface::WlSubsurface,
    buffers: Vec<DimBuffer>,
    applied: Option<DimKey>,
    visible: bool,
}

impl SelectionDim {
    fn new(host: OverlayHost<'_>) -> io::Result<Self> {
        let region = Region::new(host.compositor).map_err(io::Error::other)?;
        let (subsurface, surface) = host
            .subcompositor
            .create_subsurface(host.parent.clone(), host.qh);
        subsurface.set_sync();
        surface.set_input_region(Some(region.wl_region()));
        Ok(Self {
            shm: host.shm.wl_shm().clone(),
            surface,
            subsurface,
            buffers: Vec::new(),
            applied: None,
            visible: false,
        })
    }

    fn place_above_surface(&self, sibling: &wl_surface::WlSurface) {
        self.subsurface.place_above(sibling);
    }

    fn top_surface(&self) -> &wl_surface::WlSurface {
        &self.surface
    }

    fn hide(&mut self) -> bool {
        if !self.visible && self.applied.is_none() {
            return false;
        }
        self.surface.attach(None, 0, 0);
        self.surface.commit();
        self.visible = false;
        self.applied = None;
        true
    }

    fn update(&mut self, desired: Option<(Rectangle, (i32, i32, i32, i32))>) -> io::Result<bool> {
        let Some((video, (left, top, width, height))) = desired else {
            return Ok(self.hide());
        };
        let (vx, vy, vw, vh) = video.bounds();
        if vw <= 0 || vh <= 0 {
            return Ok(self.hide());
        }
        let hole = (left - vx, top - vy, width, height);
        let key = DimKey {
            video: (vx, vy, vw, vh),
            hole,
        };
        if self.visible && self.applied == Some(key) {
            return Ok(false);
        }
        let size = (vw as u32, vh as u32);
        self.buffers
            .retain(|entry| entry.size == size || !entry.buffer.released());
        let index = if let Some(index) = self
            .buffers
            .iter()
            .position(|entry| entry.size == size && entry.buffer.released())
        {
            index
        } else {
            if self
                .buffers
                .iter()
                .filter(|entry| entry.size == size)
                .count()
                >= MAX_DIM_BUFFERS
            {
                return Ok(false);
            }
            let shm = Shm::from(self.shm.clone());
            let buffer = SurfaceBuffer::new(&shm, size, 1, wl_shm::Format::Argb8888)?;
            self.buffers.push(DimBuffer { size, buffer });
            self.buffers.len() - 1
        };
        let buffer = &mut self.buffers[index].buffer;
        buffer.paint(|pixels, _| paint_dim(pixels, (vw, vh), hole))?;
        buffer.attach(&self.surface)?;
        self.subsurface.set_position(vx, vy);
        self.surface.damage(0, 0, vw, vh);
        self.surface.commit();
        self.applied = Some(key);
        self.visible = true;
        Ok(true)
    }
}

impl Drop for SelectionDim {
    fn drop(&mut self) {
        self.subsurface.destroy();
        self.surface.destroy();
    }
}

fn paint_dim(pixels: &mut [[u8; 4]], size: (i32, i32), hole: (i32, i32, i32, i32)) {
    let (width, height) = size;
    let dim = DIM_COLOR.to_ne_bytes();
    pixels.fill(dim);
    let (hole_left, hole_top, hole_width, hole_height) = hole;
    let left = hole_left.clamp(0, width);
    let right = (hole_left + hole_width).clamp(0, width);
    let top = hole_top.clamp(0, height);
    let bottom = (hole_top + hole_height).clamp(0, height);
    if left >= right || top >= bottom {
        return;
    }
    let clear = [0; 4];
    for row in top..bottom {
        let start = (row * width + left) as usize;
        let end = (row * width + right) as usize;
        pixels[start..end].fill(clear);
    }
}

fn handle_rect(
    (left, top, width, height): (i32, i32, i32, i32),
    handle: SelectionHandle,
) -> Option<Rectangle> {
    let size = HANDLE_SIZE.min(width).min(height).max(1);
    let thickness = EDGE_HANDLE_THICKNESS.min(width).min(height).max(1);
    let horizontal = EDGE_HANDLE_LENGTH.min(width).max(1);
    let vertical = EDGE_HANDLE_LENGTH.min(height).max(1);
    match handle {
        SelectionHandle::TopLeft => opt_rect(left, top, size, size),
        SelectionHandle::Top => {
            opt_rect(left + (width - horizontal) / 2, top, horizontal, thickness)
        }
        SelectionHandle::TopRight => opt_rect(left + width - size, top, size, size),
        SelectionHandle::Right => opt_rect(
            left + width - thickness,
            top + (height - vertical) / 2,
            thickness,
            vertical,
        ),
        SelectionHandle::BottomRight => {
            opt_rect(left + width - size, top + height - size, size, size)
        }
        SelectionHandle::Bottom => opt_rect(
            left + (width - horizontal) / 2,
            top + height - thickness,
            horizontal,
            thickness,
        ),
        SelectionHandle::BottomLeft => opt_rect(left, top + height - size, size, size),
        SelectionHandle::Left => opt_rect(left, top + (height - vertical) / 2, thickness, vertical),
    }
}

fn opt_rect(x: i32, y: i32, width: i32, height: i32) -> Option<Rectangle> {
    (width > 0 && height > 0)
        .then(|| Rectangle::new(x, y, width, height).ok())
        .flatten()
}

fn selection_rect(video: Rectangle, selection: NormalizedRect) -> Option<(i32, i32, i32, i32)> {
    let (vx, vy, vw, vh) = video.bounds();
    let (nx, ny, nw, nh) = selection.bounds();
    let left = vx + (nx.clamp(0.0, 1.0) * f64::from(vw)).floor() as i32;
    let top = vy + (ny.clamp(0.0, 1.0) * f64::from(vh)).floor() as i32;
    let right = vx + ((nx + nw).clamp(0.0, 1.0) * f64::from(vw)).ceil() as i32;
    let bottom = vy + ((ny + nh).clamp(0.0, 1.0) * f64::from(vh)).ceil() as i32;
    let left = left.clamp(vx, vx + vw);
    let right = right.clamp(vx, vx + vw);
    let top = top.clamp(vy, vy + vh);
    let bottom = bottom.clamp(vy, vy + vh);
    (right > left && bottom > top).then_some((left, top, right - left, bottom - top))
}

fn border_rectangles(left: i32, top: i32, width: i32, height: i32) -> [Option<Rectangle>; 4] {
    let right = left + width;
    let bottom = top + height;
    let thickness = 2.min(width).min(height).max(1);
    [
        opt_rect(left, top, width, thickness),
        opt_rect(left, bottom - thickness, width, thickness),
        opt_rect(left, top, thickness, height),
        opt_rect(right - thickness, top, thickness, height),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_corner_handle_tracks_top_left_or_bottom_right() {
        let video = Rectangle::new(10, 20, 800, 600).unwrap();
        let selection = NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap();
        let bounds = selection_rect(video, selection).unwrap();
        assert_eq!(
            handle_rect(bounds, SelectionHandle::TopLeft)
                .unwrap()
                .bounds(),
            (210, 170, 10, 10)
        );
        assert_eq!(
            handle_rect(bounds, SelectionHandle::BottomRight)
                .unwrap()
                .bounds(),
            (600, 460, 10, 10)
        );
        assert_eq!(
            handle_rect(bounds, SelectionHandle::Top).unwrap().bounds(),
            (398, 170, 24, 4)
        );
        assert_eq!(
            handle_rect(bounds, SelectionHandle::Right)
                .unwrap()
                .bounds(),
            (606, 308, 4, 24)
        );
    }

    #[test]
    fn border_rectangles_outline_the_selection() {
        let video = Rectangle::new(10, 20, 800, 600).unwrap();
        let selection = NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap();
        let (left, top, width, height) = selection_rect(video, selection).unwrap();
        let border = border_rectangles(left, top, width, height);
        assert_eq!(
            border.map(|rect| rect.unwrap().bounds()),
            [
                (210, 170, 400, 2),
                (210, 468, 400, 2),
                (210, 170, 2, 300),
                (608, 170, 2, 300)
            ]
        );
    }

    #[test]
    fn dim_buffer_cuts_a_transparent_hole_without_seams() {
        let mut pixels = vec![[0u8; 4]; 10 * 10];
        paint_dim(&mut pixels, (10, 10), (2, 3, 4, 2));
        let dim = DIM_COLOR.to_ne_bytes();
        assert_eq!(pixels[0], dim);
        assert_eq!(pixels[3 * 10 + 2], [0; 4]);
        assert_eq!(pixels[3 * 10 + 5], [0; 4]);
        assert_eq!(pixels[4 * 10 + 5], [0; 4]);
        assert_eq!(pixels[5 * 10 + 2], dim);
        assert_eq!(pixels[3 * 10 + 1], dim);
    }
}
