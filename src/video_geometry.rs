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

    /// Convert the normalized rectangle to the shared 0-based pixel bounds used
    /// for capture crops and coordinate readouts.
    pub fn pixel_bounds(self, frame: (u32, u32)) -> Option<(u32, u32, u32, u32)> {
        if frame.0 == 0 || frame.1 == 0 {
            return None;
        }
        let (x, y, width, height) = self.bounds();
        let frame_width = f64::from(frame.0);
        let frame_height = f64::from(frame.1);
        let snap = |value: f64| {
            let rounded = value.round();
            if (value - rounded).abs() <= 1e-9 {
                rounded
            } else {
                value
            }
        };
        let left = snap(x.clamp(0.0, 1.0) * frame_width).floor() as u32;
        let top = snap(y.clamp(0.0, 1.0) * frame_height).floor() as u32;
        let right = snap((x + width).clamp(0.0, 1.0) * frame_width).ceil() as u32;
        let bottom = snap((y + height).clamp(0.0, 1.0) * frame_height).ceil() as u32;
        let left = left.min(frame.0.saturating_sub(1));
        let top = top.min(frame.1.saturating_sub(1));
        let right = right.clamp(left + 1, frame.0);
        let bottom = bottom.clamp(top + 1, frame.1);
        (right > left && bottom > top).then_some((left, top, right - left, bottom - top))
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

/// Presentation-only magnified view of the complete frame.
///
/// The crop uses normalized frame coordinates and always stays inside the
/// frame. Zoom is uniform on both axes, so the visible area keeps the full
/// frame aspect. Input, overlays, and output consume the same snapshot.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Viewport {
    crop: NormalizedRect,
    zoom: f64,
}

impl Default for Viewport {
    fn default() -> Self {
        Self::fit()
    }
}

impl Viewport {
    pub const MIN_ZOOM: f64 = 1.0;
    pub const MAX_ZOOM: f64 = 8.0;
    pub const ZOOM_LEVELS: [f64; 10] = [1.0, 1.25, 1.5, 2.0, 2.5, 3.0, 3.5, 4.0, 6.0, 8.0];
    const EPSILON: f64 = 1e-9;

    pub const fn fit() -> Self {
        Self {
            crop: NormalizedRect::WHOLE_FRAME,
            zoom: 1.0,
        }
    }

    pub fn zoom(self) -> f64 {
        self.zoom
    }

    pub fn crop(self) -> NormalizedRect {
        self.crop
    }

    pub fn is_fit(self) -> bool {
        self.zoom <= Self::MIN_ZOOM + Self::EPSILON
    }

    pub fn zoom_in(self) -> Self {
        self.zoom_in_at(None)
    }

    /// Step to the next fixed zoom level while keeping the frame point under
    /// `view_point` (normalized within the displayed video) in place when the
    /// frame bounds permit it.
    pub fn zoom_in_at(self, view_point: Option<(f64, f64)>) -> Self {
        if !self.zoom.is_finite() {
            return Self::fit();
        }
        let next = Self::ZOOM_LEVELS
            .iter()
            .copied()
            .find(|level| *level > self.zoom + Self::EPSILON)
            .unwrap_or(Self::MAX_ZOOM);
        self.with_zoom_at(next, view_point)
    }

    pub fn zoom_out(self) -> Self {
        self.zoom_out_at(None)
    }

    pub fn zoom_out_at(self, view_point: Option<(f64, f64)>) -> Self {
        if self.is_fit() || !self.zoom.is_finite() {
            return Self::fit();
        }
        let previous = Self::ZOOM_LEVELS
            .iter()
            .rev()
            .copied()
            .find(|level| *level < self.zoom - Self::EPSILON)
            .unwrap_or(Self::MIN_ZOOM);
        self.with_zoom_at(previous, view_point)
    }

    /// Move the view by fractions of the currently visible width and height.
    /// Positive X/Y move toward the frame's right/bottom.
    pub fn pan(self, dx: f64, dy: f64) -> Self {
        if self.is_fit() || !dx.is_finite() || !dy.is_finite() {
            return self;
        }
        let (cx, cy) = self.center();
        let (_, _, width, height) = self.crop.bounds();
        self.with_center(cx + dx * width, cy + dy * height)
    }

    /// Translate a full-frame rectangle into view coordinates without clipping.
    pub fn frame_rect_to_view(self, rect: NormalizedRect) -> Option<NormalizedRect> {
        let (cx, cy, cw, ch) = self.crop.bounds();
        let (x, y, width, height) = rect.bounds();
        NormalizedRect::new((x - cx) / cw, (y - cy) / ch, width / cw, height / ch)
    }

    /// Translate and clip a full-frame rectangle to the displayed video area.
    pub fn frame_rect_to_visible_view(self, rect: NormalizedRect) -> Option<NormalizedRect> {
        self.frame_rect_to_view(rect)?
            .intersection(NormalizedRect::WHOLE_FRAME)
    }

    /// Map a normalized position inside the displayed video rectangle to the
    /// corresponding normalized position in the complete frame.
    pub fn view_point_to_frame(self, x: f64, y: f64) -> (f64, f64) {
        let (cx, cy, cw, ch) = self.crop.bounds();
        (cx + x * cw, cy + y * ch)
    }

    /// Build a view around a normalized frame center.
    pub fn with_center_and_zoom(center: (f64, f64), zoom: f64) -> Self {
        if !zoom.is_finite() || zoom <= Self::MIN_ZOOM + Self::EPSILON {
            return Self::fit();
        }
        let zoom = zoom.min(Self::MAX_ZOOM);
        let width = 1.0 / zoom;
        let height = 1.0 / zoom;
        let cx = center.0.clamp(width / 2.0, 1.0 - width / 2.0);
        let cy = center.1.clamp(height / 2.0, 1.0 - height / 2.0);
        NormalizedRect::new(cx - width / 2.0, cy - height / 2.0, width, height)
            .map_or_else(Self::fit, |crop| Self { crop, zoom })
    }

    fn center(self) -> (f64, f64) {
        let (x, y, width, height) = self.crop.bounds();
        (x + width / 2.0, y + height / 2.0)
    }

    fn with_zoom_at(self, zoom: f64, view_point: Option<(f64, f64)>) -> Self {
        if !zoom.is_finite() || zoom <= Self::MIN_ZOOM + Self::EPSILON {
            return Self::fit();
        }
        let zoom = zoom.min(Self::MAX_ZOOM);
        let anchor = view_point
            .filter(|(x, y)| x.is_finite() && y.is_finite())
            .map(|(x, y)| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
            .unwrap_or((0.5, 0.5));
        let (x, y, width, height) = self.crop.bounds();
        let frame_x = x + anchor.0 * width;
        let frame_y = y + anchor.1 * height;
        let new_width = 1.0 / zoom;
        let new_height = 1.0 / zoom;
        let new_x = (frame_x - anchor.0 * new_width).clamp(0.0, 1.0 - new_width);
        let new_y = (frame_y - anchor.1 * new_height).clamp(0.0, 1.0 - new_height);
        NormalizedRect::new(new_x, new_y, new_width, new_height)
            .map_or_else(Self::fit, |crop| Self { crop, zoom })
    }

    fn with_center(self, cx: f64, cy: f64) -> Self {
        Self::with_center_and_zoom((cx, cy), self.zoom)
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

    #[test]
    fn viewport_zooms_around_center_and_clamps_pan_inside_frame() {
        let fit = Viewport::fit();
        assert!(fit.is_fit());
        assert_eq!(fit.crop(), NormalizedRect::WHOLE_FRAME);
        assert_eq!(fit.pan(0.25, 0.25), fit);
        assert_eq!(fit.zoom_out(), fit);

        let zoomed = fit.zoom_in();
        assert!(!zoomed.is_fit());
        assert_eq!(zoomed.zoom(), 1.25);
        let (x, y, width, height) = zoomed.crop().bounds();
        assert!((x + width / 2.0 - 0.5).abs() < 1e-12);
        assert!((y + height / 2.0 - 0.5).abs() < 1e-12);
        assert!((width - height).abs() < 1e-12);

        let mut stepped = fit;
        let mut levels = Vec::new();
        for _ in 1..Viewport::ZOOM_LEVELS.len() {
            stepped = stepped.zoom_in();
            levels.push(stepped.zoom());
        }
        assert_eq!(levels.as_slice(), &Viewport::ZOOM_LEVELS[1..]);
        assert_eq!(stepped.zoom_in(), stepped);
        let mut back = stepped;
        for expected in Viewport::ZOOM_LEVELS.iter().rev().skip(1) {
            back = back.zoom_out();
            assert_eq!(back.zoom(), *expected);
        }
        assert!(back.is_fit());

        let panned = zoomed.pan(10.0, -10.0);
        let (x, y, width, _height) = panned.crop().bounds();
        assert!((x + width - 1.0).abs() < 1e-12);
        assert!(y.abs() < 1e-12);
        assert_eq!(panned.zoom(), zoomed.zoom());
    }

    #[test]
    fn anchored_zoom_keeps_the_pointer_frame_point_in_place() {
        let fit = Viewport::fit();
        let anchor = (0.25, 0.75);
        let frame_point = (0.25, 0.75);
        let close = |actual: (f64, f64), expected: (f64, f64)| {
            (actual.0 - expected.0).abs() < 1e-12 && (actual.1 - expected.1).abs() < 1e-12
        };
        let zoomed = fit.zoom_in_at(Some(anchor));
        assert_eq!(zoomed.zoom(), 1.25);
        assert!(close(
            zoomed.view_point_to_frame(anchor.0, anchor.1),
            frame_point
        ));
        let more = zoomed.zoom_in_at(Some(anchor));
        assert_eq!(more.zoom(), 1.5);
        assert!(close(
            more.view_point_to_frame(anchor.0, anchor.1),
            frame_point
        ));
        let out = more.zoom_out_at(Some(anchor));
        assert_eq!(out.zoom(), 1.25);
        assert!(close(
            out.view_point_to_frame(anchor.0, anchor.1),
            frame_point
        ));

        // A frame-edge anchor stays on the frame edge after zooming.
        let edge = fit.zoom_in_at(Some((1.0, 1.0)));
        let (x, y, width, height) = edge.crop().bounds();
        assert!((x + width - 1.0).abs() < 1e-12);
        assert!((y + height - 1.0).abs() < 1e-12);
    }

    #[test]
    fn viewport_limits_zoom_and_returns_to_fit() {
        let mut view = Viewport::fit();
        for _ in 0..20 {
            view = view.zoom_in();
        }
        assert_eq!(view.zoom(), Viewport::MAX_ZOOM);
        let (x, y, width, height) = view.crop().bounds();
        assert!(x >= 0.0 && y >= 0.0);
        assert!(x + width <= 1.0 + 1e-12 && y + height <= 1.0 + 1e-12);
        for _ in 0..20 {
            view = view.zoom_out();
        }
        assert_eq!(view, Viewport::fit());
    }

    #[test]
    fn viewport_maps_between_full_frame_and_visible_view() {
        let view = Viewport::with_center_and_zoom((0.5, 0.5), 2.0);
        assert_eq!(view.view_point_to_frame(0.0, 0.0), (0.25, 0.25));
        assert_eq!(view.view_point_to_frame(1.0, 1.0), (0.75, 0.75));

        let area = NormalizedRect::new(0.0, 0.25, 0.5, 0.5).unwrap();
        assert_eq!(
            view.frame_rect_to_visible_view(area).unwrap().bounds(),
            (0.0, 0.0, 0.5, 1.0)
        );
        assert_eq!(
            view.frame_rect_to_visible_view(NormalizedRect::new(0.0, 0.0, 0.25, 0.25).unwrap()),
            None
        );
        assert_eq!(
            view.frame_rect_to_view(area).unwrap().bounds(),
            (-0.5, 0.0, 1.0, 1.0)
        );
    }

    #[test]
    fn pixel_bounds_use_floor_ceil_edges_and_preserve_nonempty_bounds() {
        let rect =
            NormalizedRect::new(10.6 / 640.0, 10.6 / 480.0, 50.0 / 640.0, 30.0 / 480.0).unwrap();
        assert_eq!(rect.pixel_bounds((640, 480)), Some((10, 10, 51, 31)));
        assert_eq!(rect.pixel_bounds((0, 480)), None);
        let edge =
            NormalizedRect::new(639.9 / 640.0, 479.9 / 480.0, 0.1 / 640.0, 0.1 / 480.0).unwrap();
        assert_eq!(edge.pixel_bounds((640, 480)), Some((639, 479, 1, 1)));
    }
}
