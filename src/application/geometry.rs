//! Source geometry retention and logical video layout, without device or UI I/O.

use crate::{
    hardware::VideoMetadata,
    video_geometry::{NormalizedRect, TargetGeometry},
};
use wayland_video::Rectangle;

mod scaling;
pub use scaling::{
    AbsMouseArea, AspectRatio, AspectSelection, ScaleMode, ScaleSettings, Transformation,
};

/// One scaler observation: pixel references and mapping must stay together.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScalerGeometry {
    pub source_dimensions: (u32, u32),
    pub output_dimensions: (u32, u32),
    pub mapping: TargetGeometry,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ScalerGeometryStatus {
    Unavailable,
    Current(ScalerGeometry),
    Retained(ScalerGeometry),
}

impl ScalerGeometry {
    /// Upstream crop in source coordinates, before placement or output clipping.
    pub(super) fn cropped_source(self) -> Option<NormalizedRect> {
        let (x, y, width, height) = self.mapping.full_area.bounds();
        let (left, top, visible_width, visible_height) = self
            .mapping
            .full_area
            .intersection(self.mapping.visible_area)?
            .bounds();
        NormalizedRect::new(
            (left - x) / width,
            (top - y) / height,
            visible_width / width,
            visible_height / height,
        )
    }
}

/// Resolved presentation/input geometry, with pixel units kept only for the OSD.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VideoGeometry {
    pub transformation: Transformation,
    pub source_dimensions: (u32, u32),
}

impl VideoGeometry {
    /// Initial fallback before application-resolved metadata reaches the UI.
    pub fn capture(dimensions: (u32, u32)) -> Option<Self> {
        Some(Self {
            transformation: ScaleSettings::default().calculate(dimensions, None)?,
            source_dimensions: dimensions,
        })
    }
}

/// Application-owned fallback dimensions, independent of connection and signal.
#[derive(Debug, Default)]
pub struct SourceGeometry {
    latest: Option<(u32, u32)>,
    resolved: Option<VideoGeometry>,
}

impl SourceGeometry {
    /// Accept dimensions together; unavailable values leave the previous pair.
    pub fn update(&mut self, metadata: &VideoMetadata) {
        self.update_dimensions((u32::from(metadata.width), u32::from(metadata.height)));
    }

    /// Retain a usable pair without requiring capture-metadata fields.
    pub fn update_dimensions(&mut self, dimensions: (u32, u32)) {
        if dimensions.0 != 0 && dimensions.1 != 0 && self.latest != Some(dimensions) {
            let (width, height) = dimensions;
            if let Some((old_width, old_height)) = self.latest {
                log::info!("Source resolution: {old_width}x{old_height} -> {width}x{height}");
            } else {
                log::info!("Source resolution: {width}x{height}");
            }
            self.latest = Some(dimensions);
        }
    }

    pub fn dimensions(&self, capture: (u32, u32)) -> (u32, u32) {
        self.latest.unwrap_or(capture)
    }

    /// Keep the last complete result through unavailable/invalid capture geometry.
    pub fn resolve(
        &mut self,
        settings: ScaleSettings,
        capture: Option<(u32, u32)>,
    ) -> Option<VideoGeometry> {
        self.resolve_with_scaler(settings, capture, None)
    }

    /// Auto uses the source/output dimensions and mapping from one scaler
    /// observation, even if newer source timing is already known. Explicit
    /// aspects bypass that snapshot and use the latest source dimensions.
    /// Normalized coordinates survive capture resizing; disabling correction
    /// preserves the snapshot's output aspect without changing mouse mapping.
    pub fn resolve_with_scaler(
        &mut self,
        settings: ScaleSettings,
        capture: Option<(u32, u32)>,
        scaler_geometry: Option<ScalerGeometry>,
    ) -> Option<VideoGeometry> {
        let scaler_geometry = scaler_geometry.filter(|_| settings.aspect == AspectSelection::Auto);
        let source_dimensions = scaler_geometry
            .map(|geometry| geometry.source_dimensions)
            .or(self.latest);
        if let Some(capture) = capture
            && let Some(capture_aspect) = AspectRatio::new(capture.0, capture.1)
            && let Some(local) = settings.calculate(
                if scaler_geometry.is_some() {
                    source_dimensions.unwrap_or(capture)
                } else {
                    capture
                },
                source_dimensions.and_then(|(width, height)| AspectRatio::new(width, height)),
            )
            && let Some(transformation) = match scaler_geometry {
                Some(geometry) => match settings.mode {
                    ScaleMode::ScaleToAspect => Transformation::with_geometry(
                        geometry.mapping,
                        local.content_aspect_ratio(),
                    ),
                    ScaleMode::PreserveCaptureAspect => Transformation::with_display_aspect(
                        geometry.mapping,
                        local.content_aspect_ratio(),
                        AspectRatio::new(
                            geometry.output_dimensions.0,
                            geometry.output_dimensions.1,
                        )
                        .unwrap_or(capture_aspect)
                        .as_f64(),
                    ),
                },
                None => Some(local),
            }
        {
            if self.resolved.map(|geometry| geometry.transformation) != Some(transformation) {
                let (x, y, width, height) = transformation.abs_mouse_area().bounds();
                log::debug!(
                    "ABS mouse area (normalized): x={x}, y={y}, width={width}, height={height}"
                );
                log::debug!(
                    "Active mouse area (normalized): {:?}",
                    transformation.active_area().map(AbsMouseArea::bounds)
                );
            }
            self.resolved = Some(VideoGeometry {
                transformation,
                source_dimensions: source_dimensions.unwrap_or(capture),
            });
        }
        self.resolved
    }
}

/// Reduce a nonempty dimension pair to an exact aspect ratio.
pub(crate) fn aspect_ratio((width, height): (u32, u32)) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let (mut a, mut b) = (width, height);
    while b != 0 {
        (a, b) = (b, a % b);
    }
    Some((width / a, height / a))
}

/// Fit the intended aspect inside a window in Wayland logical coordinates.
/// Round down and center, leaving any odd extra pixel on the right or bottom.
/// Tiny windows use at least one pixel per dimension. None means empty dimensions
/// or a window too large for the signed Wayland/GStreamer rectangle API.
pub fn video_rectangle(window: (u32, u32), aspect: f64) -> Option<Rectangle> {
    let (window_width, window_height) = window;
    if window_width == 0 || window_height == 0 || !aspect.is_finite() || aspect <= 0.0 {
        return None;
    }
    let logical_width = i32::try_from(window_width).ok()?;
    let logical_height = i32::try_from(window_height).ok()?;
    let (width, height) = if f64::from(window_width) / f64::from(window_height) <= aspect {
        (
            logical_width,
            (f64::from(window_width) / aspect).max(1.0) as i32,
        )
    } else {
        (
            (f64::from(window_height) * aspect).max(1.0) as i32,
            logical_height,
        )
    };
    Rectangle::new(
        (logical_width - width) / 2,
        (logical_height - height) / 2,
        width,
        height,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::SignalState;
    use std::time::Instant;

    fn metadata(width: u16, height: u16) -> VideoMetadata {
        VideoMetadata {
            signal: SignalState::Present,
            width,
            height,
            fps: 0.0,
            pixel_clock_mhz: 0.0,
            last_updated: Instant::now(),
        }
    }

    fn scaler_geometry(
        source: (u16, u16),
        output_dimensions: (u32, u32),
        mapping: TargetGeometry,
    ) -> ScalerGeometry {
        ScalerGeometry {
            source_dimensions: (u32::from(source.0), u32::from(source.1)),
            output_dimensions,
            mapping,
        }
    }

    #[test]
    fn scaler_bars_and_cropping_share_target_mapping_across_capture_sizes() {
        let mut geometry = SourceGeometry::default();
        geometry.update(&metadata(1024, 768));
        for area in [
            AbsMouseArea::new(0.125, 0.0, 0.75, 1.0).unwrap(),
            AbsMouseArea::new(-0.125, -0.25, 1.25, 1.5).unwrap(),
        ] {
            let scaler = Some(scaler_geometry(
                (1024, 768),
                (1920, 1080),
                TargetGeometry::uncropped(area),
            ));
            for capture in [(1920, 1080), (1280, 720)] {
                let resolved = geometry
                    .resolve_with_scaler(ScaleSettings::default(), Some(capture), scaler)
                    .unwrap();
                assert_eq!(resolved.source_dimensions, (1024, 768));
                assert_eq!(resolved.transformation.abs_mouse_area(), area);
                let (_, _, width, height) = area.bounds();
                assert!(
                    (resolved.transformation.display_aspect() - (4.0 / 3.0) * height / width).abs()
                        < 1e-12
                );
                assert_eq!(
                    geometry.resolve_with_scaler(ScaleSettings::default(), None, scaler),
                    Some(resolved)
                );
            }
        }
    }

    #[test]
    fn follow_mode_switch_keeps_output_aspect_while_updating_source_and_mouse_area() {
        let mut geometry = SourceGeometry::default();
        for (source, area) in [
            ((1920, 1080), AbsMouseArea::WHOLE_FRAME),
            (
                (800, 600),
                AbsMouseArea::new(0.125, 0.0, 0.75, 1.0).unwrap(),
            ),
            ((1920, 1080), AbsMouseArea::WHOLE_FRAME),
        ] {
            geometry.update(&metadata(source.0, source.1));
            let resolved = geometry
                .resolve_with_scaler(
                    ScaleSettings::default(),
                    Some((1920, 1080)),
                    Some(scaler_geometry(
                        source,
                        (1920, 1080),
                        TargetGeometry::uncropped(area),
                    )),
                )
                .unwrap();
            assert_eq!(
                resolved.source_dimensions,
                (u32::from(source.0), u32::from(source.1))
            );
            assert_eq!(resolved.transformation.abs_mouse_area(), area);
            assert!((resolved.transformation.display_aspect() - 16.0 / 9.0).abs() < 1e-12);
        }
    }

    #[test]
    fn scale_checkbox_changes_stretched_scaler_presentation_without_changing_mouse_geometry() {
        let mut source = SourceGeometry::default();
        source.update(&metadata(1280, 1024));
        // User's DSC trace: 5:4 source deliberately stretched and shifted on a
        // 1920x1080 output, with no applicable overscan for this source mode.
        let stage = TargetGeometry::uncropped(
            AbsMouseArea::new(
                449.0 / 1920.0,
                464.0 / 1080.0,
                1395.0 / 1920.0,
                517.0 / 1080.0,
            )
            .unwrap(),
        );
        for mode in [
            ScaleMode::ScaleToAspect,
            ScaleMode::PreserveCaptureAspect,
            ScaleMode::ScaleToAspect,
            ScaleMode::PreserveCaptureAspect,
        ] {
            let resolved = source
                .resolve_with_scaler(
                    ScaleSettings {
                        mode,
                        ..ScaleSettings::default()
                    },
                    Some((1920, 1080)),
                    Some(scaler_geometry((1280, 1024), (1920, 1080), stage)),
                )
                .unwrap();
            assert_eq!(resolved.source_dimensions, (1280, 1024));
            assert_eq!(
                resolved.transformation.content_aspect_ratio(),
                AspectRatio::FIVE_FOUR
            );
            assert_eq!(resolved.transformation.abs_mouse_area(), stage.full_area);
            assert_eq!(resolved.transformation.visible_area(), stage.visible_area);
            assert_eq!(resolved.transformation.active_area(), stage.active_area());
            let expected = match mode {
                ScaleMode::ScaleToAspect => (515, 0, 889, 1080),
                ScaleMode::PreserveCaptureAspect => (0, 0, 1920, 1080),
            };
            assert_eq!(
                video_rectangle((1920, 1080), resolved.transformation.display_aspect())
                    .unwrap()
                    .bounds(),
                expected
            );
        }
    }

    #[test]
    fn unchecked_scaler_view_preserves_output_aspect_across_capture_sizes_and_retains_overscan() {
        let mut source = SourceGeometry::default();
        source.update(&metadata(1920, 1080));
        let settings = ScaleSettings {
            mode: ScaleMode::PreserveCaptureAspect,
            ..ScaleSettings::default()
        };
        let stage = TargetGeometry {
            full_area: AbsMouseArea::new(-1.0 / 18.0, -1.0 / 18.0, 10.0 / 9.0, 10.0 / 9.0).unwrap(),
            visible_area: AbsMouseArea::WHOLE_FRAME,
        };
        let scaler = Some(scaler_geometry((1920, 1080), (1920, 1080), stage));
        let mut previous = None;
        for capture in [(1920, 1080), (640, 480), (1280, 720)] {
            let resolved = source
                .resolve_with_scaler(settings, Some(capture), scaler)
                .unwrap();
            assert_eq!(resolved.transformation.display_aspect(), 16.0 / 9.0);
            assert_eq!(resolved.transformation.abs_mouse_area(), stage.full_area);
            assert_eq!(resolved.transformation.visible_area(), stage.visible_area);
            assert_eq!(resolved.transformation.active_area(), stage.active_area());
            if let Some(previous) = previous {
                assert_eq!(resolved, previous);
            }
            previous = Some(resolved);
            for unavailable in [None, Some((0, 1080)), Some((1920, 0))] {
                assert_eq!(
                    source.resolve_with_scaler(settings, unavailable, scaler),
                    Some(resolved)
                );
            }
        }
        let fallback = source
            .resolve_with_scaler(settings, Some((640, 480)), None)
            .unwrap();
        assert_eq!(fallback.transformation.display_aspect(), 4.0 / 3.0);
        assert_eq!(
            fallback.transformation.abs_mouse_area(),
            AbsMouseArea::new(0.0, 0.125, 1.0, 0.75).unwrap()
        );
    }

    #[test]
    fn explicit_aspects_bypass_scaler_mapping_in_both_scale_modes() {
        let mut geometry = SourceGeometry::default();
        geometry.update(&metadata(1280, 1024));
        for stage in [
            None,
            Some(TargetGeometry::uncropped(
                AbsMouseArea::new(0.1484375, 0.0, 0.703125, 1.0).unwrap(),
            )),
            Some(TargetGeometry {
                full_area: AbsMouseArea::new(-0.125, -0.25, 1.25, 1.5).unwrap(),
                visible_area: AbsMouseArea::new(0.25, 0.25, 0.5, 0.5).unwrap(),
            }),
        ] {
            for (aspect, expected_aspect, centered_area) in [
                (
                    AspectSelection::SixteenNine,
                    AspectRatio::SIXTEEN_NINE,
                    AbsMouseArea::WHOLE_FRAME,
                ),
                (
                    AspectSelection::FourThree,
                    AspectRatio::FOUR_THREE,
                    AbsMouseArea::new(0.125, 0.0, 0.75, 1.0).unwrap(),
                ),
                (
                    AspectSelection::FiveFour,
                    AspectRatio::FIVE_FOUR,
                    AbsMouseArea::new(0.1484375, 0.0, 0.703125, 1.0).unwrap(),
                ),
            ] {
                for mode in [ScaleMode::ScaleToAspect, ScaleMode::PreserveCaptureAspect] {
                    for capture in [(1920, 1080), (1280, 720)] {
                        let resolved = geometry
                            .resolve_with_scaler(
                                ScaleSettings { aspect, mode },
                                Some(capture),
                                stage.map(|mapping| {
                                    scaler_geometry((800, 600), (1280, 1024), mapping)
                                }),
                            )
                            .unwrap();
                        let (expected_area, display_aspect) = match mode {
                            ScaleMode::ScaleToAspect => {
                                (AbsMouseArea::WHOLE_FRAME, expected_aspect.as_f64())
                            }
                            ScaleMode::PreserveCaptureAspect => (centered_area, 16.0 / 9.0),
                        };
                        assert_eq!(resolved.source_dimensions, (1280, 1024));
                        assert_eq!(
                            resolved.transformation.content_aspect_ratio(),
                            expected_aspect
                        );
                        assert_eq!(resolved.transformation.abs_mouse_area(), expected_area);
                        assert_eq!(resolved.transformation.visible_area(), expected_area);
                        assert!(
                            (resolved.transformation.display_aspect() - display_aspect).abs()
                                < 1e-12
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn returning_to_auto_restores_scaler_mapping_in_both_scale_modes() {
        let mut geometry = SourceGeometry::default();
        geometry.update(&metadata(1280, 1024));
        let stage = AbsMouseArea::new(0.1484375, 0.0, 0.703125, 1.0).unwrap();
        let scaler = Some(scaler_geometry(
            (1280, 1024),
            (1920, 1080),
            TargetGeometry::uncropped(stage),
        ));
        for mode in [ScaleMode::ScaleToAspect, ScaleMode::PreserveCaptureAspect] {
            let auto = ScaleSettings {
                aspect: AspectSelection::Auto,
                mode,
            };
            let initial = geometry
                .resolve_with_scaler(auto, Some((1920, 1080)), scaler)
                .unwrap();
            let manual = geometry
                .resolve_with_scaler(
                    ScaleSettings {
                        aspect: AspectSelection::SixteenNine,
                        mode,
                    },
                    Some((1920, 1080)),
                    scaler,
                )
                .unwrap();
            assert_eq!(
                manual.transformation.abs_mouse_area(),
                AbsMouseArea::WHOLE_FRAME
            );
            assert_eq!(initial.transformation.abs_mouse_area(), stage);
            assert_eq!(
                initial.transformation.content_aspect_ratio(),
                AspectRatio::FIVE_FOUR
            );
            assert_eq!(
                geometry.resolve_with_scaler(auto, Some((1920, 1080)), scaler),
                Some(initial)
            );
        }
    }

    #[test]
    fn scaler_visibility_survives_capture_resizing_and_unavailable_geometry() {
        let mut source = SourceGeometry::default();
        source.update(&metadata(1920, 1080));
        let full_area = AbsMouseArea::new(0.2, 0.2, 0.6, 0.6).unwrap();
        for mode in [ScaleMode::ScaleToAspect, ScaleMode::PreserveCaptureAspect] {
            let settings = ScaleSettings {
                mode,
                ..ScaleSettings::default()
            };
            let mut previous: Option<VideoGeometry> = None;
            for visible_area in [full_area, AbsMouseArea::new(0.25, 0.25, 0.5, 0.5).unwrap()] {
                let stage = Some(scaler_geometry(
                    (1920, 1080),
                    (1920, 1080),
                    TargetGeometry {
                        full_area,
                        visible_area,
                    },
                ));
                let resolved = source
                    .resolve_with_scaler(settings, Some((1920, 1080)), stage)
                    .unwrap();
                assert_eq!(resolved.transformation.abs_mouse_area(), full_area);
                assert_eq!(resolved.transformation.visible_area(), visible_area);
                if let Some(previous) = previous {
                    assert_eq!(
                        resolved.transformation.display_aspect(),
                        previous.transformation.display_aspect()
                    );
                    assert_ne!(resolved.transformation, previous.transformation);
                }
                assert_eq!(
                    source.resolve_with_scaler(settings, Some((1280, 720)), stage),
                    Some(resolved)
                );
                for capture in [None, Some((0, 1080)), Some((1920, 0))] {
                    assert_eq!(
                        source.resolve_with_scaler(settings, capture, None),
                        Some(resolved)
                    );
                }
                previous = Some(resolved);
            }
        }
    }

    #[test]
    fn retains_dimension_pairs_independently_of_signal_and_other_metadata() {
        let mut geometry = SourceGeometry::default();
        assert_eq!(geometry.dimensions((1920, 1080)), (1920, 1080));
        geometry.update(&metadata(0, 0));
        assert_eq!(geometry.dimensions((1280, 720)), (1280, 720));
        geometry.update(&metadata(1024, 768));
        for (width, height) in [(0, 0), (640, 0), (0, 480)] {
            geometry.update(&VideoMetadata {
                signal: SignalState::Absent,
                ..metadata(width, height)
            });
            assert_eq!(geometry.dimensions((1920, 1080)), (1024, 768));
        }
        // Signal detection and timing fields do not decide whether dimensions
        // can be useful. The consumer retains no separate confirmed geometry.
        for signal in [SignalState::Absent, SignalState::Unsupported] {
            geometry.update(&VideoMetadata {
                signal,
                ..metadata(640, 480)
            });
            assert_eq!(geometry.dimensions((1920, 1080)), (640, 480));
        }
        geometry.update(&metadata(2560, 1440));
        assert_eq!(geometry.dimensions((1920, 1080)), (2560, 1440));
    }

    #[test]
    fn resolved_geometry_retains_a_complete_snapshot_until_capture_is_usable() {
        let mut source = SourceGeometry::default();
        let settings = ScaleSettings::default();
        assert_eq!(source.resolve(settings, None), None);
        assert_eq!(source.resolve(settings, Some((0, 1080))), None);
        let capture = source.resolve(settings, Some((1920, 1080))).unwrap();
        assert_eq!(capture, VideoGeometry::capture((1920, 1080)).unwrap());

        source.update(&metadata(800, 600));
        for dimensions in [None, Some((0, 1080)), Some((1920, 0))] {
            assert_eq!(source.resolve(settings, dimensions), Some(capture));
        }
        let corrected = source.resolve(settings, Some((1920, 1080))).unwrap();
        assert_eq!(corrected.source_dimensions, (800, 600));
        assert_eq!(
            corrected.transformation.content_aspect_ratio(),
            AspectRatio::FOUR_THREE
        );
        source.update(&metadata(0, 0));
        assert_eq!(
            source.resolve(settings, Some((3840, 2160))),
            Some(corrected)
        );
        assert_eq!(source.resolve(settings, None), Some(corrected));
    }

    #[test]
    fn presentation_settings_do_not_change_source_pixel_units() {
        let mut source = SourceGeometry::default();
        source.update(&metadata(800, 600));
        let geometry = source
            .resolve(
                ScaleSettings {
                    aspect: AspectSelection::SixteenNine,
                    mode: ScaleMode::PreserveCaptureAspect,
                },
                Some((1920, 1080)),
            )
            .unwrap();
        assert_eq!(geometry.source_dimensions, (800, 600));
        assert_eq!(
            geometry.transformation.content_aspect_ratio(),
            AspectRatio::SIXTEEN_NINE
        );
    }

    #[test]
    fn aspect_ratios_match_across_resolutions_without_float_rounding() {
        assert_eq!(aspect_ratio((1920, 1080)), Some((16, 9)));
        assert_eq!(aspect_ratio((1280, 720)), aspect_ratio((1920, 1080)));
        assert_eq!(aspect_ratio((1024, 768)), Some((4, 3)));
        assert_eq!(aspect_ratio((1080, 1920)), Some((9, 16)));
        assert_eq!(aspect_ratio((u32::MAX, u32::MAX)), Some((1, 1)));
        for dimensions in [(0, 0), (1920, 0), (0, 1080)] {
            assert_eq!(aspect_ratio(dimensions), None);
        }
    }

    #[test]
    fn fits_wide_tall_and_portrait_sources_without_cropping() {
        for (window, source, expected) in [
            ((1920, 1080), (3840, 2160), (0, 0, 1920, 1080)),
            ((1920, 1080), (1024, 768), (240, 0, 1440, 1080)),
            ((1024, 768), (1920, 1080), (0, 96, 1024, 576)),
            ((1920, 1080), (1080, 1920), (656, 0, 607, 1080)),
            ((1080, 1920), (1920, 1080), (0, 656, 1080, 607)),
            ((101, 100), (1, 1), (0, 0, 100, 100)),
        ] {
            let (x, y, width, height) = expected;
            assert_eq!(
                video_rectangle(window, f64::from(source.0) / f64::from(source.1)),
                Some(Rectangle::new(x, y, width, height).unwrap())
            );
        }
    }

    #[test]
    fn tiny_windows_and_extreme_aspects_stay_renderable() {
        for (window, source, expected) in [
            ((1, 1), (1920, 1080), (0, 0, 1, 1)),
            ((1, 20), (u32::MAX, 1), (0, 9, 1, 1)),
            ((20, 1), (1, u32::MAX), (9, 0, 1, 1)),
            (
                (i32::MAX as u32, i32::MAX as u32),
                (u32::MAX, u32::MAX),
                (0, 0, i32::MAX, i32::MAX),
            ),
        ] {
            let (x, y, width, height) = expected;
            assert_eq!(
                video_rectangle(window, f64::from(source.0) / f64::from(source.1)),
                Some(Rectangle::new(x, y, width, height).unwrap())
            );
        }
    }

    #[test]
    fn invalid_windows_and_aspects_have_no_rectangle() {
        for window in [(0, 1080), (1920, 0), (0, 0), (u32::MAX, 1), (1, u32::MAX)] {
            assert_eq!(video_rectangle(window, 16.0 / 9.0), None);
        }
        for aspect in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(video_rectangle((1920, 1080), aspect), None);
        }
    }

    #[test]
    fn finite_extreme_aspects_remain_inside_the_window() {
        for (aspect, expected) in [
            (f64::MAX, (0, 539, 1920, 1)),
            (f64::from_bits(1), (959, 0, 1, 1080)),
        ] {
            assert_eq!(
                video_rectangle((1920, 1080), aspect).unwrap().bounds(),
                expected
            );
        }
    }
}
