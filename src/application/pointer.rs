//! Pointer forwarding policy for the displayed image and confirmed native capture.

use super::{input_capture::CaptureId, ui_status::MouseStatus};
use crate::hid_input::{AbsolutePosition, ButtonState, InputEvent, MouseButton, RelativeMotion};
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
    Relative {
        capture: CaptureId,
        event: RelativeEvent,
    },
    Leave,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum RelativeEvent {
    Motion(RelativeMotion),
    Button {
        button: MouseButton,
        state: ButtonState,
    },
    Wheel {
        delta: f64,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Forwarding {
    #[default]
    Disabled,
    Absolute,
    Relative(CaptureId),
}

pub(super) struct Pointer {
    pub(super) status: MouseStatus,
    held: BTreeSet<MouseButton>,
    forwarding: Forwarding,
}

impl Default for Pointer {
    fn default() -> Self {
        Self {
            status: MouseStatus::Unavailable,
            held: BTreeSet::new(),
            forwarding: Forwarding::Disabled,
        }
    }
}

impl Pointer {
    pub(super) fn has_held_buttons(&self) -> bool {
        !self.held.is_empty()
    }

    pub(super) fn clear(&mut self) {
        self.held.clear();
        self.forwarding = Forwarding::Disabled;
        self.status = MouseStatus::Unavailable;
    }

    pub(super) fn cancel(&mut self) -> Vec<InputEvent> {
        self.status = MouseStatus::Unavailable;
        std::mem::take(&mut self.held)
            .into_iter()
            .map(|button| match self.forwarding {
                Forwarding::Relative(_) => InputEvent::RelativeButton {
                    button,
                    state: ButtonState::Released,
                },
                _ => InputEvent::AbsoluteButton {
                    button,
                    state: ButtonState::Released,
                },
            })
            .collect()
    }

    pub(super) fn select(&mut self, forwarding: Forwarding) -> Vec<InputEvent> {
        if self.forwarding == forwarding {
            return Vec::new();
        }
        let output = self.cancel();
        self.forwarding = forwarding;
        output
    }

    pub(super) fn handle(
        &mut self,
        event: PointerEvent,
        forwarding: Forwarding,
    ) -> Vec<InputEvent> {
        let mut output = self.select(forwarding);
        match (forwarding, event) {
            (_, PointerEvent::Leave) => output.extend(self.cancel()),
            (Forwarding::Relative(id), PointerEvent::Relative { capture, event })
                if id == capture =>
            {
                output.extend(self.relative(event));
            }
            (_, PointerEvent::Relative { .. }) => {} // Old capture input cannot affect current holds.
            (Forwarding::Absolute, event) => output.extend(self.absolute(event)),
            _ => {}
        }
        output
    }

    fn relative(&mut self, event: RelativeEvent) -> Vec<InputEvent> {
        match event {
            RelativeEvent::Motion(motion)
                if motion.dx.is_finite()
                    && motion.dy.is_finite()
                    && (motion.dx != 0.0 || motion.dy != 0.0) =>
            {
                vec![InputEvent::RelativeMotion(motion)]
            }
            RelativeEvent::Button { button, state } => {
                match state {
                    ButtonState::Pressed => {
                        self.held.insert(button);
                    }
                    ButtonState::Released => {
                        self.held.remove(&button);
                    }
                }
                vec![InputEvent::RelativeButton { button, state }]
            }
            RelativeEvent::Wheel { delta } if delta.is_finite() && delta != 0.0 => {
                vec![InputEvent::RelativeWheel { delta }]
            }
            _ => Vec::new(),
        }
    }

    fn absolute(&mut self, event: PointerEvent) -> Vec<InputEvent> {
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
            PointerEvent::Leave | PointerEvent::Relative { .. } => {} // Handled above.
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

    fn relative(event: RelativeEvent) -> PointerEvent {
        PointerEvent::Relative {
            capture: super::super::input_capture::Request::default().id,
            event,
        }
    }

    fn relative_forwarding() -> Forwarding {
        Forwarding::Relative(super::super::input_capture::Request::default().id)
    }

    #[test]
    fn relative_motion_keeps_fractional_unscaled_deltas_and_rejects_invalid_values() {
        let mut pointer = Pointer::default();
        let motion = RelativeMotion {
            dx: 0.25,
            dy: -2.75,
        };
        assert_eq!(
            pointer.handle(
                relative(RelativeEvent::Motion(motion)),
                relative_forwarding()
            ),
            vec![InputEvent::RelativeMotion(motion)]
        );
        assert_eq!(pointer.status, MouseStatus::Unavailable);
        for motion in [
            RelativeMotion {
                dx: f64::NAN,
                dy: 1.0,
            },
            RelativeMotion {
                dx: 1.0,
                dy: f64::INFINITY,
            },
            RelativeMotion { dx: 0.0, dy: 0.0 },
        ] {
            assert!(
                pointer
                    .handle(
                        relative(RelativeEvent::Motion(motion)),
                        relative_forwarding()
                    )
                    .is_empty()
            );
        }
    }

    #[test]
    fn relative_buttons_and_scroll_need_no_absolute_position_and_keep_their_interface() {
        let mut pointer = Pointer::default();
        for button in [MouseButton::Left, MouseButton::Middle, MouseButton::Right] {
            for state in [ButtonState::Pressed, ButtonState::Released] {
                assert_eq!(
                    pointer.handle(
                        relative(RelativeEvent::Button { button, state }),
                        relative_forwarding()
                    ),
                    vec![InputEvent::RelativeButton { button, state }]
                );
            }
        }
        for delta in [0.25, -0.5, 3.0] {
            assert_eq!(
                pointer.handle(
                    relative(RelativeEvent::Wheel { delta }),
                    relative_forwarding()
                ),
                vec![InputEvent::RelativeWheel { delta }]
            );
        }
        for delta in [0.0, f64::NAN, f64::INFINITY] {
            assert!(
                pointer
                    .handle(
                        relative(RelativeEvent::Wheel { delta }),
                        relative_forwarding()
                    )
                    .is_empty()
            );
        }
        assert!(pointer.cancel().is_empty());
    }

    #[test]
    fn interface_and_capture_changes_release_old_holds_without_transferring_them() {
        let mut pointer = Pointer::default();
        pointer.handle(
            button_event(MouseButton::Left, ButtonState::Pressed, Some((60.0, 45.0))),
            Forwarding::Absolute,
        );
        assert_eq!(
            pointer.select(relative_forwarding()),
            vec![InputEvent::AbsoluteButton {
                button: MouseButton::Left,
                state: ButtonState::Released
            }]
        );
        assert!(pointer.cancel().is_empty());
        pointer.handle(
            relative(RelativeEvent::Button {
                button: MouseButton::Right,
                state: ButtonState::Pressed,
            }),
            relative_forwarding(),
        );
        let mut capture = super::super::input_capture::Control::default();
        let new_id = capture
            .select(
                super::super::ui_status::InputMode::Relative,
                std::time::Instant::now(),
            )
            .unwrap()
            .id;
        assert_eq!(
            pointer.select(Forwarding::Relative(new_id)),
            vec![InputEvent::RelativeButton {
                button: MouseButton::Right,
                state: ButtonState::Released
            }]
        );
        assert!(pointer.select(Forwarding::Absolute).is_empty());
        assert!(pointer.cancel().is_empty());
    }

    #[test]
    fn stale_relative_or_absolute_events_cannot_release_current_relative_holds() {
        let mut pointer = Pointer::default();
        let mut capture = super::super::input_capture::Control::default();
        let id = capture
            .select(
                super::super::ui_status::InputMode::Relative,
                std::time::Instant::now(),
            )
            .unwrap()
            .id;
        let forwarding = Forwarding::Relative(id);
        pointer.handle(
            PointerEvent::Relative {
                capture: id,
                event: RelativeEvent::Button {
                    button: MouseButton::Left,
                    state: ButtonState::Pressed,
                },
            },
            forwarding,
        );
        for event in [
            relative(RelativeEvent::Button {
                button: MouseButton::Left,
                state: ButtonState::Released,
            }),
            relative(RelativeEvent::Motion(RelativeMotion { dx: 10.0, dy: 10.0 })),
            relative(RelativeEvent::Wheel { delta: 1.0 }),
            PointerEvent::Motion(location((60.0, 45.0))),
        ] {
            assert!(pointer.handle(event, forwarding).is_empty());
        }
        assert_eq!(
            pointer.select(Forwarding::Disabled),
            vec![InputEvent::RelativeButton {
                button: MouseButton::Left,
                state: ButtonState::Released
            }]
        );
        assert!(pointer.select(Forwarding::Disabled).is_empty());
        assert!(
            pointer
                .handle(
                    relative(RelativeEvent::Wheel { delta: 1.0 }),
                    Forwarding::Absolute
                )
                .is_empty()
        );
    }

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
                    pointer.handle(
                        button_event(button, state, Some(position)),
                        Forwarding::Absolute
                    ),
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
            Forwarding::Absolute,
        );
        assert_eq!(
            pointer.handle(
                PointerEvent::Motion(location((-100.0, 1000.0))),
                Forwarding::Absolute
            ),
            vec![InputEvent::AbsoluteMotion(AbsolutePosition {
                x: 0.0,
                y: 1.0
            })]
        );
        assert_eq!(
            pointer.handle(
                button_event(MouseButton::Left, ButtonState::Released, None),
                Forwarding::Absolute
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
                    Forwarding::Absolute
                )
                .is_empty()
        );
        pointer.handle(
            button_event(MouseButton::Left, ButtonState::Pressed, Some((60.0, 45.0))),
            Forwarding::Absolute,
        );
        assert!(
            pointer
                .handle(
                    button_event(MouseButton::Right, ButtonState::Pressed, outside),
                    Forwarding::Absolute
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
                    Forwarding::Absolute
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
        for (event, forwarding) in [
            (PointerEvent::Leave, Forwarding::Absolute),
            (
                PointerEvent::Motion(location((60.0, 45.0))),
                Forwarding::Disabled,
            ),
        ] {
            let mut pointer = Pointer::default();
            for button in [MouseButton::Left, MouseButton::Right] {
                pointer.handle(
                    button_event(button, ButtonState::Pressed, Some((60.0, 45.0))),
                    Forwarding::Absolute,
                );
            }
            assert_eq!(
                pointer.handle(event, forwarding),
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
            assert!(pointer.handle(event, forwarding).is_empty());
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
                    Forwarding::Absolute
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
                        Forwarding::Absolute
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
            Forwarding::Absolute,
        );
        pointer.clear();
        assert!(pointer.cancel().is_empty());
        assert_eq!(pointer.status, MouseStatus::Unavailable);
        assert_eq!(
            pointer.handle(
                PointerEvent::Motion(location((60.0, 45.0))),
                Forwarding::Absolute
            ),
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
