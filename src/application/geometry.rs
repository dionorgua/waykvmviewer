//! Source geometry retention and logical video layout, without device or UI I/O.

use crate::hardware::VideoMetadata;
use wayland_video::Rectangle;

/// Application-owned fallback dimensions, independent of connection and signal.
#[derive(Debug, Default)]
pub struct SourceGeometry {
    latest: Option<(u32, u32)>,
}

impl SourceGeometry {
    /// Accept dimensions together; unavailable values leave the previous pair.
    pub fn update(&mut self, metadata: &VideoMetadata) {
        if metadata.width != 0 && metadata.height != 0 {
            let dimensions = (u32::from(metadata.width), u32::from(metadata.height));
            if self.latest != Some(dimensions) {
                let (width, height) = dimensions;
                if let Some((old_width, old_height)) = self.latest {
                    log::info!(
                        "HDMI source resolution: {old_width}x{old_height} -> {width}x{height}"
                    );
                } else {
                    log::info!("HDMI source resolution: {width}x{height}");
                }
                self.latest = Some(dimensions);
            }
        }
    }

    pub fn dimensions(&self, capture: (u32, u32)) -> (u32, u32) {
        self.latest.unwrap_or(capture)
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
pub fn video_rectangle(window: (u32, u32), source: (u32, u32)) -> Option<Rectangle> {
    let (window_width, window_height) = window;
    let (source_width, source_height) = source;
    if window_width == 0 || window_height == 0 || source_width == 0 || source_height == 0 {
        return None;
    }
    let logical_width = i32::try_from(window_width).ok()?;
    let logical_height = i32::try_from(window_height).ok()?;
    // Products of two u32 dimensions fit u64, including extreme source aspects.
    let width_product = u64::from(window_width) * u64::from(source_height);
    let height_product = u64::from(window_height) * u64::from(source_width);
    let (width, height) = if width_product <= height_product {
        (
            logical_width,
            i32::try_from((width_product / u64::from(source_width)).max(1)).ok()?,
        )
    } else {
        (
            i32::try_from((height_product / u64::from(source_height)).max(1)).ok()?,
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
                video_rectangle(window, source),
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
                video_rectangle(window, source),
                Some(Rectangle::new(x, y, width, height).unwrap())
            );
        }
    }

    #[test]
    fn empty_or_unrepresentable_windows_and_empty_sources_have_no_rectangle() {
        for window in [(0, 1080), (1920, 0), (0, 0), (u32::MAX, 1), (1, u32::MAX)] {
            assert_eq!(video_rectangle(window, (1920, 1080)), None);
        }
        for source in [(0, 1080), (1920, 0), (0, 0)] {
            assert_eq!(video_rectangle((1920, 1080), source), None);
        }
    }
}
