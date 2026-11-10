//! DSC crop-then-place geometry, independent of device I/O.

use crate::{
    hardware::{
        extron_sis::{Image, Overscan},
        scaler::{ScalerDimensions, ScalerOutputTiming},
    },
    video_geometry::{NormalizedRect, TargetGeometry},
};

const SMPTE_DIMENSIONS: [(u16, u16); 5] = [
    (720, 480),
    (720, 576),
    (1280, 720),
    (1920, 1080),
    (2048, 1080),
];

struct InputSampling {
    full_dimensions: ScalerDimensions,
    crop: Option<f64>,
}

fn cropped_sampling_matches(sampled: ScalerDimensions, full: (u16, u16), remaining: u32) -> bool {
    // Allow integer rounding of the cropped sampling counts, not arbitrary RGB
    // sampling changes. Compare in hundredths of a pixel without float rounding.
    (u32::from(sampled.width) * 100).abs_diff(u32::from(full.0) * remaining) <= 100
        && (u32::from(sampled.height) * 100).abs_diff(u32::from(full.1) * remaining) <= 100
}

fn input_sampling(sampled: ScalerDimensions, overscan: Option<Overscan>) -> InputSampling {
    let remaining = overscan.map(|mode| match mode {
        Overscan::None => 100,
        Overscan::Percent2_5 => 95,
        Overscan::Percent5 => 90,
    });
    let crop = remaining.map(|remaining| f64::from(100 - remaining) / 200.0);
    if let Some(remaining @ (90 | 95)) = remaining
        && let Some(&(width, height)) = SMPTE_DIMENSIONS
            .iter()
            .find(|&&full| cropped_sampling_matches(sampled, full, remaining))
    {
        // Measured on DSC 301 HD: 1080p with 5% per side returns APIX=1728,
        // ALIN=972. Those are the remaining source, not a new TARGET mode.
        return InputSampling {
            full_dimensions: ScalerDimensions { width, height },
            crop,
        };
    }
    let applicable = SMPTE_DIMENSIONS.contains(&(sampled.width, sampled.height))
        || (remaining.is_none()
            && [90, 95].into_iter().any(|remaining| {
                SMPTE_DIMENSIONS
                    .iter()
                    .any(|&full| cropped_sampling_matches(sampled, full, remaining))
            }));
    InputSampling {
        full_dimensions: sampled,
        crop: if applicable { crop } else { Some(0.0) },
    }
}

/// Restore the full TARGET size when sampling matches a known overscanned mode.
/// Otherwise retain the reported sampling size as the existing best effort.
pub(super) fn source_dimensions(
    sampled: Option<ScalerDimensions>,
    overscan: Option<Overscan>,
) -> Option<ScalerDimensions> {
    let sampled = sampled.filter(|d| d.width > 0 && d.height > 0)?;
    Some(input_sampling(sampled, overscan).full_dimensions)
}

pub(super) fn target_geometry(
    input: Option<ScalerDimensions>,
    output: Option<ScalerOutputTiming>,
    image: Option<Image>,
    overscan: Option<Overscan>,
) -> Option<TargetGeometry> {
    let input = input?;
    let output = output?.dimensions;
    let image = image?;
    if input.width == 0 || input.height == 0 || output.width == 0 || output.height == 0 {
        return None;
    }
    let crop = input_sampling(input, overscan).crop?;
    // XIMG places the remaining source AFTER overscan. Do not fit Fill/Follow
    // again, and do not clip the virtual full desktop to either XIMG or output.
    let (x, y, width, height) = (
        f64::from(image.x) / f64::from(output.width),
        f64::from(image.y) / f64::from(output.height),
        f64::from(image.width) / f64::from(output.width),
        f64::from(image.height) / f64::from(output.height),
    );
    let visible_area = NormalizedRect::new(x, y, width, height)?;
    let full_width = width / (1.0 - 2.0 * crop);
    let full_height = height / (1.0 - 2.0 * crop);
    let full_area = NormalizedRect::new(
        x - crop * full_width,
        y - crop * full_height,
        full_width,
        full_height,
    )?;
    Some(TargetGeometry {
        full_area,
        visible_area,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const HD: ScalerDimensions = ScalerDimensions {
        width: 1920,
        height: 1080,
    };
    const OUTPUT: ScalerOutputTiming = ScalerOutputTiming {
        dimensions: HD,
        rate_hundredths_hz: 6000,
        interlaced: false,
    };
    const FULL_IMAGE: Image = Image {
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
    };

    fn assert_area(actual: NormalizedRect, expected: (f64, f64, f64, f64)) {
        let actual = actual.bounds();
        for (actual, expected) in [
            (actual.0, expected.0),
            (actual.1, expected.1),
            (actual.2, expected.2),
            (actual.3, expected.3),
        ] {
            assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
        }
    }

    #[test]
    fn ximg_is_authoritative_for_bars_shift_stretch_rounding_and_offscreen_images() {
        for (image, expected) in [
            (FULL_IMAGE, (0.0, 0.0, 1.0, 1.0)),
            (
                Image {
                    x: 240,
                    y: 0,
                    width: 1440,
                    height: 1080,
                },
                (0.125, 0.0, 0.75, 1.0),
            ),
            (
                Image {
                    x: -240,
                    y: -270,
                    width: 2400,
                    height: 1620,
                },
                (-0.125, -0.25, 1.25, 1.5),
            ),
            (
                Image {
                    x: 480,
                    y: 270,
                    width: 960,
                    height: 540,
                },
                (0.25, 0.25, 0.5, 0.5),
            ),
            (
                Image {
                    x: 241,
                    y: 11,
                    width: 1439,
                    height: 1079,
                },
                (
                    241.0 / 1920.0,
                    11.0 / 1080.0,
                    1439.0 / 1920.0,
                    1079.0 / 1080.0,
                ),
            ),
            (
                Image {
                    x: 1920,
                    ..FULL_IMAGE
                },
                (1.0, 0.0, 1.0, 1.0),
            ),
        ] {
            let geometry =
                target_geometry(Some(HD), Some(OUTPUT), Some(image), Some(Overscan::None)).unwrap();
            assert_area(geometry.full_area, expected);
            assert_area(geometry.visible_area, expected);
        }
    }

    #[test]
    fn overscan_crops_each_side_before_stretching_the_remainder_into_ximg() {
        for (mode, expected) in [
            (Overscan::None, (0.25, 0.25, 0.5, 0.5)),
            (
                Overscan::Percent2_5,
                (9.0 / 38.0, 9.0 / 38.0, 10.0 / 19.0, 10.0 / 19.0),
            ),
            (
                Overscan::Percent5,
                (2.0 / 9.0, 2.0 / 9.0, 5.0 / 9.0, 5.0 / 9.0),
            ),
        ] {
            let image = Image {
                x: 480,
                y: 270,
                width: 960,
                height: 540,
            };
            let geometry =
                target_geometry(Some(HD), Some(OUTPUT), Some(image), Some(mode)).unwrap();
            assert_area(geometry.full_area, expected);
            assert_area(geometry.visible_area, (0.25, 0.25, 0.5, 0.5));
            assert_area(geometry.active_area().unwrap(), (0.25, 0.25, 0.5, 0.5));
        }
    }

    #[test]
    fn offscreen_ximg_and_overscan_preserve_both_kinds_of_crop() {
        let image = Image {
            x: -192,
            y: 216,
            width: 960,
            height: 1080,
        };
        let geometry = target_geometry(
            Some(HD),
            Some(OUTPUT),
            Some(image),
            Some(Overscan::Percent5),
        )
        .unwrap();
        assert_area(
            geometry.full_area,
            (-23.0 / 180.0, 13.0 / 90.0, 5.0 / 9.0, 10.0 / 9.0),
        );
        assert_area(geometry.visible_area, (-0.1, 0.2, 0.5, 1.0));
        assert_area(geometry.active_area().unwrap(), (0.0, 0.2, 0.4, 0.8));
    }

    #[test]
    fn stored_overscan_only_applies_to_smpte_input_dimensions() {
        for (input, cropped) in [
            ((720, 480), true),
            ((720, 576), true),
            ((1280, 720), true),
            ((1920, 1080), true),
            ((2048, 1080), true),
            ((640, 480), false),
            ((800, 600), false),
            ((1280, 1024), false),
            ((1920, 1200), false),
        ] {
            let input = Some(ScalerDimensions {
                width: input.0,
                height: input.1,
            });
            let geometry = target_geometry(
                input,
                Some(OUTPUT),
                Some(FULL_IMAGE),
                Some(Overscan::Percent5),
            )
            .unwrap();
            assert_area(geometry.visible_area, (0.0, 0.0, 1.0, 1.0));
            if cropped {
                assert_area(
                    geometry.full_area,
                    (-1.0 / 18.0, -1.0 / 18.0, 10.0 / 9.0, 10.0 / 9.0),
                );
            } else {
                assert_eq!(
                    geometry,
                    TargetGeometry::uncropped(NormalizedRect::WHOLE_FRAME)
                );
                // An inapplicable setting need not be known to resolve geometry.
                assert_eq!(
                    target_geometry(input, Some(OUTPUT), Some(FULL_IMAGE), None),
                    Some(geometry)
                );
            }
        }
    }

    #[test]
    fn cropped_sampling_counts_restore_smpte_source_dimensions_and_overscan() {
        for (sampled, mode, source) in [
            ((1728, 972), Overscan::Percent5, (1920, 1080)),
            ((1824, 1026), Overscan::Percent2_5, (1920, 1080)),
            ((1152, 648), Overscan::Percent5, (1280, 720)),
            ((1216, 684), Overscan::Percent2_5, (1280, 720)),
            ((648, 432), Overscan::Percent5, (720, 480)),
            ((684, 547), Overscan::Percent2_5, (720, 576)),
            ((1843, 972), Overscan::Percent5, (2048, 1080)),
        ] {
            let sampled = Some(ScalerDimensions {
                width: sampled.0,
                height: sampled.1,
            });
            assert_eq!(
                source_dimensions(sampled, Some(mode)),
                Some(ScalerDimensions {
                    width: source.0,
                    height: source.1
                })
            );
            let restored =
                target_geometry(sampled, Some(OUTPUT), Some(FULL_IMAGE), Some(mode)).unwrap();
            let native = target_geometry(
                Some(ScalerDimensions {
                    width: source.0,
                    height: source.1,
                }),
                Some(OUTPUT),
                Some(FULL_IMAGE),
                Some(mode),
            )
            .unwrap();
            assert_eq!(restored, native);
            assert!(target_geometry(sampled, Some(OUTPUT), Some(FULL_IMAGE), None).is_none());
        }
        // A different crop percentage or substantially adjusted sampling must
        // not turn a nonstandard source into a guessed SMPTE mode.
        let adjusted = Some(ScalerDimensions {
            width: 1720,
            height: 970,
        });
        assert_eq!(
            source_dimensions(adjusted, Some(Overscan::Percent5)),
            adjusted
        );
        let different_mode = Some(ScalerDimensions {
            width: 1728,
            height: 972,
        });
        assert_eq!(
            source_dimensions(different_mode, Some(Overscan::Percent2_5)),
            different_mode
        );
    }

    #[test]
    fn incomplete_or_empty_geometry_remains_unavailable() {
        for (input, output, image, overscan) in [
            (None, Some(OUTPUT), Some(FULL_IMAGE), Some(Overscan::None)),
            (Some(HD), None, Some(FULL_IMAGE), Some(Overscan::None)),
            (Some(HD), Some(OUTPUT), None, Some(Overscan::None)),
            (Some(HD), Some(OUTPUT), Some(FULL_IMAGE), None),
            (
                Some(ScalerDimensions { width: 0, ..HD }),
                Some(OUTPUT),
                Some(FULL_IMAGE),
                Some(Overscan::None),
            ),
            (
                Some(HD),
                Some(ScalerOutputTiming {
                    dimensions: ScalerDimensions { height: 0, ..HD },
                    ..OUTPUT
                }),
                Some(FULL_IMAGE),
                Some(Overscan::None),
            ),
            (
                Some(HD),
                Some(OUTPUT),
                Some(Image {
                    width: 0,
                    ..FULL_IMAGE
                }),
                Some(Overscan::None),
            ),
            (
                Some(HD),
                Some(OUTPUT),
                Some(Image {
                    height: 0,
                    ..FULL_IMAGE
                }),
                Some(Overscan::None),
            ),
        ] {
            assert_eq!(target_geometry(input, output, image, overscan), None);
        }
    }
}
