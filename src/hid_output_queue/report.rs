//! Pure report construction: merge input, retain fractions, and split
//! accumulated state into wire-sized reports. No scheduling, timers, or I/O.

use super::HidOutputReport;
use crate::hardware::hid_transport::{
    KeyboardReport, MOUSE_DELTA_MAX, MOUSE_DELTA_MIN, MouseButtons, RelativeMouseReport,
};
use crate::hid_input::{ButtonState, InputEvent, MouseButton};
use crate::hid_key::HidKey;

/// One accepted report may need several wire reports. Keep a single flush
/// bounded so a pathological delta cannot monopolize the output worker or
/// overflow the controller's relative-mouse FIFO.
const MAX_ACCUMULATED_DELTA_REPORTS: usize = 16;
const MAX_ACCUMULATED_DELTA: f64 = MOUSE_DELTA_MAX as f64 * MAX_ACCUMULATED_DELTA_REPORTS as f64;

/// Working absolute mouse state. Coordinates are normalized to 0..=1;
/// the wheel retains fractional units until they can be sent.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct AbsoluteMouseOutput {
    pub(super) motion_pending: bool,
    pub x: f64,
    pub y: f64,
    pub buttons: MouseButtons,
    pub wheel: f64,
}

impl AbsoluteMouseOutput {
    /// Yields wheel chunks until the accumulated whole units are exhausted.
    /// Always yields once, so a button-only flush still produces a report.
    pub(super) fn wire_wheels(&mut self) -> impl Iterator<Item = i8> + '_ {
        let mut first = true;
        std::iter::from_fn(move || {
            let chunk = self.take_wire_wheel();
            if chunk.is_none() && !first {
                return None;
            }
            first = false;
            Some(chunk.unwrap_or(0))
        })
    }

    /// Removes one report-sized wheel chunk, retaining the fraction.
    fn take_wire_wheel(&mut self) -> Option<i8> {
        let wheel = wire_delta(self.wheel);
        if wheel == 0 {
            return None;
        }
        self.wheel -= f64::from(wheel);
        Some(wheel)
    }
}

/// Working relative mouse state, including unsent fractional deltas.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct RelativeMouseOutput {
    pub(super) motion_pending: bool,
    pub dx: f64,
    pub dy: f64,
    pub buttons: MouseButtons,
    pub wheel: f64,
}

impl RelativeMouseOutput {
    /// Yields report-sized chunks until the accumulated whole units are
    /// exhausted. Always yields once, so a button-only flush still produces
    /// a report.
    pub(super) fn wire_reports(&mut self) -> impl Iterator<Item = RelativeMouseReport> + '_ {
        let buttons = self.buttons;
        let mut first = true;
        std::iter::from_fn(move || {
            let chunk = self.take_wire_report();
            if chunk.is_none() && !first {
                return None;
            }
            first = false;
            Some(chunk.unwrap_or(RelativeMouseReport {
                dx: 0,
                dy: 0,
                buttons,
                wheel: 0,
            }))
        })
    }

    /// Removes one report-sized movement and wheel chunk, retaining fractions.
    fn take_wire_report(&mut self) -> Option<RelativeMouseReport> {
        let dx = wire_delta(self.dx);
        let dy = wire_delta(self.dy);
        let wheel = wire_delta(self.wheel);
        if dx == 0 && dy == 0 && wheel == 0 {
            return None;
        }
        self.dx -= f64::from(dx);
        self.dy -= f64::from(dy);
        self.wheel -= f64::from(wheel);
        Some(RelativeMouseReport {
            dx,
            dy,
            buttons: self.buttons,
            wheel,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CannotApply {
    /// Cannot combine with this report; flush and retry once, then reject if needed.
    IncompatibleEvent,
    InvalidPosition,
    InvalidDelta,
    /// No free ordinary-key slot. Drop this press while preserving existing holds.
    KeySlotsFull,
}

impl HidOutputReport {
    /// Call only after a successful send. Subtracts the truncated integer deltas
    /// that were sent, retaining fractions, held keys/buttons, and absolute position.
    pub(super) fn consume_sent_deltas(&mut self) {
        match self {
            Self::Keyboard(_) => {}
            Self::AbsoluteMouse(report) => {
                report.wheel -= report.wheel.trunc();
                report.motion_pending = false;
            }
            Self::RelativeMouse(report) => {
                report.dx -= report.dx.trunc();
                report.dy -= report.dy.trunc();
                report.wheel -= report.wheel.trunc();
                report.motion_pending = false;
            }
        }
    }

    /// Applies one event to this working report. Errors leave it unchanged.
    ///
    /// Coordinates and deltas stay floating point; integer conversion and
    /// splitting into multiple reports happen when sending. Accumulated movement
    /// and wheel deltas are limited to keep one flush bounded.
    /// Returns whether this event leaves output to send; fractional-only motion
    /// or wheel input returns false unless whole units were already accumulated.
    ///
    /// Mouse motion may accumulate; a different event on a pending mouse report
    /// requires a flush first. Keyboard/button/wheel events are sent individually
    /// by the worker, so they need no previous-event history here.
    pub(super) fn apply(&mut self, event: &InputEvent) -> Result<bool, CannotApply> {
        match (&*self, event) {
            (Self::AbsoluteMouse(report), event)
                if report.motion_pending && !matches!(event, InputEvent::AbsoluteMotion(_)) =>
            {
                return Err(CannotApply::IncompatibleEvent);
            }
            (Self::RelativeMouse(report), event)
                if report.motion_pending && !matches!(event, InputEvent::RelativeMotion(_)) =>
            {
                return Err(CannotApply::IncompatibleEvent);
            }
            _ => {}
        }
        match (self, event) {
            (Self::Keyboard(report), InputEvent::Key { key, state }) => {
                apply_key(report, *key, *state).map(|()| true)
            }
            (Self::AbsoluteMouse(report), InputEvent::AbsoluteMotion(position)) => {
                if !position.x.is_finite()
                    || !position.y.is_finite()
                    || !(0.0..=1.0).contains(&position.x)
                    || !(0.0..=1.0).contains(&position.y)
                {
                    return Err(CannotApply::InvalidPosition);
                }
                report.x = position.x;
                report.y = position.y;
                report.motion_pending = true;
                Ok(true)
            }
            (Self::RelativeMouse(report), InputEvent::RelativeMotion(motion)) => {
                // Validate both axes before changing either: a failed apply must
                // not leave half of the movement in the working report.
                let dx = add_delta(report.dx, motion.dx)?;
                let dy = add_delta(report.dy, motion.dy)?;
                report.dx = dx;
                report.dy = dy;
                let has_whole_units = dx.trunc() != 0.0 || dy.trunc() != 0.0;
                report.motion_pending |= has_whole_units;
                Ok(has_whole_units)
            }
            (
                Self::AbsoluteMouse(AbsoluteMouseOutput { buttons, .. }),
                InputEvent::AbsoluteButton { button, state },
            )
            | (
                Self::RelativeMouse(RelativeMouseOutput { buttons, .. }),
                InputEvent::RelativeButton { button, state },
            ) => {
                let pressed = *state == ButtonState::Pressed;
                match button {
                    MouseButton::Left => buttons.left = pressed,
                    MouseButton::Right => buttons.right = pressed,
                    MouseButton::Middle => buttons.middle = pressed,
                }
                Ok(true)
            }
            (
                Self::AbsoluteMouse(AbsoluteMouseOutput { wheel, .. }),
                InputEvent::AbsoluteWheel { delta },
            )
            | (
                Self::RelativeMouse(RelativeMouseOutput { wheel, .. }),
                InputEvent::RelativeWheel { delta },
            ) => {
                *wheel = add_delta(*wheel, *delta)?;
                Ok(wheel.trunc() != 0.0)
            }
            _ => Err(CannotApply::IncompatibleEvent),
        }
    }
}

fn apply_key(
    report: &mut KeyboardReport,
    key: HidKey,
    state: ButtonState,
) -> Result<(), CannotApply> {
    let code = key as u8;
    if (0xe0..=0xe7).contains(&code) {
        // USB HID modifier usages E0..E7 correspond to modifier bits 0..7.
        let mask = 1 << (code - 0xe0);
        match state {
            ButtonState::Pressed => report.modifiers |= mask,
            ButtonState::Released => report.modifiers &= !mask,
        }
    } else {
        match state {
            ButtonState::Pressed => {
                if report.keys.contains(&Some(key)) {
                    return Ok(());
                }
                let slot = report
                    .keys
                    .iter_mut()
                    .find(|slot| slot.is_none())
                    .ok_or(CannotApply::KeySlotsFull)?;
                *slot = Some(key);
            }
            ButtonState::Released => {
                if let Some(slot) = report.keys.iter_mut().find(|slot| **slot == Some(key)) {
                    *slot = None;
                }
            }
        }
    }
    Ok(())
}

/// One report-sized piece, never exceeding the signed wire range.
fn wire_delta(delta: f64) -> i8 {
    delta
        .trunc()
        .clamp(f64::from(MOUSE_DELTA_MIN), f64::from(MOUSE_DELTA_MAX)) as i8
}

fn add_delta(current: f64, delta: f64) -> Result<f64, CannotApply> {
    let sum = current + delta;
    if !delta.is_finite() || !sum.is_finite() {
        return Err(CannotApply::InvalidDelta);
    }
    if sum.trunc().abs() > MAX_ACCUMULATED_DELTA {
        return Err(CannotApply::IncompatibleEvent);
    }
    Ok(sum)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hid_input::{AbsolutePosition, RelativeMotion};
    use ButtonState::{Pressed, Released};
    use HidKey::*;

    const NO_BUTTONS: MouseButtons = MouseButtons {
        left: false,
        right: false,
        middle: false,
    };

    fn keyboard() -> HidOutputReport {
        HidOutputReport::Keyboard(KeyboardReport {
            modifiers: 0,
            keys: [None; 6],
        })
    }

    fn absolute() -> HidOutputReport {
        HidOutputReport::AbsoluteMouse(AbsoluteMouseOutput {
            motion_pending: false,
            x: 0.25,
            y: 0.75,
            buttons: NO_BUTTONS,
            wheel: 0.0,
        })
    }

    fn relative() -> HidOutputReport {
        HidOutputReport::RelativeMouse(RelativeMouseOutput {
            motion_pending: false,
            dx: 0.0,
            dy: 0.0,
            buttons: NO_BUTTONS,
            wheel: 0.0,
        })
    }

    fn key(report: &mut HidOutputReport, key: HidKey, state: ButtonState) {
        report.apply(&InputEvent::Key { key, state }).unwrap();
    }

    fn assert_unchanged(report: &mut HidOutputReport, event: InputEvent, error: CannotApply) {
        let before = *report;
        assert_eq!(report.apply(&event), Err(error));
        assert_eq!(*report, before);
    }

    fn button_event(
        report: &HidOutputReport,
        button: MouseButton,
        state: ButtonState,
    ) -> InputEvent {
        match report {
            HidOutputReport::AbsoluteMouse(_) => InputEvent::AbsoluteButton { button, state },
            HidOutputReport::RelativeMouse(_) => InputEvent::RelativeButton { button, state },
            _ => unreachable!(),
        }
    }

    fn wheel_event(report: &HidOutputReport, delta: f64) -> InputEvent {
        match report {
            HidOutputReport::AbsoluteMouse(_) => InputEvent::AbsoluteWheel { delta },
            HidOutputReport::RelativeMouse(_) => InputEvent::RelativeWheel { delta },
            _ => unreachable!(),
        }
    }

    #[test]
    fn clearing_consumed_deltas_preserves_holds_and_does_not_repeat_motion() {
        let mut held_keyboard = keyboard();
        key(&mut held_keyboard, LeftShift, Pressed);
        key(&mut held_keyboard, A, Pressed);
        let mut held_absolute = absolute();
        let mut held_relative = relative();
        for report in [&mut held_absolute, &mut held_relative] {
            report
                .apply(&button_event(report, MouseButton::Left, Pressed))
                .unwrap();
        }
        for held in [held_keyboard, held_absolute, held_relative] {
            let mut report = held;
            if !matches!(report, HidOutputReport::Keyboard(_)) {
                report.apply(&wheel_event(&report, -3.0)).unwrap();
            }
            if matches!(report, HidOutputReport::RelativeMouse(_)) {
                report
                    .apply(&InputEvent::RelativeMotion(RelativeMotion {
                        dx: 40.0,
                        dy: -20.0,
                    }))
                    .unwrap();
            }
            report.consume_sent_deltas();
            assert_eq!(report, held);
            report.consume_sent_deltas();
            assert_eq!(report, held);
        }
    }

    #[test]
    fn floating_reports_preserve_signed_remainders_and_failed_apply_is_atomic() {
        let mut report = relative();
        report
            .apply(&InputEvent::RelativeWheel { delta: 2.75 })
            .unwrap();
        assert!(
            report
                .apply(&InputEvent::RelativeMotion(RelativeMotion {
                    dx: 127.75,
                    dy: -127.5,
                }))
                .unwrap()
        );
        assert_eq!(
            report,
            HidOutputReport::RelativeMouse(RelativeMouseOutput {
                motion_pending: true,
                dx: 127.75,
                dy: -127.5,
                buttons: NO_BUTTONS,
                wheel: 2.75,
            })
        );
        assert_unchanged(
            &mut report,
            InputEvent::RelativeMotion(RelativeMotion {
                dx: MAX_ACCUMULATED_DELTA,
                dy: -0.5,
            }),
            CannotApply::IncompatibleEvent,
        );
        report.consume_sent_deltas();
        let remaining = HidOutputReport::RelativeMouse(RelativeMouseOutput {
            motion_pending: false,
            dx: 0.75,
            dy: -0.5,
            buttons: NO_BUTTONS,
            wheel: 0.75,
        });
        assert_eq!(report, remaining);
        report.consume_sent_deltas();
        assert_eq!(report, remaining);
        assert!(
            report
                .apply(&InputEvent::RelativeMotion(RelativeMotion {
                    dx: 0.25,
                    dy: -0.5,
                }))
                .unwrap()
        );
        report.consume_sent_deltas();
        assert!(
            report
                .apply(&InputEvent::RelativeWheel { delta: 0.25 })
                .unwrap()
        );
        report.consume_sent_deltas();
        assert_eq!(report, relative());

        let mut report = absolute();
        assert!(
            !report
                .apply(&InputEvent::AbsoluteWheel { delta: -0.75 })
                .unwrap()
        );
        assert!(
            report
                .apply(&InputEvent::AbsoluteWheel { delta: -1.0 })
                .unwrap()
        );
        report.consume_sent_deltas();
        assert_eq!(
            report,
            HidOutputReport::AbsoluteMouse(AbsoluteMouseOutput {
                motion_pending: false,
                x: 0.25,
                y: 0.75,
                buttons: NO_BUTTONS,
                wheel: -0.75,
            })
        );
        assert!(
            report
                .apply(&InputEvent::AbsoluteWheel { delta: -0.25 })
                .unwrap()
        );
        report.consume_sent_deltas();
        assert_eq!(report, absolute());
    }

    #[test]
    fn keyboard_updates_preserve_other_holds_and_ignore_duplicate_transitions() {
        let mut report = keyboard();
        key(&mut report, A, Pressed);
        key(&mut report, A, Pressed);
        key(&mut report, B, Pressed);
        key(&mut report, A, Released);
        key(&mut report, A, Released);
        assert_eq!(
            report,
            HidOutputReport::Keyboard(KeyboardReport {
                modifiers: 0,
                keys: [None, Some(B), None, None, None, None],
            })
        );
        // Reuse a freed slot without disturbing the held B.
        key(&mut report, Enter, Pressed);
        key(&mut report, B, Released);
        key(&mut report, Enter, Released);
        assert_eq!(report, keyboard());
    }

    #[test]
    fn full_keyboard_preserves_holds_and_modifiers_have_independent_bits() {
        let mut report = keyboard();
        for held in [A, B, C, D, Enter, Escape] {
            key(&mut report, held, Pressed);
        }
        key(&mut report, A, Pressed); // Duplicates need no free slot.
        assert_unchanged(
            &mut report,
            InputEvent::Key {
                key: ScrollLock,
                state: Pressed,
            },
            CannotApply::KeySlotsFull,
        );
        for (modifier, mask) in [
            (LeftCtrl, 1),
            (LeftShift, 2),
            (LeftAlt, 4),
            (LeftMeta, 8),
            (RightCtrl, 16),
            (RightShift, 32),
            (RightAlt, 64),
            (RightMeta, 128),
        ] {
            key(&mut report, modifier, Pressed);
            key(&mut report, modifier, Pressed);
            let HidOutputReport::Keyboard(current) = report else {
                unreachable!()
            };
            assert_eq!(current.modifiers, mask);
            assert_eq!(
                current.keys,
                [
                    Some(A),
                    Some(B),
                    Some(C),
                    Some(D),
                    Some(Enter),
                    Some(Escape)
                ]
            );
            key(&mut report, modifier, Released);
        }
        key(&mut report, LeftCtrl, Pressed);
        key(&mut report, RightCtrl, Pressed);
        key(&mut report, LeftCtrl, Released);
        let HidOutputReport::Keyboard(current) = report else {
            unreachable!()
        };
        assert_eq!(current.modifiers, 16);
        // The rejected press did not enter the report and its release is harmless.
        key(&mut report, ScrollLock, Released);
        key(&mut report, A, Released);
        key(&mut report, ScrollLock, Pressed);
    }

    #[test]
    fn absolute_motion_replaces_position_without_changing_buttons_or_wheel() {
        let mut report = absolute();
        report
            .apply(&button_event(&report, MouseButton::Right, Pressed))
            .unwrap();
        report.apply(&wheel_event(&report, -2.0)).unwrap();
        for (position, expected) in [
            (AbsolutePosition { x: 0.0, y: 1.0 }, [0.0, 1.0]),
            (AbsolutePosition { x: 1.0, y: 0.0 }, [1.0, 0.0]),
            (AbsolutePosition { x: 0.5, y: 0.5 }, [0.5, 0.5]),
        ] {
            report.apply(&InputEvent::AbsoluteMotion(position)).unwrap();
            assert_eq!(
                report,
                HidOutputReport::AbsoluteMouse(AbsoluteMouseOutput {
                    motion_pending: true,
                    x: expected[0],
                    y: expected[1],
                    buttons: MouseButtons {
                        right: true,
                        ..NO_BUTTONS
                    },
                    wheel: -2.0,
                })
            );
        }
        for invalid in [f64::NAN, f64::INFINITY, -0.1, 1.1] {
            assert_unchanged(
                &mut report,
                InputEvent::AbsoluteMotion(AbsolutePosition { x: 0.0, y: invalid }),
                CannotApply::InvalidPosition,
            );
            assert_unchanged(
                &mut report,
                InputEvent::AbsoluteMotion(AbsolutePosition { x: invalid, y: 0.0 }),
                CannotApply::InvalidPosition,
            );
        }
    }

    #[test]
    fn relative_motion_accumulates_without_partial_updates_on_failure() {
        let mut report = relative();
        report
            .apply(&button_event(&report, MouseButton::Left, Pressed))
            .unwrap();
        report.apply(&wheel_event(&report, 3.0)).unwrap();
        for motion in [
            RelativeMotion {
                dx: 100.0,
                dy: -100.0,
            },
            RelativeMotion {
                dx: 27.0,
                dy: -27.0,
            },
        ] {
            report.apply(&InputEvent::RelativeMotion(motion)).unwrap();
        }
        assert_eq!(
            report,
            HidOutputReport::RelativeMouse(RelativeMouseOutput {
                motion_pending: true,
                dx: 127.0,
                dy: -127.0,
                buttons: MouseButtons {
                    left: true,
                    ..NO_BUTTONS
                },
                wheel: 3.0,
            })
        );
        for (dy, error) in [
            (f64::NAN, CannotApply::InvalidDelta),
            (f64::INFINITY, CannotApply::InvalidDelta),
        ] {
            assert_unchanged(
                &mut report,
                InputEvent::RelativeMotion(RelativeMotion { dx: -1.0, dy }),
                error,
            );
        }
        report
            .apply(&InputEvent::RelativeMotion(RelativeMotion {
                dx: -127.0,
                dy: 127.0,
            }))
            .unwrap();
        let HidOutputReport::RelativeMouse(current) = report else {
            unreachable!()
        };
        assert_eq!([current.dx, current.dy], [0.0, 0.0]);
    }

    #[test]
    fn wide_deltas_are_split_into_wire_reports_and_keep_fractions() {
        let HidOutputReport::RelativeMouse(mut report) = relative() else {
            unreachable!()
        };
        report.dx = -220.0;
        report.dy = 300.5;
        report.wheel = -200.5;
        let chunks = report.wire_reports().collect::<Vec<_>>();
        assert_eq!(
            chunks,
            [
                RelativeMouseReport {
                    dx: -127,
                    dy: 127,
                    buttons: NO_BUTTONS,
                    wheel: -127,
                },
                RelativeMouseReport {
                    dx: -93,
                    dy: 127,
                    buttons: NO_BUTTONS,
                    wheel: -73,
                },
                RelativeMouseReport {
                    dx: 0,
                    dy: 46,
                    buttons: NO_BUTTONS,
                    wheel: 0,
                },
            ]
        );
        assert_eq!([report.dx, report.dy, report.wheel], [0.0, 0.5, -0.5]);

        let HidOutputReport::AbsoluteMouse(mut report) = absolute() else {
            unreachable!()
        };
        report.wheel = 255.5;
        assert_eq!(report.wire_wheels().collect::<Vec<_>>(), [127, 127, 1]);
        assert_eq!(report.wheel, 0.5);

        let left = MouseButtons {
            left: true,
            ..NO_BUTTONS
        };
        let HidOutputReport::RelativeMouse(mut report) = relative() else {
            unreachable!()
        };
        report.dx = 0.25;
        report.dy = -0.5;
        report.buttons = left;
        assert_eq!(
            report.wire_reports().collect::<Vec<_>>(),
            [RelativeMouseReport {
                dx: 0,
                dy: 0,
                buttons: left,
                wheel: 0,
            }]
        );
        assert_eq!([report.dx, report.dy], [0.25, -0.5]);
    }

    #[test]
    fn buttons_and_wheel_update_both_mouse_reports_without_changing_motion() {
        for mut report in [absolute(), relative()] {
            let original = report;
            for button in [MouseButton::Left, MouseButton::Right, MouseButton::Middle] {
                report
                    .apply(&button_event(&report, button, Pressed))
                    .unwrap();
                report
                    .apply(&button_event(&report, button, Pressed))
                    .unwrap();
            }
            match report {
                HidOutputReport::AbsoluteMouse(current) => assert_eq!(
                    current.buttons,
                    MouseButtons {
                        left: true,
                        right: true,
                        middle: true
                    }
                ),
                HidOutputReport::RelativeMouse(current) => assert_eq!(
                    current.buttons,
                    MouseButtons {
                        left: true,
                        right: true,
                        middle: true
                    }
                ),
                _ => unreachable!(),
            }
            report.apply(&wheel_event(&report, 120.0)).unwrap();
            report.apply(&wheel_event(&report, 7.0)).unwrap();
            report.apply(&wheel_event(&report, 1.0)).unwrap();
            let event = wheel_event(&report, MAX_ACCUMULATED_DELTA);
            assert_unchanged(&mut report, event, CannotApply::IncompatibleEvent);
            let event = wheel_event(&report, f64::NEG_INFINITY);
            assert_unchanged(&mut report, event, CannotApply::InvalidDelta);
            report.apply(&wheel_event(&report, -254.0)).unwrap();
            report.apply(&wheel_event(&report, -1.0)).unwrap();
            report.apply(&wheel_event(&report, 127.0)).unwrap();
            for button in [MouseButton::Right, MouseButton::Middle, MouseButton::Left] {
                report
                    .apply(&button_event(&report, button, Released))
                    .unwrap();
            }
            assert_eq!(report, original);
        }
    }

    #[test]
    fn mouse_reports_require_motion_to_be_flushed_before_button_or_wheel() {
        for (mut report, motion, next) in [
            (
                absolute(),
                InputEvent::AbsoluteMotion(AbsolutePosition { x: 0.5, y: 0.25 }),
                InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: Pressed,
                },
            ),
            (
                relative(),
                InputEvent::RelativeMotion(RelativeMotion { dx: 3.75, dy: -2.5 }),
                InputEvent::RelativeWheel { delta: 1.0 },
            ),
        ] {
            assert!(report.apply(&motion).unwrap());
            assert_unchanged(&mut report, next, CannotApply::IncompatibleEvent);
            report.consume_sent_deltas();
            assert!(report.apply(&next).unwrap());
        }
        // Fractional-only movement is retained without requiring an empty send.
        let mut report = relative();
        assert!(
            !report
                .apply(&InputEvent::RelativeMotion(RelativeMotion {
                    dx: 0.75,
                    dy: -0.5,
                }))
                .unwrap()
        );
        assert!(
            report
                .apply(&InputEvent::RelativeButton {
                    button: MouseButton::Right,
                    state: Pressed,
                })
                .unwrap()
        );
    }

    #[test]
    fn mismatched_events_leave_reports_unchanged() {
        for (mut report, event) in [
            (keyboard(), InputEvent::AbsoluteWheel { delta: 1.0 }),
            (
                keyboard(),
                InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: Pressed,
                },
            ),
            (
                absolute(),
                InputEvent::RelativeMotion(RelativeMotion { dx: 1.0, dy: 0.0 }),
            ),
            (
                relative(),
                InputEvent::AbsoluteMotion(AbsolutePosition { x: 0.0, y: 0.0 }),
            ),
            (
                relative(),
                InputEvent::Key {
                    key: A,
                    state: Pressed,
                },
            ),
            (
                absolute(),
                InputEvent::Key {
                    key: LeftCtrl,
                    state: Released,
                },
            ),
            (
                absolute(),
                InputEvent::RelativeButton {
                    button: MouseButton::Left,
                    state: Pressed,
                },
            ),
            (absolute(), InputEvent::RelativeWheel { delta: 1.0 }),
            (
                relative(),
                InputEvent::AbsoluteButton {
                    button: MouseButton::Left,
                    state: Pressed,
                },
            ),
            (relative(), InputEvent::AbsoluteWheel { delta: 1.0 }),
        ] {
            assert_unchanged(&mut report, event, CannotApply::IncompatibleEvent);
        }
    }
}
