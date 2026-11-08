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

/// The full TARGET ABS range expressed as fractions of the capture frame.
/// Negative positions and edges beyond the frame preserve upstream cropping.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AbsMouseArea {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl AbsMouseArea {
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
}

/// One complete geometry snapshot shared by presentation and input consumers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Transformation {
    abs_mouse_area: AbsMouseArea,
    content_aspect_ratio: AspectRatio,
}

impl Transformation {
    /// Reject geometry whose whole-frame display aspect cannot be represented.
    pub fn new(abs_mouse_area: AbsMouseArea, content_aspect_ratio: AspectRatio) -> Option<Self> {
        let transformation = Self {
            abs_mouse_area,
            content_aspect_ratio,
        };
        let aspect = transformation.display_aspect();
        (aspect.is_finite() && aspect > 0.0).then_some(transformation)
    }

    pub fn abs_mouse_area(self) -> AbsMouseArea {
        self.abs_mouse_area
    }

    pub fn content_aspect_ratio(self) -> AspectRatio {
        self.content_aspect_ratio
    }

    /// Intended aspect of the entire captured frame, including embedded bars.
    pub fn display_aspect(self) -> f64 {
        self.content_aspect_ratio.as_f64() * self.abs_mouse_area.height / self.abs_mouse_area.width
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AspectSelection {
    #[default]
    Auto,
    SixteenNine,
    FourThree,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ScaleMode {
    /// The desktop fills the input frame; undo stretching to its selected aspect.
    #[default]
    ScaleToAspect,
    /// The desktop is maximally fitted and centered within the capture frame.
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
    fn preserving_capture_aspect_centers_pillarboxes_letterboxes_and_matching_content() {
        for (capture, aspect, expected) in [
            (
                (1920, 1080),
                AspectSelection::FourThree,
                (0.125, 0.0, 0.75, 1.0),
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
    fn invalid_areas_and_unrepresentable_display_aspects_are_rejected() {
        for invalid in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            for area in [
                (invalid, 0.0, 1.0, 1.0),
                (0.0, invalid, 1.0, 1.0),
                (0.0, 0.0, invalid, 1.0),
                (0.0, 0.0, 1.0, invalid),
            ] {
                assert_eq!(AbsMouseArea::new(area.0, area.1, area.2, area.3), None);
            }
        }
        for (width, height) in [(0.0, 1.0), (1.0, 0.0), (-1.0, 1.0), (1.0, -1.0)] {
            assert_eq!(AbsMouseArea::new(0.0, 0.0, width, height), None);
        }
        assert_eq!(AbsMouseArea::new(f64::MAX, 0.0, f64::MAX, 1.0), None);
        assert_eq!(AbsMouseArea::new(0.0, f64::MAX, 1.0, f64::MAX), None);
        assert_eq!(AbsMouseArea::new(1.0, 0.0, f64::MIN_POSITIVE, 1.0), None);
        for (width, height) in [(f64::MIN_POSITIVE, f64::MAX), (f64::MAX, f64::from_bits(1))] {
            let area = AbsMouseArea::new(0.0, 0.0, width, height).unwrap();
            assert_eq!(Transformation::new(area, AspectRatio::SIXTEEN_NINE), None);
        }
    }
}
