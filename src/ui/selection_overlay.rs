//! Accent-colored region selection dimming and border overlay.

use super::solid_overlay::{OverlayHost, SolidOverlay};
use crate::{application::ui_status::RegionSelectionStatus, video_geometry::NormalizedRect};
use std::io;
use wayland_client::protocol::wl_surface;
use wayland_video::Rectangle;

const DIM_COLOR: u32 = 0x6600_0000;

pub(super) struct SelectionOverlay {
    dim: SolidOverlay,
    border: SolidOverlay,
}

impl SelectionOverlay {
    pub(super) fn new(host: OverlayHost<'_>) -> io::Result<Self> {
        Ok(Self {
            dim: SolidOverlay::new(host, 4, DIM_COLOR)?,
            border: SolidOverlay::new(host, 4, 0)?,
        })
    }

    pub(super) fn place_above_surface(&self, sibling: &wl_surface::WlSurface) {
        self.dim.place_above_surface(sibling);
        self.border.place_above_surface(self.dim.top_surface());
    }

    pub(super) fn top_surface(&self) -> &wl_surface::WlSurface {
        self.border.top_surface()
    }

    pub(super) fn update(
        &mut self,
        selection: Option<RegionSelectionStatus>,
        video: Option<Rectangle>,
    ) -> io::Result<bool> {
        if let Some(selection) = selection {
            self.border
                .set_color(0xff00_0000 | (selection.accent & 0x00ff_ffff));
        }
        let (dim, border) = selection
            .zip(video)
            .and_then(|(selection, video)| selection.rect.map(|rect| (rect, video)))
            .map_or(([None; 4], [None; 4]), |(rect, video)| {
                rectangles(video, rect)
            });
        let mut changed = self.dim.update(&dim)?;
        changed |= self.border.update(&border)?;
        Ok(changed)
    }
}

fn opt_rect(x: i32, y: i32, width: i32, height: i32) -> Option<Rectangle> {
    (width > 0 && height > 0)
        .then(|| Rectangle::new(x, y, width, height).ok())
        .flatten()
}

fn rectangles(
    video: Rectangle,
    selection: NormalizedRect,
) -> ([Option<Rectangle>; 4], [Option<Rectangle>; 4]) {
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
    if right <= left || bottom <= top {
        return ([None; 4], [None; 4]);
    }
    let dim = [
        opt_rect(vx, vy, vw, top - vy),
        opt_rect(vx, bottom, vw, vy + vh - bottom),
        opt_rect(vx, top, left - vx, bottom - top),
        opt_rect(right, top, vx + vw - right, bottom - top),
    ];
    let thickness = 2.min(right - left).min(bottom - top).max(1);
    let border = [
        opt_rect(left, top, right - left, thickness),
        opt_rect(left, bottom - thickness, right - left, thickness),
        opt_rect(left, top, thickness, bottom - top),
        opt_rect(right - thickness, top, thickness, bottom - top),
    ];
    (dim, border)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_dims_outside_and_borders_the_rectangle() {
        let video = Rectangle::new(10, 20, 800, 600).unwrap();
        let selection = NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap();
        let (dim, border) = rectangles(video, selection);
        let expected = [
            (10, 20, 800, 150),
            (10, 470, 800, 150),
            (10, 170, 200, 300),
            (610, 170, 200, 300),
        ];
        assert_eq!(dim.map(|rect| rect.unwrap().bounds()), expected);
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
}
