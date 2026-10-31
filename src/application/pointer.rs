//! Absolute pointer policy over the frontend's displayed video rectangle.

use super::ui_status::MouseStatus;
use crate::hid_input::{AbsolutePosition, ButtonState, InputEvent, MouseButton};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Location {
    pub(crate) position: (f64, f64),
    /// Logical coordinates; input and display use the same committed layout.
    pub(crate) rectangle: (i32, i32, i32, i32),
    pub(crate) dimensions: (u32, u32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum PointerEvent {
    Motion(Location),
    Button {
        location: Option<Location>,
        button: MouseButton,
        state: ButtonState,
    },
    Wheel {
        location: Location,
        delta: f64,
    },
    Leave,
}

pub(super) struct Pointer {
    pub(super) status: MouseStatus,
    held: BTreeSet<MouseButton>,
}

impl Default for Pointer {
    fn default() -> Self {
        Self {
            status: MouseStatus::Unavailable,
            held: BTreeSet::new(),
        }
    }
}

impl Pointer {
    pub(super) fn clear(&mut self) {
        self.held.clear();
        self.status = MouseStatus::Unavailable;
    }

    pub(super) fn cancel(&mut self) -> Vec<InputEvent> {
        self.status = MouseStatus::Unavailable;
        std::mem::take(&mut self.held)
            .into_iter()
            .map(|button| InputEvent::AbsoluteButton {
                button,
                state: ButtonState::Released,
            })
            .collect()
    }

    pub(super) fn handle(&mut self, event: PointerEvent, enabled: bool) -> Vec<InputEvent> {
        if !enabled || event == PointerEvent::Leave {
            return self.cancel();
        }
        let mut output = Vec::with_capacity(2);
        match event {
            PointerEvent::Motion(_) => {
                if let Some(position) = self.motion(event, true) {
                    output.push(InputEvent::AbsoluteMotion(position));
                }
            }
            PointerEvent::Button {
                location,
                button,
                state,
            } => {
                let was_held = self.held.contains(&button);
                // A new press must start inside the image even during another
                // button's drag. A release of an accepted press must never be lost.
                let valid_press = location.is_some_and(|location| {
                    normalize(location.position, location.rectangle).is_some()
                });
                if state == ButtonState::Pressed && !valid_press {
                    return output;
                }
                let position =
                    location.and_then(|location| self.motion(PointerEvent::Motion(location), true));
                if let Some(position) = position {
                    output.push(InputEvent::AbsoluteMotion(position));
                } else if !was_held || state == ButtonState::Pressed {
                    return output;
                }
                match state {
                    ButtonState::Pressed => {
                        self.held.insert(button);
                    }
                    ButtonState::Released => {
                        self.held.remove(&button);
                    }
                }
                output.push(InputEvent::AbsoluteButton { button, state });
            }
            PointerEvent::Wheel { location, delta } => {
                if !delta.is_finite() || delta == 0.0 {
                    return output;
                }
                // Scroll must be over the image; a drag does not admit wheel
                // input from the surrounding bars.
                if normalize(location.position, location.rectangle).is_none() {
                    return output;
                }
                if let Some(position) = self.motion(PointerEvent::Motion(location), true) {
                    output.push(InputEvent::AbsoluteMotion(position));
                    output.push(InputEvent::AbsoluteWheel { delta });
                }
            }
            PointerEvent::Leave => {} // Handled above.
        }
        output
    }

    fn motion(&mut self, event: PointerEvent, enabled: bool) -> Option<AbsolutePosition> {
        self.status = MouseStatus::Unavailable;
        if !enabled {
            return None;
        }
        let PointerEvent::Motion(Location {
            position,
            rectangle,
            dimensions,
        }) = event
        else {
            return None;
        };
        if dimensions.0 == 0 || dimensions.1 == 0 {
            return None;
        }
        let normalized = if self.held.is_empty() {
            normalize(position, rectangle)?
        } else {
            // During a drag, allow movement and the final release in the bars
            // or outside the window, clamped to the video edges.
            normalize_clamped(position, rectangle)?
        };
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

fn normalize_clamped(
    (x, y): (f64, f64),
    (left, top, width, height): (i32, i32, i32, i32),
) -> Option<AbsolutePosition> {
    if !x.is_finite() || !y.is_finite() || left < 0 || top < 0 || width <= 0 || height <= 0 {
        return None;
    }
    normalize(
        (
            x.clamp(f64::from(left), f64::from(left) + f64::from(width - 1)),
            y.clamp(f64::from(top), f64::from(top) + f64::from(height - 1)),
        ),
        (left, top, width, height),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn location(position: (f64, f64)) -> Location {
        Location {
            position,
            rectangle: (10, 20, 101, 51),
            dimensions: (1920, 1080),
        }
    }

    fn button_event(
        button: MouseButton,
        state: ButtonState,
        position: Option<(f64, f64)>,
    ) -> PointerEvent {
        PointerEvent::Button {
            button,
            state,
            location: position.map(location),
        }
    }

    #[test]
    fn every_button_sends_its_own_position_before_absolute_press_and_release() {
        for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            let mut pointer = Pointer::default();
            for (state, position, expected) in [
                (
                    ButtonState::Pressed,
                    (60.0, 45.0),
                    AbsolutePosition { x: 0.5, y: 0.5 },
                ),
                (
                    ButtonState::Released,
                    (110.0, 70.0),
                    AbsolutePosition { x: 1.0, y: 1.0 },
                ),
            ] {
                assert_eq!(
                    pointer.handle(button_event(button, state, Some(position)), true),
                    vec![
                        InputEvent::AbsoluteMotion(expected),
                        InputEvent::AbsoluteButton { button, state },
                    ]
                );
            }
            assert!(pointer.cancel().is_empty());
        }
    }

    #[test]
    fn drags_clamp_to_edges_and_releases_survive_missing_layout() {
        let mut pointer = Pointer::default();
        pointer.handle(
            button_event(MouseButton::Left, ButtonState::Pressed, Some((60.0, 45.0))),
            true,
        );
        assert_eq!(
            pointer.handle(PointerEvent::Motion(location((-100.0, 1000.0))), true),
            vec![InputEvent::AbsoluteMotion(AbsolutePosition {
                x: 0.0,
                y: 1.0
            })]
        );
        assert_eq!(
            pointer.handle(
                button_event(MouseButton::Left, ButtonState::Released, None),
                true
            ),
            vec![InputEvent::AbsoluteButton {
                button: MouseButton::Left,
                state: ButtonState::Released
            }]
        );
        assert!(pointer.cancel().is_empty());
    }

    #[test]
    fn new_presses_and_wheel_in_bars_are_rejected_even_during_a_drag() {
        let mut pointer = Pointer::default();
        let outside = Some((9.0, 45.0));
        assert!(
            pointer
                .handle(
                    button_event(MouseButton::Left, ButtonState::Pressed, outside),
                    true
                )
                .is_empty()
        );
        pointer.handle(
            button_event(MouseButton::Left, ButtonState::Pressed, Some((60.0, 45.0))),
            true,
        );
        assert!(
            pointer
                .handle(
                    button_event(MouseButton::Right, ButtonState::Pressed, outside),
                    true
                )
                .is_empty()
        );
        assert!(
            pointer
                .handle(
                    PointerEvent::Wheel {
                        location: location((9.0, 45.0)),
                        delta: 1.0
                    },
                    true
                )
                .is_empty()
        );
        assert_eq!(
            pointer.cancel(),
            vec![InputEvent::AbsoluteButton {
                button: MouseButton::Left,
                state: ButtonState::Released,
            }]
        );
    }

    #[test]
    fn leaving_or_disabling_releases_only_absolute_holds_once() {
        for (event, enabled) in [
            (PointerEvent::Leave, true),
            (PointerEvent::Motion(location((60.0, 45.0))), false),
        ] {
            let mut pointer = Pointer::default();
            for button in [MouseButton::Left, MouseButton::Right] {
                pointer.handle(
                    button_event(button, ButtonState::Pressed, Some((60.0, 45.0))),
                    true,
                );
            }
            assert_eq!(
                pointer.handle(event, enabled),
                vec![
                    InputEvent::AbsoluteButton {
                        button: MouseButton::Left,
                        state: ButtonState::Released
                    },
                    InputEvent::AbsoluteButton {
                        button: MouseButton::Right,
                        state: ButtonState::Released
                    },
                ]
            );
            assert_eq!(pointer.status, MouseStatus::Unavailable);
            assert!(pointer.handle(event, enabled).is_empty());
        }
    }

    #[test]
    fn wheel_keeps_fractional_steps_and_sends_position_before_absolute_wheel() {
        let mut pointer = Pointer::default();
        for delta in [0.5, -0.25, 3.0] {
            assert_eq!(
                pointer.handle(
                    PointerEvent::Wheel {
                        location: location((60.0, 45.0)),
                        delta
                    },
                    true
                ),
                vec![
                    InputEvent::AbsoluteMotion(AbsolutePosition { x: 0.5, y: 0.5 }),
                    InputEvent::AbsoluteWheel { delta },
                ]
            );
        }
        for delta in [0.0, f64::NAN, f64::INFINITY] {
            assert!(
                pointer
                    .handle(
                        PointerEvent::Wheel {
                            location: location((60.0, 45.0)),
                            delta
                        },
                        true
                    )
                    .is_empty()
            );
        }
    }

    #[test]
    fn clearing_a_failed_connection_does_not_replay_old_buttons() {
        let mut pointer = Pointer::default();
        pointer.handle(
            button_event(MouseButton::Left, ButtonState::Pressed, Some((60.0, 45.0))),
            true,
        );
        pointer.clear();
        assert!(pointer.cancel().is_empty());
        assert_eq!(pointer.status, MouseStatus::Unavailable);
        assert_eq!(
            pointer.handle(PointerEvent::Motion(location((60.0, 45.0))), true),
            vec![InputEvent::AbsoluteMotion(AbsolutePosition {
                x: 0.5,
                y: 0.5
            })]
        );
    }

    fn motion(position: (f64, f64), rectangle: (i32, i32, i32, i32)) -> PointerEvent {
        PointerEvent::Motion(Location {
            position,
            rectangle,
            dimensions: (1920, 1080),
        })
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
                    PointerEvent::Motion(Location {
                        position: (0.0, 0.0),
                        rectangle: (0, 0, 10, 10),
                        dimensions,
                    }),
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
