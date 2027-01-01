//! Resolution-independent geometry and pure non-scaler policy.

/// A reduced, nonzero width-to-height ratio, independent of pixel dimensions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AspectRatio {
    width: u32,
    height: u32,
}

impl AspectRatio {
    pub const SIXTEEN_NINE: Self = Self {
        width: 16,
        height: 9,
    };
    pub const FOUR_THREE: Self = Self {
        width: 4,
        height: 3,
    };
    pub const FIVE_FOUR: Self = Self {
        width: 5,
        height: 4,
    };
    /// Canonical reduced form of the commonly named 16:10 aspect.
    pub const SIXTEEN_TEN: Self = Self {
        width: 8,
        height: 5,
    };

    pub fn new(width: u32, height: u32) -> Option<Self> {
        let (width, height) = super::aspect_ratio((width, height))?;
        Some(Self { width, height })
    }

    pub fn components(self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn as_f64(self) -> f64 {
        f64::from(self.width) / f64::from(self.height)
    }
}

pub use crate::video_geometry::NormalizedRect as AbsMouseArea;
use crate::video_geometry::TargetGeometry;

/// One complete geometry snapshot shared by presentation and input consumers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transformation {
    geometry: TargetGeometry,
    content_aspect_ratio: AspectRatio,
    display_aspect: f64,
}

impl Transformation {
    /// Reject geometry whose whole-frame display aspect cannot be represented.
    pub fn new(abs_mouse_area: AbsMouseArea, content_aspect_ratio: AspectRatio) -> Option<Self> {
        Self::with_geometry(
            TargetGeometry::uncropped(abs_mouse_area),
            content_aspect_ratio,
        )
    }

    /// Correct the frame aspect so the full desktop has its intended aspect.
    pub fn with_geometry(
        geometry: TargetGeometry,
        content_aspect_ratio: AspectRatio,
    ) -> Option<Self> {
        let (_, _, width, height) = geometry.full_area.bounds();
        Self::with_display_aspect(
            geometry,
            content_aspect_ratio,
            content_aspect_ratio.as_f64() * height / width,
        )
    }

    /// Keep presentation independent of the full/visible mouse mapping.
    pub fn with_display_aspect(
        geometry: TargetGeometry,
        content_aspect_ratio: AspectRatio,
        display_aspect: f64,
    ) -> Option<Self> {
        (display_aspect.is_finite() && display_aspect > 0.0).then_some(Self {
            geometry,
            content_aspect_ratio,
            display_aspect,
        })
    }

    pub fn abs_mouse_area(self) -> AbsMouseArea {
        self.geometry.full_area
    }

    /// Source visibility before clipping to the capture frame.
    pub fn visible_area(self) -> AbsMouseArea {
        self.geometry.visible_area
    }

    /// The same clipped source footprint is used by pointer policy and its outline.
    pub fn active_area(self) -> Option<AbsMouseArea> {
        self.geometry.active_area()
    }

    pub fn content_aspect_ratio(self) -> AspectRatio {
        self.content_aspect_ratio
    }

    /// Intended aspect of the entire captured frame, including embedded bars.
    pub fn display_aspect(self) -> f64 {
        self.display_aspect
    }

    /// PNG dimensions matching the displayed frame aspect without upscaling.
    ///
    /// A PNG cannot carry the display aspect separately, so screenshots bake
    /// the current aspect correction into the pixel dimensions.
    pub fn screenshot_dimensions(self, capture: (u32, u32)) -> (u32, u32) {
        let (width, height) = capture;
        let Some(capture_aspect) = AspectRatio::new(width, height) else {
            return capture;
        };
        if !self.display_aspect.is_finite() || self.display_aspect <= 0.0 {
            return capture;
        }
        let capture_aspect = capture_aspect.as_f64();
        if self.display_aspect >= capture_aspect {
            (
                width,
                even_fit(f64::from(width) / self.display_aspect, height),
            )
        } else {
            (
                even_fit(f64::from(height) * self.display_aspect, width),
                height,
            )
        }
    }
}

/// Nearest even dimension no larger than `maximum`, for NV12 pipeline frames.
fn even_fit(value: f64, maximum: u32) -> u32 {
    let maximum = maximum.max(2);
    let clamped = value.round().clamp(2.0, f64::from(maximum));
    let mut result = clamped as u32;
    if !result.is_multiple_of(2) {
        result -= 1;
    }
    result.max(2).min(maximum)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AspectSelection {
    #[default]
    Auto,
    SixteenNine,
    FourThree,
    FiveFour,
    SixteenTen,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScaleMode {
    /// The desktop fills the input frame; undo stretching to its selected aspect.
    #[default]
    ScaleToAspect,
    /// Preserve frame aspect. Without scaler mapping, assume a centered desktop;
    /// with scaler mapping, use its output aspect and authoritative image area.
    PreserveCaptureAspect,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScaleSettings {
    pub aspect: AspectSelection,
    pub mode: ScaleMode,
}

impl ScaleSettings {
    /// Resolve a fresh snapshot. The caller supplies retained source metadata and
    /// keeps the previous snapshot if this returns None; no retention or I/O here.
    pub fn calculate(
        self,
        capture_dimensions: (u32, u32),
        source_aspect: Option<AspectRatio>,
    ) -> Option<Transformation> {
        let capture_aspect = AspectRatio::new(capture_dimensions.0, capture_dimensions.1)?;
        let content_aspect = match self.aspect {
            AspectSelection::Auto => source_aspect.unwrap_or(capture_aspect),
            AspectSelection::SixteenNine => AspectRatio::SIXTEEN_NINE,
            AspectSelection::FourThree => AspectRatio::FOUR_THREE,
            AspectSelection::FiveFour => AspectRatio::FIVE_FOUR,
            AspectSelection::SixteenTen => AspectRatio::SIXTEEN_TEN,
        };
        let area = match self.mode {
            ScaleMode::ScaleToAspect => AbsMouseArea::WHOLE_FRAME,
            ScaleMode::PreserveCaptureAspect => {
                let relative_aspect = content_aspect.as_f64() / capture_aspect.as_f64();
                let (width, height) = if relative_aspect <= 1.0 {
                    (relative_aspect, 1.0)
                } else {
                    (1.0, 1.0 / relative_aspect)
                };
                AbsMouseArea::new((1.0 - width) / 2.0, (1.0 - height) / 2.0, width, height)?
            }
        };
        Transformation::new(area, content_aspect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_close(actual: f64, expected: f64) {
        assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
    }

    fn assert_area(actual: AbsMouseArea, expected: (f64, f64, f64, f64)) {
        let (x, y, width, height) = actual.bounds();
        for (actual, expected) in [
            (x, expected.0),
            (y, expected.1),
            (width, expected.2),
            (height, expected.3),
        ] {
            assert_close(actual, expected);
        }
    }

    #[test]
    fn aspect_ratios_are_nonzero_and_resolution_independent() {
        for dimensions in [(1920, 1080), (3840, 2160), (16, 9)] {
            let aspect = AspectRatio::new(dimensions.0, dimensions.1).unwrap();
            assert_eq!(aspect, AspectRatio::SIXTEEN_NINE);
            assert_eq!(aspect.components(), (16, 9));
        }
        for dimensions in [(1920, 1200), (2560, 1600), (16, 10)] {
            let aspect = AspectRatio::new(dimensions.0, dimensions.1).unwrap();
            assert_eq!(aspect, AspectRatio::SIXTEEN_TEN);
            assert_eq!(aspect.components(), (8, 5));
        }
        for (width, height) in [(0, 0), (0, 1080), (1920, 0)] {
            assert_eq!(AspectRatio::new(width, height), None);
        }
    }

    #[test]
    fn auto_prefers_source_aspect_and_falls_back_to_capture() {
        let settings = ScaleSettings::default();
        for (source, expected) in [
            (None, AspectRatio::SIXTEEN_NINE),
            (Some(AspectRatio::FOUR_THREE), AspectRatio::FOUR_THREE),
            (
                AspectRatio::new(1280, 1024),
                AspectRatio::new(5, 4).unwrap(),
            ),
        ] {
            let geometry = settings.calculate((1920, 1080), source).unwrap();
            assert_eq!(geometry.content_aspect_ratio(), expected);
            assert_eq!(geometry.abs_mouse_area(), AbsMouseArea::WHOLE_FRAME);
            assert_close(geometry.display_aspect(), expected.as_f64());
        }
    }

    #[test]
    fn explicit_aspects_override_metadata_and_scale_the_whole_frame() {
        for (aspect, expected) in [
            (AspectSelection::FourThree, AspectRatio::FOUR_THREE),
            (AspectSelection::SixteenNine, AspectRatio::SIXTEEN_NINE),
            (AspectSelection::FiveFour, AspectRatio::FIVE_FOUR),
            (AspectSelection::SixteenTen, AspectRatio::SIXTEEN_TEN),
        ] {
            let settings = ScaleSettings {
                aspect,
                ..ScaleSettings::default()
            };
            for source in [None, AspectRatio::new(1280, 1024)] {
                let geometry = settings.calculate((1920, 1080), source).unwrap();
                assert_eq!(geometry.content_aspect_ratio(), expected);
                assert_eq!(geometry.abs_mouse_area(), AbsMouseArea::WHOLE_FRAME);
                assert_close(geometry.display_aspect(), expected.as_f64());
            }
        }
    }

    #[test]
    fn screenshot_dimensions_follow_display_aspect_without_upscaling() {
        let four_three = ScaleSettings {
            aspect: AspectSelection::FourThree,
            ..Default::default()
        };
        let corrected = four_three
            .calculate((1920, 1080), Some(AspectRatio::FOUR_THREE))
            .unwrap();
        assert_eq!(corrected.screenshot_dimensions((1920, 1080)), (1440, 1080));

        let forced = four_three.calculate((1920, 1080), None).unwrap();
        assert_eq!(forced.screenshot_dimensions((1920, 1080)), (1440, 1080));

        let preserved = ScaleSettings {
            aspect: AspectSelection::FourThree,
            mode: ScaleMode::PreserveCaptureAspect,
        }
        .calculate((1920, 1080), None)
        .unwrap();
        assert_eq!(preserved.screenshot_dimensions((1920, 1080)), (1920, 1080));

        let wider = ScaleSettings {
            aspect: AspectSelection::SixteenNine,
            ..Default::default()
        }
        .calculate((1024, 768), None)
        .unwrap();
        assert_eq!(wider.screenshot_dimensions((1024, 768)), (1024, 576));

        let sixteen_ten = ScaleSettings {
            aspect: AspectSelection::SixteenTen,
            ..Default::default()
        }
        .calculate((1920, 1080), None)
        .unwrap();
        assert_eq!(
            sixteen_ten.screenshot_dimensions((1920, 1080)),
            (1728, 1080)
        );

        assert_eq!(corrected.screenshot_dimensions((0, 0)), (0, 0));
    }

    #[test]
    fn preserving_capture_aspect_centers_pillarboxes_letterboxes_and_matching_content() {
        for (capture, aspect, expected) in [
            (
                (1920, 1080),
                AspectSelection::FourThree,
                (0.125, 0.0, 0.75, 1.0),
            ),
            (
                (1920, 1080),
                AspectSelection::FiveFour,
                (0.1484375, 0.0, 0.703125, 1.0),
            ),
            (
                (1920, 1080),
                AspectSelection::SixteenTen,
                (0.05, 0.0, 0.9, 1.0),
            ),
            (
                (1024, 768),
                AspectSelection::SixteenNine,
                (0.0, 0.125, 1.0, 0.75),
            ),
            (
                (1920, 1080),
                AspectSelection::SixteenNine,
                (0.0, 0.0, 1.0, 1.0),
            ),
            (
                (1080, 1920),
                AspectSelection::FourThree,
                (0.0, 0.2890625, 1.0, 0.421875),
            ),
        ] {
            let settings = ScaleSettings {
                aspect,
                mode: ScaleMode::PreserveCaptureAspect,
            };
            let geometry = settings.calculate(capture, None).unwrap();
            assert_area(geometry.abs_mouse_area(), expected);
            assert_close(
                geometry.display_aspect(),
                f64::from(capture.0) / f64::from(capture.1),
            );
        }
    }

    #[test]
    fn auto_without_metadata_preserves_the_whole_frame_in_either_mode() {
        for mode in [ScaleMode::ScaleToAspect, ScaleMode::PreserveCaptureAspect] {
            let geometry = ScaleSettings {
                mode,
                ..ScaleSettings::default()
            }
            .calculate((1280, 1024), None)
            .unwrap();
            assert_eq!(geometry.abs_mouse_area(), AbsMouseArea::WHOLE_FRAME);
            assert_eq!(geometry.content_aspect_ratio().components(), (5, 4));
            assert_close(geometry.display_aspect(), 1.25);
        }
    }

    #[test]
    fn normalized_geometry_is_unchanged_by_capture_resolution_alone() {
        for mode in [ScaleMode::ScaleToAspect, ScaleMode::PreserveCaptureAspect] {
            let settings = ScaleSettings {
                aspect: AspectSelection::FourThree,
                mode,
            };
            assert_eq!(
                settings.calculate((1920, 1080), None),
                settings.calculate((3840, 2160), None),
            );
        }
    }

    #[test]
    fn missing_capture_dimensions_produce_no_replacement_snapshot() {
        for mode in [ScaleMode::ScaleToAspect, ScaleMode::PreserveCaptureAspect] {
            for aspect in [
                AspectSelection::Auto,
                AspectSelection::FourThree,
                AspectSelection::SixteenNine,
                AspectSelection::FiveFour,
                AspectSelection::SixteenTen,
            ] {
                let settings = ScaleSettings { aspect, mode };
                for capture in [(0, 0), (1920, 0), (0, 1080)] {
                    assert_eq!(
                        settings.calculate(capture, Some(AspectRatio::FOUR_THREE)),
                        None
                    );
                }
            }
        }
    }

    #[test]
    fn outside_frame_areas_preserve_full_desktop_geometry_without_clipping() {
        let area = AbsMouseArea::new(-0.125, -0.25, 1.25, 1.5).unwrap();
        let geometry = Transformation::new(area, AspectRatio::FOUR_THREE).unwrap();
        assert_eq!(
            geometry.abs_mouse_area().bounds(),
            (-0.125, -0.25, 1.25, 1.5)
        );
        assert_close(geometry.display_aspect(), 1.6);
    }

    #[test]
    fn visibility_is_independent_of_coordinate_mapping_and_display_aspect() {
        let full_area = AbsMouseArea::new(0.2, 0.2, 0.6, 0.6).unwrap();
        let visible_area = AbsMouseArea::new(0.25, 0.25, 0.5, 0.4).unwrap();
        let uncropped = Transformation::new(full_area, AspectRatio::SIXTEEN_NINE).unwrap();
        let cropped = Transformation::with_geometry(
            TargetGeometry {
                full_area,
                visible_area,
            },
            AspectRatio::SIXTEEN_NINE,
        )
        .unwrap();
        assert_eq!(uncropped.visible_area(), full_area);
        assert_eq!(cropped.visible_area(), visible_area);
        assert_eq!(cropped.abs_mouse_area(), uncropped.abs_mouse_area());
        assert_eq!(
            cropped.content_aspect_ratio(),
            uncropped.content_aspect_ratio()
        );
        assert_eq!(cropped.display_aspect(), uncropped.display_aspect());
        // A visibility-only change must still invalidate committed input geometry.
        assert_ne!(cropped, uncropped);
    }

    #[test]
    fn unrepresentable_display_aspects_are_rejected() {
        for (width, height) in [(f64::MIN_POSITIVE, f64::MAX), (f64::MAX, f64::from_bits(1))] {
            let area = AbsMouseArea::new(0.0, 0.0, width, height).unwrap();
            assert_eq!(Transformation::new(area, AspectRatio::SIXTEEN_NINE), None);
        }
    }
}
