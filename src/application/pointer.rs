//! Pointer forwarding policy for the displayed image and confirmed native capture.

use super::{
    geometry::VideoGeometry, input_capture::CaptureId, relative_mouse::MotionScale,
    ui_status::MouseStatus,
};
use crate::hid_input::{AbsolutePosition, ButtonState, InputEvent, MouseButton, RelativeMotion};
use crate::video_geometry::Viewport;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use wayland_video::Rectangle;

/// One committed display/input layout snapshot. Keeping these together prevents
/// pointer events from combining a rectangle, geometry, or zoom from different states.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Layout {
    pub(crate) rectangle: Rectangle,
    pub(crate) geometry: VideoGeometry,
    pub(crate) viewport: Viewport,
}

impl Layout {
    pub(crate) fn location(self, position: (f64, f64)) -> Location {
        Location {
            position,
            rectangle: self.rectangle.bounds(),
            geometry: self.geometry,
            viewport: self.viewport,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Location {
    pub(crate) position: (f64, f64),
    /// Logical coordinates; input and display use the same committed layout.
    pub(crate) rectangle: (i32, i32, i32, i32),
    /// Geometry copied with the committed rectangle, never read from later state.
    pub(crate) geometry: VideoGeometry,
    /// Presentation crop copied with the same committed layout.
    pub(crate) viewport: Viewport,
}

#[derive(Clone, Copy)]
enum BoundsPolicy {
    Inside,
    Clamp,
}

impl Location {
    /// Share the exact active-area hit test with host cursor visibility.
    pub(crate) fn is_in_target_area(self) -> bool {
        self.absolute_position(BoundsPolicy::Inside).is_some()
    }

    /// Normalized pointer position within the displayed video rectangle.
    pub(crate) fn view_point(self) -> Option<(f64, f64)> {
        let (left, top, width, height) = self.rectangle;
        if width <= 0 || height <= 0 || !self.position.0.is_finite() || !self.position.1.is_finite()
        {
            return None;
        }
        let x = (self.position.0 - f64::from(left)) / f64::from(width);
        let y = (self.position.1 - f64::from(top)) / f64::from(height);
        ((0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)).then_some((x, y))
    }

    fn virtual_frame(self) -> Option<(f64, f64, f64, f64)> {
        let (left, top, width, height) = self.rectangle;
        if left < 0 || top < 0 || width <= 0 || height <= 0 {
            return None;
        }
        let (cx, cy, cw, ch) = self.viewport.crop().bounds();
        if !(cw > 0.0 && ch > 0.0 && cw.is_finite() && ch.is_finite()) {
            return None;
        }
        let frame_width = f64::from(width) / cw;
        let frame_height = f64::from(height) / ch;
        let frame_left = f64::from(left) - cx * frame_width;
        let frame_top = f64::from(top) - cy * frame_height;
        Some((frame_left, frame_top, frame_width, frame_height))
    }

    fn absolute_position(self, policy: BoundsPolicy) -> Option<AbsolutePosition> {
        let (left, top, width, height) = self.virtual_frame()?;
        let (x, y, area_width, area_height) =
            self.geometry.transformation.abs_mouse_area().bounds();
        let visible = self
            .geometry
            .transformation
            .active_area()?
            .intersection(self.viewport.crop())?;
        let (visible_x, visible_y, visible_width, visible_height) = visible.bounds();
        Some(AbsolutePosition {
            x: map_axis(
                self.position.0,
                (left, width),
                (x, area_width),
                (visible_x, visible_width),
                policy,
            )?,
            y: map_axis(
                self.position.1,
                (top, height),
                (y, area_height),
                (visible_y, visible_height),
                policy,
            )?,
        })
    }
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
    motion_scale: MotionScale,
    /// Shared Windows 98 absolute-HID workaround flag, also held by the HID
    /// transport so the two stay in sync across the worker boundary.
    win98_flag: Arc<AtomicBool>,
}

impl Default for Pointer {
    fn default() -> Self {
        Self {
            status: MouseStatus::Unavailable,
            held: BTreeSet::new(),
            forwarding: Forwarding::Disabled,
            motion_scale: MotionScale::ONE,
            win98_flag: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Pointer {
    pub(super) fn set_motion_scale(&mut self, scale: MotionScale) {
        self.motion_scale = scale;
    }

    pub(super) fn set_win98_workaround(&mut self, flag: Arc<AtomicBool>) {
        self.win98_flag = flag;
    }

    pub(super) fn win98_workaround(&self) -> bool {
        self.win98_flag.load(Ordering::Relaxed)
    }

    pub(super) fn toggle_win98_workaround(&mut self) {
        let enabled = !self.win98_workaround();
        self.win98_flag.store(enabled, Ordering::Relaxed);
    }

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
                vec![InputEvent::RelativeMotion(self.motion_scale.apply(motion))]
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
                if state == ButtonState::Released && !was_held {
                    return output;
                }
                // A new press must start inside the image even during another
                // button's drag. A release of an accepted press must never be lost.
                let valid_press = location.is_some_and(Location::is_in_target_area);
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
                if !location.is_in_target_area() {
                    return output;
                }
                // Keep the OSD position current regardless of routing.
                let position = self.motion(PointerEvent::Motion(location), true);
                if self.win98_workaround() {
                    // Windows 98's absolute HID parser ignores the wheel, so
                    // route scrolling through the relative interface. A relative
                    // report carries no position; the last absolute motion has
                    // already placed the target cursor.
                    output.push(InputEvent::RelativeWheel { delta });
                } else if let Some(position) = position {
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
        let PointerEvent::Motion(location) = event else {
            return None;
        };
        let policy = if self.held.is_empty() {
            BoundsPolicy::Inside
        } else {
            BoundsPolicy::Clamp
        };
        let normalized = location.absolute_position(policy)?;
        let dimensions = location.geometry.source_dimensions;
        if dimensions.0 != 0 && dimensions.1 != 0 {
            self.status = MouseStatus::Absolute {
                x: (normalized.x * f64::from(dimensions.0 - 1)).round() as u32,
                y: (normalized.y * f64::from(dimensions.1 - 1)).round() as u32,
            };
        }
        Some(normalized)
    }
}

/// Apply normalized ABS geometry in logical coordinates. The area describes pixel
/// extents; its first/last logical pixels span the full TARGET range, as before.
fn map_axis(
    position: f64,
    (frame_start, frame_length): (f64, f64),
    (area_offset, area_length): (f64, f64),
    (visible_offset, visible_length): (f64, f64),
    policy: BoundsPolicy,
) -> Option<f64> {
    if !position.is_finite()
        || !frame_start.is_finite()
        || !frame_length.is_finite()
        || frame_length <= 0.0
    {
        return None;
    }
    let frame_end = frame_start + frame_length;
    let start = frame_start + area_offset * frame_length;
    let length = area_length * frame_length;
    let end = start + length;
    if !start.is_finite() || !length.is_finite() || !end.is_finite() || end <= start {
        return None;
    }
    let visible_start = (frame_start + visible_offset * frame_length)
        .max(start)
        .max(frame_start);
    let visible_end = (frame_start + (visible_offset + visible_length) * frame_length)
        .min(end)
        .min(frame_end);
    if visible_end <= visible_start {
        return None;
    }
    let position = match policy {
        BoundsPolicy::Inside if position < visible_start || position >= visible_end => return None,
        BoundsPolicy::Inside => position,
        BoundsPolicy::Clamp => {
            // Clamp to reachable pixels, without making cropped TARGET edges
            // reachable or expanding the visible subset to the full ABS range.
            let last_pixel = (visible_end - 1.0)
                .min(start + (length - 1.0).max(0.0))
                .min(frame_end - 1.0)
                .max(visible_start);
            position.clamp(visible_start, last_pixel)
        }
    };
    Some(((position - start) / (length - 1.0).max(1.0)).clamp(0.0, 1.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::geometry::{AbsMouseArea, AspectRatio, Transformation};
    use crate::video_geometry::TargetGeometry;

    fn with_area(mut location: Location, area: (f64, f64, f64, f64)) -> Location {
        location.geometry.transformation = Transformation::new(
            AbsMouseArea::new(area.0, area.1, area.2, area.3).unwrap(),
            AspectRatio::FOUR_THREE,
        )
        .unwrap();
        location
    }

    fn assert_position(actual: Option<AbsolutePosition>, expected: (f64, f64)) {
        let actual = actual.unwrap();
        assert!(
            (actual.x - expected.0).abs() < 1e-12,
            "{actual:?} != {expected:?}"
        );
        assert!(
            (actual.y - expected.1).abs() < 1e-12,
            "{actual:?} != {expected:?}"
        );
    }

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
            geometry: VideoGeometry::capture((1920, 1080)).unwrap(),
            viewport: Viewport::fit(),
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
    fn win98_workaround_routes_absolute_wheel_through_the_relative_interface() {
        let mut pointer = Pointer::default();
        pointer.set_win98_workaround(Arc::new(AtomicBool::new(true)));
        for delta in [0.5, -0.25, 3.0] {
            assert_eq!(
                pointer.handle(
                    PointerEvent::Wheel {
                        location: location((60.0, 45.0)),
                        delta
                    },
                    Forwarding::Absolute
                ),
                vec![InputEvent::RelativeWheel { delta }]
            );
        }
        assert_eq!(pointer.status, MouseStatus::Absolute { x: 960, y: 540 });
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
            geometry: VideoGeometry::capture((1920, 1080)).unwrap(),
            viewport: crate::video_geometry::Viewport::fit(),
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
    fn ignores_bars_invalid_positions_and_empty_rectangles() {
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

    #[test]
    fn embedded_bars_map_picture_endpoints_and_center_in_both_axes() {
        for (rectangle, area, positions) in [
            (
                (0, 0, 1920, 1080),
                (0.125, 0.0, 0.75, 1.0),
                [(240.0, 0.0), (959.5, 539.5), (1679.0, 1079.0)],
            ),
            (
                (10, 20, 800, 600),
                (0.0, 0.125, 1.0, 0.75),
                [(10.0, 95.0), (409.5, 319.5), (809.0, 544.0)],
            ),
        ] {
            for (position, expected) in
                positions
                    .into_iter()
                    .zip([(0.0, 0.0), (0.5, 0.5), (1.0, 1.0)])
            {
                let location = with_area(
                    Location {
                        position,
                        rectangle,
                        ..location(position)
                    },
                    area,
                );
                assert_position(location.absolute_position(BoundsPolicy::Inside), expected);
            }
        }
    }

    #[test]
    fn fractional_mouse_areas_are_not_rounded_to_logical_pixels() {
        let location = with_area(
            Location {
                position: (22.625, 39.125),
                ..location((0.0, 0.0))
            },
            (0.125, 0.375, 0.625, 0.25),
        );
        assert_position(location.absolute_position(BoundsPolicy::Inside), (0.0, 0.0));
        let last = Location {
            position: (84.75, 50.875),
            ..location
        };
        assert_position(last.absolute_position(BoundsPolicy::Inside), (1.0, 1.0));
    }

    #[test]
    fn presses_and_wheel_require_the_visible_abs_area_even_during_a_drag() {
        let center = with_area(location((60.0, 45.0)), (0.25, 0.25, 0.5, 0.5));
        let bar = Location {
            position: (11.0, 21.0),
            ..center
        };
        let mut pointer = Pointer::default();
        assert!(
            pointer
                .handle(PointerEvent::Motion(bar), Forwarding::Absolute)
                .is_empty()
        );
        let press = |location, button| PointerEvent::Button {
            location: Some(location),
            button,
            state: ButtonState::Pressed,
        };
        assert!(
            pointer
                .handle(press(bar, MouseButton::Left), Forwarding::Absolute)
                .is_empty()
        );
        assert!(
            !pointer
                .handle(press(center, MouseButton::Left), Forwarding::Absolute)
                .is_empty()
        );
        assert!(
            pointer
                .handle(press(bar, MouseButton::Right), Forwarding::Absolute)
                .is_empty()
        );
        assert!(
            pointer
                .handle(
                    PointerEvent::Wheel {
                        location: bar,
                        delta: 1.0
                    },
                    Forwarding::Absolute
                )
                .is_empty()
        );
        assert!(matches!(
            pointer
                .handle(
                    PointerEvent::Wheel {
                        location: center,
                        delta: 0.5
                    },
                    Forwarding::Absolute,
                )
                .as_slice(),
            [
                InputEvent::AbsoluteMotion(_),
                InputEvent::AbsoluteWheel { delta: 0.5 }
            ]
        ));
        let events = pointer.handle(
            PointerEvent::Button {
                location: Some(bar),
                button: MouseButton::Left,
                state: ButtonState::Released,
            },
            Forwarding::Absolute,
        );
        assert_eq!(
            events,
            [
                InputEvent::AbsoluteMotion(AbsolutePosition { x: 0.0, y: 0.0 }),
                InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: ButtonState::Released
                },
            ]
        );
        assert!(!pointer.has_held_buttons());
    }

    #[test]
    fn upstream_cropping_maps_only_the_visible_target_subset_and_clamps_drags_to_it() {
        let first = with_area(
            Location {
                position: (10.0, 20.0),
                rectangle: (10, 20, 80, 60),
                ..location((0.0, 0.0))
            },
            (-0.125, -0.25, 1.25, 1.5),
        );
        let last = Location {
            position: (89.0, 79.0),
            ..first
        };
        assert_position(
            first.absolute_position(BoundsPolicy::Inside),
            (10.0 / 99.0, 15.0 / 89.0),
        );
        assert_position(
            last.absolute_position(BoundsPolicy::Inside),
            (89.0 / 99.0, 74.0 / 89.0),
        );
        let mut pointer = Pointer::default();
        pointer.handle(
            PointerEvent::Button {
                location: Some(first),
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            },
            Forwarding::Absolute,
        );
        for (position, expected) in [
            ((-1000.0, -1000.0), (10.0 / 99.0, 15.0 / 89.0)),
            ((1000.0, 1000.0), (89.0 / 99.0, 74.0 / 89.0)),
        ] {
            assert_position(
                pointer.motion(PointerEvent::Motion(Location { position, ..first }), true),
                expected,
            );
        }
        assert_eq!(
            pointer.handle(
                PointerEvent::Button {
                    location: None,
                    button: MouseButton::Left,
                    state: ButtonState::Released,
                },
                Forwarding::Absolute
            ),
            [InputEvent::AbsoluteButton {
                button: MouseButton::Left,
                state: ButtonState::Released
            }]
        );
    }

    #[test]
    fn separate_visibility_rejects_hidden_pixels_and_clamps_drags_without_remapping() {
        let center = Location {
            position: (509.5, 419.5),
            rectangle: (10, 20, 1000, 800),
            geometry: VideoGeometry {
                transformation: Transformation::with_geometry(
                    TargetGeometry {
                        full_area: AbsMouseArea::new(0.2, 0.1, 0.6, 0.8).unwrap(),
                        visible_area: AbsMouseArea::new(0.25, 0.25, 0.5, 0.5).unwrap(),
                    },
                    AspectRatio::SIXTEEN_NINE,
                )
                .unwrap(),
                source_dimensions: (1920, 1080),
            },
            viewport: crate::video_geometry::Viewport::fit(),
        };
        assert_position(center.absolute_position(BoundsPolicy::Inside), (0.5, 0.5));
        let event = |location, button, state| PointerEvent::Button {
            location: Some(location),
            button,
            state,
        };
        let mut pointer = Pointer::default();
        pointer.handle(
            event(center, MouseButton::Left, ButtonState::Pressed),
            Forwarding::Absolute,
        );
        for (position, expected) in [
            ((230.0, 419.5), (50.0 / 599.0, 0.5)),
            ((760.0, 419.5), (549.0 / 599.0, 0.5)),
            ((509.5, 200.0), (0.5, 120.0 / 639.0)),
            ((509.5, 620.0), (0.5, 519.0 / 639.0)),
        ] {
            let hidden = Location { position, ..center };
            assert_eq!(hidden.absolute_position(BoundsPolicy::Inside), None);
            assert_position(hidden.absolute_position(BoundsPolicy::Clamp), expected);
            assert!(
                pointer
                    .handle(
                        event(hidden, MouseButton::Right, ButtonState::Pressed),
                        Forwarding::Absolute
                    )
                    .is_empty()
            );
            assert!(
                pointer
                    .handle(
                        PointerEvent::Wheel {
                            location: hidden,
                            delta: 1.0
                        },
                        Forwarding::Absolute
                    )
                    .is_empty()
            );
        }
        assert_position(
            Location {
                position: (260.0, 220.0),
                ..center
            }
            .absolute_position(BoundsPolicy::Inside),
            (50.0 / 599.0, 120.0 / 639.0),
        );
        let outside = Location {
            position: (-1000.0, -1000.0),
            ..center
        };
        let expected = AbsolutePosition {
            x: 50.0 / 599.0,
            y: 120.0 / 639.0,
        };
        assert_eq!(
            pointer.handle(PointerEvent::Motion(outside), Forwarding::Absolute),
            [InputEvent::AbsoluteMotion(expected)]
        );
        assert_eq!(
            pointer.handle(
                event(outside, MouseButton::Left, ButtonState::Released),
                Forwarding::Absolute
            ),
            [
                InputEvent::AbsoluteMotion(expected),
                InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: ButtonState::Released
                }
            ]
        );
        assert!(!pointer.has_held_buttons());
        assert!(
            pointer
                .handle(PointerEvent::Motion(outside), Forwarding::Absolute)
                .is_empty()
        );
    }

    #[test]
    fn full_output_with_five_percent_overscan_maps_corners_to_visible_source_pixels() {
        let geometry = VideoGeometry {
            transformation: Transformation::with_geometry(
                TargetGeometry {
                    full_area: AbsMouseArea::new(-1.0 / 18.0, -1.0 / 18.0, 10.0 / 9.0, 10.0 / 9.0)
                        .unwrap(),
                    visible_area: AbsMouseArea::WHOLE_FRAME,
                },
                AspectRatio::SIXTEEN_NINE,
            )
            .unwrap(),
            source_dimensions: (1920, 1080),
        };
        let mut pointer = Pointer::default();
        for (position, expected) in [
            ((0.0, 0.0), MouseStatus::Absolute { x: 96, y: 54 }),
            ((959.5, 539.5), MouseStatus::Absolute { x: 960, y: 540 }),
            ((1919.0, 1079.0), MouseStatus::Absolute { x: 1823, y: 1025 }),
        ] {
            let location = Location {
                position,
                rectangle: (0, 0, 1920, 1080),
                geometry,
                viewport: crate::video_geometry::Viewport::fit(),
            };
            assert!(
                pointer
                    .motion(PointerEvent::Motion(location), true)
                    .is_some()
            );
            assert_eq!(pointer.status, expected);
        }
    }

    #[test]
    fn unreachable_areas_and_geometry_changes_never_lose_accepted_releases() {
        for geometry in [
            TargetGeometry::uncropped(AbsMouseArea::new(2.0, 0.0, 1.0, 1.0).unwrap()),
            TargetGeometry::uncropped(AbsMouseArea::new(0.0, -2.0, 1.0, 1.0).unwrap()),
            TargetGeometry::uncropped(AbsMouseArea::new(1.0, 0.0, 1.0, 1.0).unwrap()),
            TargetGeometry {
                full_area: AbsMouseArea::WHOLE_FRAME,
                visible_area: AbsMouseArea::new(2.0, 0.0, 1.0, 1.0).unwrap(),
            },
        ] {
            let mut pointer = Pointer::default();
            pointer.handle(
                button_event(MouseButton::Left, ButtonState::Pressed, Some((60.0, 45.0))),
                Forwarding::Absolute,
            );
            let center = location((60.0, 45.0));
            let hidden = Location {
                geometry: VideoGeometry {
                    transformation: Transformation::with_geometry(
                        geometry,
                        AspectRatio::FOUR_THREE,
                    )
                    .unwrap(),
                    ..center.geometry
                },
                ..center
            };
            assert_eq!(hidden.absolute_position(BoundsPolicy::Inside), None);
            assert_eq!(hidden.absolute_position(BoundsPolicy::Clamp), None);
            assert!(
                pointer
                    .handle(PointerEvent::Motion(hidden), Forwarding::Absolute)
                    .is_empty()
            );
            assert_eq!(
                pointer.handle(
                    PointerEvent::Button {
                        location: Some(hidden),
                        button: MouseButton::Left,
                        state: ButtonState::Released,
                    },
                    Forwarding::Absolute
                ),
                [InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: ButtonState::Released
                }]
            );
            assert!(!pointer.has_held_buttons());
        }
    }

    #[test]
    fn pixel_units_affect_only_osd_not_target_mapping() {
        for dimensions in [(800, 600), (3840, 2160), (0, 1080), (1920, 0)] {
            let mut location = location((60.0, 45.0));
            location.geometry.source_dimensions = dimensions;
            let mut pointer = Pointer::default();
            assert_position(
                pointer.motion(PointerEvent::Motion(location), true),
                (0.5, 0.5),
            );
            let expected = if dimensions.0 == 0 || dimensions.1 == 0 {
                MouseStatus::Unavailable
            } else {
                MouseStatus::Absolute {
                    x: dimensions.0 / 2,
                    y: dimensions.1 / 2,
                }
            };
            assert_eq!(pointer.status, expected);
        }
    }

    #[test]
    fn zoom_restricts_absolute_input_to_the_visible_target_intersection() {
        let mut base = with_area(location((0.0, 0.0)), (0.25, 0.25, 0.5, 0.5));
        base.rectangle = (0, 0, 800, 600);
        base.viewport = Viewport::with_center_and_zoom((0.75, 0.75), 2.0);
        let inside = Location {
            position: (399.0, 299.0),
            ..base
        };
        let outside = Location {
            position: (400.0, 300.0),
            ..base
        };
        assert!(inside.absolute_position(BoundsPolicy::Inside).is_some());
        assert_eq!(outside.absolute_position(BoundsPolicy::Inside), None);
        assert!(outside.absolute_position(BoundsPolicy::Clamp).is_some());

        let mut pointer = Pointer::default();
        let press = Location {
            position: (10.0, 10.0),
            ..base
        };
        pointer.handle(
            PointerEvent::Button {
                location: Some(press),
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            },
            Forwarding::Absolute,
        );
        let drag = Location {
            position: (1000.0, 1000.0),
            ..base
        };
        let Some(InputEvent::AbsoluteMotion(position)) = pointer
            .handle(PointerEvent::Motion(drag), Forwarding::Absolute)
            .into_iter()
            .next()
        else {
            panic!("accepted drag should clamp to the visible target");
        };
        assert!(position.x > 0.99 && position.y > 0.99);
        let release = pointer.handle(
            PointerEvent::Button {
                location: Some(drag),
                button: MouseButton::Left,
                state: ButtonState::Released,
            },
            Forwarding::Absolute,
        );
        assert!(release.iter().any(|event| matches!(
            event,
            InputEvent::AbsoluteButton {
                button: MouseButton::Left,
                state: ButtonState::Released
            }
        )));
    }

    #[test]
    fn invalid_positions_and_unrepresentable_projection_cannot_emit_target_input() {
        for area in [(0.25, 0.25, 0.5, 0.5), (0.0, 0.0, f64::MAX, 1.0)] {
            let mut location = with_area(location((60.0, 45.0)), area);
            if area.2 == f64::MAX {
                assert_eq!(location.absolute_position(BoundsPolicy::Inside), None);
                assert_eq!(location.absolute_position(BoundsPolicy::Clamp), None);
            }
            for position in [
                (f64::NAN, 45.0),
                (60.0, f64::INFINITY),
                (f64::NEG_INFINITY, 45.0),
            ] {
                location.position = position;
                assert_eq!(location.absolute_position(BoundsPolicy::Inside), None);
                assert_eq!(location.absolute_position(BoundsPolicy::Clamp), None);
            }
        }
    }
}
