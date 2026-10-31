//! One-shot native grabs; application control decides when to request another.

use super::Ui;
use crate::application::{
    input_capture::{CaptureId, EndReason, Request, Status, Update},
    pointer::{PointerEvent, RelativeEvent},
    ui_status::InputMode,
};
use crate::hid_input::RelativeMotion;
use smithay_client_toolkit::reexports::protocols::wp::{
    keyboard_shortcuts_inhibit::zv1::client::{
        zwp_keyboard_shortcuts_inhibit_manager_v1 as shortcuts,
        zwp_keyboard_shortcuts_inhibitor_v1 as inhibitor,
    },
    pointer_constraints::zv1::client::{
        zwp_locked_pointer_v1 as locked_pointer, zwp_pointer_constraints_v1 as constraints,
    },
    relative_pointer::zv1::client::{
        zwp_relative_pointer_manager_v1 as relative_manager,
        zwp_relative_pointer_v1 as relative_pointer,
    },
};
use wayland_client::{
    Connection, Dispatch, QueueHandle, delegate_noop,
    globals::GlobalList,
    protocol::{wl_pointer::WlPointer, wl_seat::WlSeat, wl_surface::WlSurface},
};

pub(super) struct Capture {
    constraints: Option<constraints::ZwpPointerConstraintsV1>,
    shortcuts: Option<shortcuts::ZwpKeyboardShortcutsInhibitManagerV1>,
    relative: Option<relative_manager::ZwpRelativePointerManagerV1>,
    qh: QueueHandle<Ui>,
    session: Option<Session>,
    notify: Box<dyn Fn(Update) + Send>,
}

struct Session {
    id: CaptureId,
    seat: WlSeat,
    pointer: WlPointer,
    lock: locked_pointer::ZwpLockedPointerV1,
    inhibitor: inhibitor::ZwpKeyboardShortcutsInhibitorV1,
    relative: relative_pointer::ZwpRelativePointerV1,
    activation: Activation,
}

/// Independent protocol confirmations: neither alone establishes capture.
#[derive(Default)]
struct Activation {
    locked: bool,
    inhibited: bool,
}

#[derive(Clone, Copy)]
enum Confirmation {
    PointerLocked,
    ShortcutsInhibited,
}

impl Activation {
    fn is_active(&self) -> bool {
        self.locked && self.inhibited
    }

    fn confirm(&mut self, confirmation: Confirmation) -> bool {
        let was_active = self.locked && self.inhibited;
        match confirmation {
            Confirmation::PointerLocked => self.locked = true,
            Confirmation::ShortcutsInhibited => self.inhibited = true,
        }
        !was_active && self.locked && self.inhibited
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.relative.destroy();
        self.lock.destroy();
        self.inhibitor.destroy();
    }
}

impl Capture {
    pub(super) fn new(
        globals: &GlobalList,
        qh: &QueueHandle<Ui>,
        notify: impl Fn(Update) + Send + 'static,
    ) -> Self {
        Self {
            constraints: globals.bind(qh, 1..=1, ()).ok(),
            shortcuts: globals.bind(qh, 1..=1, ()).ok(),
            relative: globals.bind(qh, 1..=1, ()).ok(),
            qh: qh.clone(),
            session: None,
            notify: Box::new(notify),
        }
    }

    pub(super) fn request(
        &mut self,
        request: Request,
        surface: &WlSurface,
        seat: Option<WlSeat>,
        pointer: Option<WlPointer>,
    ) {
        drop(self.session.take());
        let status = if request.mode == InputMode::Absolute {
            Status::Ended(EndReason::Requested)
        } else if let (Some(constraints), Some(shortcuts), Some(relative)) =
            (&self.constraints, &self.shortcuts, &self.relative)
        {
            if let (Some(seat), Some(pointer)) = (seat, pointer) {
                let lock = constraints.lock_pointer(
                    surface,
                    &pointer,
                    None,
                    constraints::Lifetime::Oneshot,
                    &self.qh,
                    request.id,
                );
                let inhibitor = shortcuts.inhibit_shortcuts(surface, &seat, &self.qh, request.id);
                let relative = relative.get_relative_pointer(&pointer, &self.qh, request.id);
                self.session = Some(Session {
                    id: request.id,
                    seat,
                    pointer,
                    lock,
                    inhibitor,
                    relative,
                    activation: Activation::default(),
                });
                Status::Pending
            } else {
                Status::Ended(EndReason::Unavailable)
            }
        } else {
            Status::Ended(EndReason::Unsupported)
        };
        (self.notify)(Update {
            id: request.id,
            status,
        });
    }

    pub(super) fn end(&mut self, reason: EndReason) {
        if let Some(session) = self.session.take() {
            let id = session.id;
            drop(session);
            (self.notify)(Update {
                id,
                status: Status::Ended(reason),
            });
        }
    }

    pub(super) fn relative_id(&self, pointer: &WlPointer) -> Option<CaptureId> {
        self.session
            .as_ref()
            .filter(|session| &session.pointer == pointer && session.activation.is_active())
            .map(|session| session.id)
    }

    pub(super) fn seat_lost(&mut self, seat: &WlSeat, reason: EndReason) {
        if self
            .session
            .as_ref()
            .is_some_and(|session| &session.seat == seat)
        {
            self.end(reason);
        }
    }

    pub(super) fn pointer_lost(&mut self, pointer: &WlPointer) {
        if self
            .session
            .as_ref()
            .is_some_and(|session| &session.pointer == pointer)
        {
            self.end(EndReason::PointerLost);
        }
    }

    fn confirmation(&mut self, id: CaptureId, confirmation: Confirmation) {
        let Some(session) = self.session.as_mut().filter(|session| session.id == id) else {
            return;
        };
        if session.activation.confirm(confirmation) {
            (self.notify)(Update {
                id,
                status: Status::Active,
            });
        }
    }

    fn revoked(&mut self, id: CaptureId) {
        if self
            .session
            .as_ref()
            .is_some_and(|session| session.id == id)
        {
            self.end(EndReason::Revoked);
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        drop(self.session.take());
        if let Some(manager) = &self.constraints {
            manager.destroy();
        }
        if let Some(manager) = &self.shortcuts {
            manager.destroy();
        }
        if let Some(manager) = &self.relative {
            manager.destroy();
        }
    }
}

impl Dispatch<locked_pointer::ZwpLockedPointerV1, CaptureId> for Ui {
    fn event(
        ui: &mut Self,
        _: &locked_pointer::ZwpLockedPointerV1,
        event: locked_pointer::Event,
        id: &CaptureId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            locked_pointer::Event::Locked => ui
                .input_capture
                .confirmation(*id, Confirmation::PointerLocked),
            locked_pointer::Event::Unlocked => ui.input_capture.revoked(*id),
            _ => (),
        }
    }
}

impl Dispatch<inhibitor::ZwpKeyboardShortcutsInhibitorV1, CaptureId> for Ui {
    fn event(
        ui: &mut Self,
        _: &inhibitor::ZwpKeyboardShortcutsInhibitorV1,
        event: inhibitor::Event,
        id: &CaptureId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            inhibitor::Event::Active => ui
                .input_capture
                .confirmation(*id, Confirmation::ShortcutsInhibited),
            inhibitor::Event::Inactive => ui.input_capture.revoked(*id),
            _ => (),
        }
    }
}

delegate_noop!(Ui: ignore constraints::ZwpPointerConstraintsV1);
delegate_noop!(Ui: ignore shortcuts::ZwpKeyboardShortcutsInhibitManagerV1);
delegate_noop!(Ui: ignore relative_manager::ZwpRelativePointerManagerV1);

impl Dispatch<relative_pointer::ZwpRelativePointerV1, CaptureId> for Ui {
    fn event(
        ui: &mut Self,
        _: &relative_pointer::ZwpRelativePointerV1,
        event: relative_pointer::Event,
        id: &CaptureId,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(session) = ui
            .input_capture
            .session
            .as_ref()
            .filter(|session| session.id == *id && session.activation.is_active())
        else {
            return;
        };
        if let relative_pointer::Event::RelativeMotion {
            dx_unaccel,
            dy_unaccel,
            ..
        } = event
        {
            (ui.pointer_event)(PointerEvent::Relative {
                capture: session.id,
                event: RelativeEvent::Motion(RelativeMotion {
                    dx: dx_unaccel,
                    dy: dy_unaccel,
                }),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_both_confirmations_in_either_order_and_announces_once() {
        use Confirmation::{PointerLocked, ShortcutsInhibited};
        for (first, second) in [
            (PointerLocked, ShortcutsInhibited),
            (ShortcutsInhibited, PointerLocked),
        ] {
            let mut activation = Activation::default();
            assert!(!activation.confirm(first));
            assert!(!activation.confirm(first));
            assert!(activation.confirm(second));
            assert!(!activation.confirm(second));
            assert!(!activation.confirm(first));
        }
    }
}
