//! Input-transparent active-source outline made from retained solid pixels.

use super::{Ui, buffers::SurfaceBuffer};
use crate::application::geometry::AbsMouseArea;
use smithay_client_toolkit::{
    compositor::{CompositorState, Region},
    reexports::protocols::wp::viewporter::client::wp_viewporter,
    shm::Shm,
    subcompositor::SubcompositorState,
};
use std::io;
use wayland_client::{
    QueueHandle,
    globals::GlobalList,
    protocol::{wl_shm, wl_subsurface, wl_surface},
};
use wayland_video::Rectangle;

const BORDER_COUNT: usize = 4;

pub(super) struct ScaleOverlay {
    parts: Vec<Part>,
}

struct Part {
    pixel: SurfaceBuffer,
    viewport: smithay_client_toolkit::reexports::protocols::wp::viewporter::client::wp_viewport::WpViewport,
    subsurface: wl_subsurface::WlSubsurface,
    surface: wl_surface::WlSurface,
    bounds: Option<Rectangle>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PartUpdate {
    Show(Rectangle),
    Resize(Rectangle),
    Hide,
}

/// Keep current attachment state until a transition is applied successfully.
/// A release event wakes UI dispatch, which retries a deferred Show naturally.
fn update_part(
    current: &mut Option<Rectangle>,
    next: Option<Rectangle>,
    released: bool,
    apply: impl FnOnce(PartUpdate) -> io::Result<()>,
) -> io::Result<bool> {
    if *current == next {
        return Ok(false);
    }
    let update = match (*current, next) {
        (None, Some(_)) if !released => return Ok(false),
        (None, Some(bounds)) => PartUpdate::Show(bounds),
        (Some(_), Some(bounds)) => PartUpdate::Resize(bounds),
        (Some(_), None) => PartUpdate::Hide,
        (None, None) => return Ok(false),
    };
    apply(update)?;
    *current = next;
    Ok(true)
}

impl ScaleOverlay {
    pub(super) fn new(
        globals: &GlobalList,
        qh: &QueueHandle<Ui>,
        shm: &Shm,
        parent: &wl_surface::WlSurface,
        compositor: &CompositorState,
        subcompositor: &SubcompositorState,
    ) -> io::Result<Self> {
        let viewporter: wp_viewporter::WpViewporter =
            globals.bind(qh, 1..=1, ()).map_err(io::Error::other)?;
        let region = Region::new(compositor).map_err(io::Error::other)?;
        let result = (|| {
            let mut parts = Vec::with_capacity(BORDER_COUNT);
            // Only four opaque border pixels are painted;
            // viewports resize them without copying or touching video buffers.
            for _ in 0..BORDER_COUNT {
                let mut pixel = SurfaceBuffer::new(shm, (1, 1), 1, wl_shm::Format::Argb8888)?;
                pixel.paint(|pixels, _| pixels.fill(0xff44_ddee_u32.to_ne_bytes()))?;
                let (subsurface, surface) = subcompositor.create_subsurface(parent.clone(), qh);
                subsurface.set_sync();
                surface.set_input_region(Some(region.wl_region()));
                let viewport = viewporter.get_viewport(&surface, qh, ());
                parts.push(Part {
                    pixel,
                    viewport,
                    subsurface,
                    surface,
                    bounds: None,
                });
            }
            Ok(Self { parts })
        })();
        viewporter.destroy();
        result
    }

    pub(super) fn place_above(&self, surface: &wl_surface::WlSurface) {
        let mut below = surface;
        for part in &self.parts {
            part.subsurface.place_above(below);
            below = &part.surface;
        }
    }

    pub(super) fn top_surface(&self) -> &wl_surface::WlSurface {
        // Construction always creates all four border surfaces.
        &self.parts[BORDER_COUNT - 1].surface
    }

    pub(super) fn update(&mut self, area: Option<(Rectangle, AbsMouseArea)>) -> io::Result<bool> {
        let rectangles = area.and_then(|(video, area)| rectangles(video, area));
        let mut changed = false;
        for (index, part) in self.parts.iter_mut().enumerate() {
            let bounds = rectangles.map(|rectangles| rectangles[index]);
            changed |= update_part(&mut part.bounds, bounds, part.pixel.released(), |update| {
                match update {
                    PartUpdate::Show(bounds) | PartUpdate::Resize(bounds) => {
                        // Geometry-only commits keep the current buffer. SCTK
                        // rejects attaching an already-active buffer again.
                        if matches!(update, PartUpdate::Show(_)) {
                            part.pixel.attach(&part.surface)?;
                        }
                        let (x, y, width, height) = bounds.bounds();
                        part.subsurface.set_position(x, y);
                        part.viewport.set_destination(width, height);
                        part.surface.damage(0, 0, width, height);
                    }
                    PartUpdate::Hide => part.surface.attach(None, 0, 0),
                }
                part.surface.commit();
                Ok(())
            })?;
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

/// Clip before converting to pixels, including virtual areas outside capture.
fn rectangles(video: Rectangle, area: AbsMouseArea) -> Option<[Rectangle; BORDER_COUNT]> {
    let (x, y, width, height) = video.bounds();
    let (left, top, area_width, area_height) = area.bounds();
    let right = (left + area_width).clamp(0.0, 1.0);
    let bottom = (top + area_height).clamp(0.0, 1.0);
    let left = left.clamp(0.0, 1.0);
    let top = top.clamp(0.0, 1.0);
    if right <= left || bottom <= top {
        return None;
    }
    let left = (left * f64::from(width)).floor() as i32;
    let top = (top * f64::from(height)).floor() as i32;
    let right = (right * f64::from(width)).ceil() as i32;
    let bottom = (bottom * f64::from(height)).ceil() as i32;
    let (x, y, width, height) = (x + left, y + top, right - left, bottom - top);
    let thickness = 2.min(width).min(height);
    Some([
        Rectangle::new(x, y, width, thickness).ok()?,
        Rectangle::new(x, y + height - thickness, width, thickness).ok()?,
        Rectangle::new(x, y, thickness, height).ok()?,
        Rectangle::new(x + width - thickness, y, thickness, height).ok()?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::video_geometry::TargetGeometry;

    #[test]
    fn outline_follows_source_visibility_instead_of_the_virtual_full_desktop() {
        let video = Rectangle::new(10, 20, 800, 600).unwrap();
        let geometry = TargetGeometry {
            full_area: AbsMouseArea::new(0.2, 0.2, 0.6, 0.6).unwrap(),
            visible_area: AbsMouseArea::new(0.25, 0.25, 0.5, 0.5).unwrap(),
        };
        assert_eq!(
            rectangles(video, geometry.active_area().unwrap())
                .unwrap()
                .map(Rectangle::bounds),
            [
                (210, 170, 400, 2),
                (210, 468, 400, 2),
                (210, 170, 2, 300),
                (608, 170, 2, 300),
            ]
        );
    }

    #[test]
    fn aspect_changes_resize_active_buffers_without_reattaching_them() {
        let full = Rectangle::new(0, 0, 960, 540).unwrap();
        let corrected = Rectangle::new(120, 0, 720, 540).unwrap();
        let mut current = None;
        let mut updates = Vec::new();
        assert!(
            update_part(&mut current, Some(full), true, |update| {
                updates.push(update);
                Ok(())
            })
            .unwrap()
        );
        // The compositor has not released the buffer shown above. Repeated
        // aspect/window changes must never request another attachment.
        for bounds in [corrected, full, corrected] {
            assert!(
                update_part(&mut current, Some(bounds), false, |update| {
                    assert!(matches!(update, PartUpdate::Resize(_)));
                    updates.push(update);
                    Ok(())
                })
                .unwrap()
            );
        }
        assert_eq!(
            updates,
            [
                PartUpdate::Show(full),
                PartUpdate::Resize(corrected),
                PartUpdate::Resize(full),
                PartUpdate::Resize(corrected)
            ]
        );
        assert_eq!(current, Some(corrected));
        assert!(
            !update_part(&mut current, Some(corrected), false, |_| panic!(
                "unchanged geometry must not touch the surface"
            ))
            .unwrap()
        );
    }

    #[test]
    fn rapid_reopening_waits_for_release_and_uses_the_latest_geometry() {
        let full = Rectangle::new(0, 0, 960, 540).unwrap();
        let corrected = Rectangle::new(120, 0, 720, 540).unwrap();
        let mut current = Some(full);
        assert!(
            update_part(&mut current, None, false, |update| {
                assert_eq!(update, PartUpdate::Hide);
                Ok(())
            })
            .unwrap()
        );
        for bounds in [full, corrected] {
            assert!(
                !update_part(&mut current, Some(bounds), false, |_| panic!(
                    "buffer still active"
                ))
                .unwrap()
            );
            assert_eq!(current, None);
        }
        assert!(
            update_part(&mut current, Some(corrected), true, |update| {
                assert_eq!(update, PartUpdate::Show(corrected));
                Ok(())
            })
            .unwrap()
        );
        assert_eq!(current, Some(corrected));
    }

    #[test]
    fn failed_attachment_does_not_mark_a_part_as_shown() {
        let mut current = None;
        let bounds = Rectangle::new(0, 0, 960, 540).unwrap();
        let result = update_part(&mut current, Some(bounds), true, |_| {
            Err(io::Error::other("attachment failed"))
        });
        assert!(result.is_err());
        assert_eq!(current, None);
    }

    #[test]
    fn overlay_tracks_video_offsets_and_embedded_bars() {
        let video = Rectangle::new(50, 100, 800, 600).unwrap();
        let area = AbsMouseArea::new(0.125, 0.0, 0.75, 1.0).unwrap();
        let actual = rectangles(video, area).unwrap().map(Rectangle::bounds);
        assert_eq!(
            actual,
            [
                (150, 100, 600, 2),
                (150, 698, 600, 2),
                (150, 100, 2, 600),
                (748, 100, 2, 600),
            ]
        );
    }

    #[test]
    fn virtual_and_fractional_areas_are_clipped_to_video() {
        let video = Rectangle::new(10, 20, 101, 51).unwrap();
        for area in [
            AbsMouseArea::WHOLE_FRAME,
            AbsMouseArea::new(-0.25, -0.5, 1.5, 2.0).unwrap(),
        ] {
            assert_eq!(
                rectangles(video, area).unwrap().map(Rectangle::bounds),
                [
                    (10, 20, 101, 2),
                    (10, 69, 101, 2),
                    (10, 20, 2, 51),
                    (109, 20, 2, 51),
                ]
            );
        }
        assert_eq!(
            rectangles(video, AbsMouseArea::new(0.125, 0.25, 0.5, 0.5).unwrap())
                .unwrap()
                .map(Rectangle::bounds),
            [
                (22, 32, 52, 2),
                (22, 57, 52, 2),
                (22, 32, 2, 27),
                (72, 32, 2, 27)
            ]
        );
        assert!(rectangles(video, AbsMouseArea::new(2.0, 0.0, 1.0, 1.0).unwrap()).is_none());
    }

    #[test]
    fn tiny_video_keeps_all_overlay_parts_inside_its_bounds() {
        let video = Rectangle::new(10, 20, 1, 1).unwrap();
        assert_eq!(
            rectangles(video, AbsMouseArea::WHOLE_FRAME).unwrap(),
            [video; BORDER_COUNT]
        );
    }
}
