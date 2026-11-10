//! Shared resolution-independent source geometry.

/// An image rectangle expressed as fractions of a containing frame.
/// The caller defines the frame: scaler output or captured video, for example.
/// Negative positions and edges beyond the frame preserve upstream cropping.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NormalizedRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl NormalizedRect {
    pub const WHOLE_FRAME: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    /// Reject nonfinite values, empty areas, and unrepresentable edges.
    pub fn new(x: f64, y: f64, width: f64, height: f64) -> Option<Self> {
        let right = x + width;
        let bottom = y + height;
        if ![x, y, width, height, right, bottom]
            .into_iter()
            .all(f64::is_finite)
            || width <= 0.0
            || height <= 0.0
            || right <= x
            || bottom <= y
        {
            return None;
        }
        Some(Self {
            x,
            y,
            width,
            height,
        })
    }

    pub fn bounds(self) -> (f64, f64, f64, f64) {
        (self.x, self.y, self.width, self.height)
    }

    /// Preserve fractional edges; an empty intersection has no rectangle.
    pub fn intersection(self, other: Self) -> Option<Self> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = (self.x + self.width).min(other.x + other.width);
        let bottom = (self.y + self.height).min(other.y + other.height);
        Self::new(left, top, right - left, bottom - top)
    }
}

/// A full desktop projection and the part of it that contains source pixels.
/// Both rectangles use the same normalized frame coordinates. Keeping them
/// together prevents geometry from different observations being combined.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TargetGeometry {
    /// Projection of the entire desktop, including any cropped-away edges.
    /// Use this uncut rectangle to convert positions to target coordinates.
    pub full_area: NormalizedRect,
    /// Source image footprint after upstream cropping and placement. Intersect
    /// with the containing frame before hit testing; it may extend outside it
    /// or be completely offscreen. This does not change the coordinate mapping.
    pub visible_area: NormalizedRect,
}

impl TargetGeometry {
    /// Placement without a separate source crop. Frame clipping is still applied
    /// by consumers, so a partially offscreen desktop keeps its full extent.
    pub const fn uncropped(area: NormalizedRect) -> Self {
        Self {
            full_area: area,
            visible_area: area,
        }
    }

    /// Reachable source pixels shared by input policy and its outline.
    pub fn active_area(self) -> Option<NormalizedRect> {
        self.full_area
            .intersection(self.visible_area)?
            .intersection(NormalizedRect::WHOLE_FRAME)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_area_intersects_source_visibility_desktop_projection_and_frame() {
        let full = NormalizedRect::new(0.2, 0.1, 0.6, 0.8).unwrap();
        let inset = NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap();
        for (full_area, visible_area, expected) in [
            (full, inset, Some(inset)),
            (inset, NormalizedRect::WHOLE_FRAME, Some(inset)),
            (
                NormalizedRect::new(-0.25, -0.5, 1.5, 2.0).unwrap(),
                NormalizedRect::new(-0.125, 0.25, 0.5, 1.0).unwrap(),
                NormalizedRect::new(0.0, 0.25, 0.375, 0.75),
            ),
            (full, NormalizedRect::new(2.0, 0.0, 1.0, 1.0).unwrap(), None),
            (full, NormalizedRect::new(0.8, 0.0, 1.0, 1.0).unwrap(), None),
        ] {
            assert_eq!(
                TargetGeometry {
                    full_area,
                    visible_area
                }
                .active_area(),
                expected
            );
        }
    }

    #[test]
    fn invalid_rectangles_are_rejected() {
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for area in [
                (invalid, 0.0, 1.0, 1.0),
                (0.0, invalid, 1.0, 1.0),
                (0.0, 0.0, invalid, 1.0),
                (0.0, 0.0, 1.0, invalid),
            ] {
                assert_eq!(NormalizedRect::new(area.0, area.1, area.2, area.3), None);
            }
        }
        for (width, height) in [(0.0, 1.0), (1.0, 0.0), (-1.0, 1.0), (1.0, -1.0)] {
            assert_eq!(NormalizedRect::new(0.0, 0.0, width, height), None);
        }
        assert_eq!(NormalizedRect::new(f64::MAX, 0.0, f64::MAX, 1.0), None);
        assert_eq!(NormalizedRect::new(0.0, f64::MAX, 1.0, f64::MAX), None);
        assert_eq!(NormalizedRect::new(1.0, 0.0, f64::MIN_POSITIVE, 1.0), None);
    }

    #[test]
    fn preserves_letterboxing_placement_and_cropped_source_extent() {
        for bounds in [
            (0.125, 0.0, 0.75, 1.0),
            (0.0, 0.125, 1.0, 0.75),
            (0.1, 0.2, 0.8, 0.7),
            (-0.125, -0.25, 1.25, 1.5),
        ] {
            let rect = NormalizedRect::new(bounds.0, bounds.1, bounds.2, bounds.3).unwrap();
            assert_eq!(rect.bounds(), bounds);
        }
        assert_eq!(NormalizedRect::WHOLE_FRAME.bounds(), (0.0, 0.0, 1.0, 1.0));
    }
}
