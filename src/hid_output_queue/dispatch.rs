//! Report state and ordered device calls, used only by the output worker thread.

use super::{AbsoluteMouseOutput, HidOutputReport, RelativeMouseOutput};
use crate::hardware::hid_error::HidError;
use crate::hardware::hid_transport::{
    ABSOLUTE_COORDINATE_MAX, AbsoluteMouseReport, HidTransport, KeyboardReport, MouseButtons,
    RelativeMouseReport,
};
use crate::hid_input::InputEvent;

const NO_BUTTONS: MouseButtons = MouseButtons {
    left: false,
    right: false,
    middle: false,
};

pub(super) struct DispatchState {
    // These fields always retain their named report variant.
    keyboard: HidOutputReport,
    absolute: HidOutputReport,
    relative: HidOutputReport,
}

impl DispatchState {
    pub(super) fn new() -> Self {
        Self {
            keyboard: HidOutputReport::Keyboard(KeyboardReport {
                modifiers: 0,
                keys: [None; 6],
            }),
            absolute: HidOutputReport::AbsoluteMouse(AbsoluteMouseOutput {
                motion_pending: false,
                x: 0.0,
                y: 0.0,
                buttons: NO_BUTTONS,
                wheel: 0.0,
            }),
            relative: HidOutputReport::RelativeMouse(RelativeMouseOutput {
                motion_pending: false,
                dx: 0.0,
                dy: 0.0,
                buttons: NO_BUTTONS,
                wheel: 0.0,
            }),
        }
    }

    /// Selects the complete working report addressed by this input event.
    pub(super) fn get_output_report(&mut self, event: InputEvent) -> &mut HidOutputReport {
        match event {
            InputEvent::Key { .. } => &mut self.keyboard,
            InputEvent::AbsoluteMotion(_)
            | InputEvent::AbsoluteButton { .. }
            | InputEvent::AbsoluteWheel { .. } => &mut self.absolute,
            InputEvent::RelativeMotion(_)
            | InputEvent::RelativeButton { .. }
            | InputEvent::RelativeWheel { .. } => &mut self.relative,
        }
    }

    /// Report identity only; input compatibility belongs to the report itself.
    pub(super) fn same_report(&mut self, first: InputEvent, second: InputEvent) -> bool {
        std::mem::discriminant(self.get_output_report(first))
            == std::mem::discriminant(self.get_output_report(second))
    }

    pub(super) fn flush<T: HidTransport>(
        &mut self,
        event: InputEvent,
        transport: &mut T,
    ) -> Result<(), HidError> {
        send_report(self.get_output_report(event), transport)
    }

    pub(super) fn release_all<T: HidTransport>(
        &mut self,
        transport: &mut T,
    ) -> Result<(), HidError> {
        self.reset();
        send_report(&mut self.keyboard, transport)?;
        send_report(&mut self.absolute, transport)?;
        send_report(&mut self.relative, transport)
    }

    pub(super) fn reset(&mut self) {
        let mut fresh = Self::new();
        if let HidOutputReport::AbsoluteMouse(mut report) = self.absolute {
            report.buttons = NO_BUTTONS;
            report.wheel = 0.0;
            report.motion_pending = false;
            fresh.absolute = HidOutputReport::AbsoluteMouse(report);
        }
        *self = fresh;
    }
}

fn send_report<T: HidTransport>(
    report: &mut HidOutputReport,
    transport: &mut T,
) -> Result<(), HidError> {
    match report {
        HidOutputReport::Keyboard(report) => transport.send_keyboard(report)?,
        HidOutputReport::AbsoluteMouse(report) => send_absolute(report, transport)?,
        HidOutputReport::RelativeMouse(report) => send_relative(report, transport)?,
    }
    report.consume_sent_deltas();
    Ok(())
}

fn send_absolute<T: HidTransport>(
    report: &mut AbsoluteMouseOutput,
    transport: &mut T,
) -> Result<(), HidError> {
    let x = (report.x * f64::from(ABSOLUTE_COORDINATE_MAX)).round() as u16;
    let y = (report.y * f64::from(ABSOLUTE_COORDINATE_MAX)).round() as u16;
    let buttons = report.buttons;
    // Absolute position is always one report; only the signed-byte wheel
    // can require multiple reports.
    for wheel in report.wire_wheels() {
        transport.send_absolute_mouse(&AbsoluteMouseReport {
            x,
            y,
            buttons,
            wheel,
        })?;
    }
    Ok(())
}

fn send_relative<T: HidTransport>(
    report: &mut RelativeMouseOutput,
    transport: &mut T,
) -> Result<(), HidError> {
    let clear_wheel = transport.win98_workaround() && report.wheel.trunc() != 0.0;
    for chunk in report.wire_reports() {
        transport.send_relative_mouse(&chunk)?;
    }
    if clear_wheel {
        // Windows 98 latches the last nonzero relative wheel and reapplies it to
        // every following report until a wheel=0 report arrives. Follow the wheel
        // with a clear report so later motion or absolute reports cannot scroll.
        transport.send_relative_mouse(&RelativeMouseReport {
            dx: 0,
            dy: 0,
            buttons: report.buttons,
            wheel: 0,
        })?;
    }
    Ok(())
}
