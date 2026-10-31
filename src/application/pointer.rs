//! Absolute motion policy over the frontend's displayed video rectangle.

use super::ui_status::MouseStatus;
use crate::hid_input::AbsolutePosition;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PointerEvent {
    Motion {
        position: (f64, f64),
        /// Logical coordinates; input and display use the same committed layout.
        rectangle: (i32, i32, i32, i32),
        dimensions: (u32, u32),
    },
    Leave,
}

pub(super) struct Pointer {
    pub(super) status: MouseStatus,
}

impl Default for Pointer {
    fn default() -> Self {
        Self {
            status: MouseStatus::Unavailable,
        }
    }
}

impl Pointer {
    pub(super) fn motion(
        &mut self,
        event: PointerEvent,
        enabled: bool,
    ) -> Option<AbsolutePosition> {
        self.status = MouseStatus::Unavailable;
        if !enabled {
            return None;
        }
        let PointerEvent::Motion {
            position,
            rectangle,
            dimensions,
        } = event
        else {
            return None;
        };
        if dimensions.0 == 0 || dimensions.1 == 0 {
            return None;
        }
        let normalized = normalize(position, rectangle)?;
        self.status = MouseStatus::Absolute {
            x: (normalized.x * f64::from(dimensions.0 - 1)).round() as u32,
            y: (normalized.y * f64::from(dimensions.1 - 1)).round() as u32,
        };
        Some(normalized)
    }
}

fn normalize(
    (x, y): (f64, f64),
    (left, top, width, height): (i32, i32, i32, i32),
) -> Option<AbsolutePosition> {
    if !x.is_finite() || !y.is_finite() || left < 0 || top < 0 || width <= 0 || height <= 0 {
        return None;
    }
    let x = x - f64::from(left);
    let y = y - f64::from(top);
    if x < 0.0 || y < 0.0 || x >= f64::from(width) || y >= f64::from(height) {
        return None;
    }
    // Logical pixel endpoints reach the full TARGET range, including tiny areas.
    Some(AbsolutePosition {
        x: (x / f64::from((width - 1).max(1))).min(1.0),
        y: (y / f64::from((height - 1).max(1))).min(1.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn motion(position: (f64, f64), rectangle: (i32, i32, i32, i32)) -> PointerEvent {
        PointerEvent::Motion {
            position,
            rectangle,
            dimensions: (1920, 1080),
        }
    }

    #[test]
    fn maps_display_endpoints_and_source_pixel_coordinates_without_scale_conversion() {
        let mut pointer = Pointer::default();
        let rectangle = (240, 0, 1440, 1080);
        assert_eq!(
            pointer.motion(motion((240.0, 0.0), rectangle), true),
            Some(AbsolutePosition { x: 0.0, y: 0.0 })
        );
        assert_eq!(pointer.status, MouseStatus::Absolute { x: 0, y: 0 });
        assert_eq!(
            pointer.motion(motion((1679.0, 1079.0), rectangle), true),
            Some(AbsolutePosition { x: 1.0, y: 1.0 })
        );
        assert_eq!(pointer.status, MouseStatus::Absolute { x: 1919, y: 1079 });
        for rectangle in [(10, 20, 101, 51), (10, 20, 201, 101)] {
            let (x, y, width, height) = rectangle;
            let center = (
                f64::from(x) + f64::from(width - 1) / 2.0,
                f64::from(y) + f64::from(height - 1) / 2.0,
            );
            assert_eq!(
                pointer.motion(motion(center, rectangle), true),
                Some(AbsolutePosition { x: 0.5, y: 0.5 })
            );
            assert_eq!(pointer.status, MouseStatus::Absolute { x: 960, y: 540 });
        }
    }

    #[test]
    fn ignores_bars_invalid_positions_empty_dimensions_and_empty_rectangles() {
        let mut pointer = Pointer::default();
        for position in [
            (239.9, 1.0),
            (1680.0, 1.0),
            (300.0, -0.1),
            (300.0, 1080.0),
            (f64::NAN, 20.0),
            (300.0, f64::INFINITY),
        ] {
            assert_eq!(
                pointer.motion(motion(position, (240, 0, 1440, 1080)), true),
                None
            );
            assert_eq!(pointer.status, MouseStatus::Unavailable);
        }
        for rectangle in [
            (0, 0, 0, 10),
            (0, 0, 10, 0),
            (0, 0, -1, 10),
            (-1, 0, 10, 10),
        ] {
            assert_eq!(pointer.motion(motion((0.0, 0.0), rectangle), true), None);
        }
        for dimensions in [(0, 1080), (1920, 0)] {
            assert_eq!(
                pointer.motion(
                    PointerEvent::Motion {
                        position: (0.0, 0.0),
                        rectangle: (0, 0, 10, 10),
                        dimensions,
                    },
                    true
                ),
                None
            );
        }
        assert_eq!(
            pointer.motion(motion((0.0, 0.0), (0, 0, 1, 1)), true),
            Some(AbsolutePosition { x: 0.0, y: 0.0 })
        );
    }

    #[test]
    fn disabled_motion_and_leave_clear_status_without_replaying_previous_positions() {
        let mut pointer = Pointer::default();
        let event = motion((50.0, 50.0), (0, 0, 101, 101));
        assert!(pointer.motion(event, true).is_some());
        assert_eq!(pointer.motion(PointerEvent::Leave, true), None);
        assert_eq!(pointer.status, MouseStatus::Unavailable);
        assert_eq!(pointer.motion(event, false), None);
        assert_eq!(pointer.status, MouseStatus::Unavailable);
        assert_eq!(pointer.motion(PointerEvent::Leave, true), None);
        assert!(pointer.motion(event, true).is_some());
    }
}
