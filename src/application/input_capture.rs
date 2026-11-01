//! Requested versus confirmed native capture, with stale-result protection.

use super::ui_status::{InputMode, InputModeStatus};
use std::time::{Duration, Instant};

pub(super) const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct CaptureId(u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Request {
    pub(crate) id: CaptureId,
    pub(crate) mode: InputMode,
}

impl Default for Request {
    fn default() -> Self {
        Self {
            id: CaptureId::default(),
            mode: InputMode::Absolute,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum EndReason {
    Requested,
    Unsupported,
    Unavailable,
    FocusLost,
    PointerLost,
    Revoked,
    TimedOut,
    Closing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Status {
    Pending,
    Active,
    Ended(EndReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Update {
    pub(crate) id: CaptureId,
    pub(crate) status: Status,
}

enum Phase {
    Absolute,
    Pending(Instant),
    Active,
}

pub(super) struct Control {
    request: Request,
    phase: Phase,
}

impl Default for Control {
    fn default() -> Self {
        Self {
            request: Request::default(),
            phase: Phase::Absolute,
        }
    }
}

pub(super) enum Effect {
    Activated,
    Fallback { request: Request, reason: EndReason },
}

impl Control {
    pub(super) fn mode_status(&self, mode: InputMode, hid_ready: bool) -> InputModeStatus {
        if hid_ready && (mode == InputMode::Absolute || self.active_id().is_some()) {
            InputModeStatus::Available(mode)
        } else {
            InputModeStatus::Unavailable(mode)
        }
    }

    pub(super) fn active_id(&self) -> Option<CaptureId> {
        matches!(self.phase, Phase::Active).then_some(self.request.id)
    }

    pub(super) fn select(&mut self, mode: InputMode, now: Instant) -> Option<Request> {
        if self.request.mode == mode {
            return None;
        }
        // An internal request identity, never supplied by devices or user input.
        self.request.id.0 = self
            .request
            .id
            .0
            .checked_add(1)
            .expect("Capture request IDs exhausted");
        self.request.mode = mode;
        self.phase = match mode {
            InputMode::Absolute => Phase::Absolute,
            InputMode::Relative => Phase::Pending(now + ACTIVATION_TIMEOUT),
        };
        Some(self.request)
    }

    pub(super) fn feedback(&mut self, update: Update, now: Instant) -> Option<Effect> {
        if update.id != self.request.id || self.request.mode != InputMode::Relative {
            return None;
        }
        match update.status {
            Status::Active if matches!(self.phase, Phase::Pending(_)) => {
                self.phase = Phase::Active;
                Some(Effect::Activated)
            }
            Status::Ended(reason) => self.fallback(reason, now),
            _ => None,
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match self.phase {
            Phase::Pending(deadline) => Some(deadline),
            _ => None,
        }
    }

    pub(super) fn expire(&mut self, now: Instant) -> Option<Effect> {
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            self.fallback(EndReason::TimedOut, now)
        } else {
            None
        }
    }

    fn fallback(&mut self, reason: EndReason, now: Instant) -> Option<Effect> {
        self.select(InputMode::Absolute, now)
            .map(|request| Effect::Fallback { request, reason })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(request: Request, status: Status) -> Update {
        Update {
            id: request.id,
            status,
        }
    }

    #[test]
    fn mode_indicator_requires_hid_and_confirmed_relative_capture() {
        let now = Instant::now();
        let mut capture = Control::default();
        assert_eq!(
            capture.mode_status(InputMode::Absolute, true),
            InputModeStatus::Available(InputMode::Absolute)
        );
        assert_eq!(
            capture.mode_status(InputMode::Absolute, false),
            InputModeStatus::Unavailable(InputMode::Absolute)
        );
        let request = capture.select(InputMode::Relative, now).unwrap();
        assert_eq!(
            capture.mode_status(InputMode::Relative, true),
            InputModeStatus::Unavailable(InputMode::Relative)
        );
        capture.feedback(update(request, Status::Active), now);
        assert_eq!(
            capture.mode_status(InputMode::Relative, true),
            InputModeStatus::Available(InputMode::Relative)
        );
        assert_eq!(
            capture.mode_status(InputMode::Relative, false),
            InputModeStatus::Unavailable(InputMode::Relative)
        );
        capture.feedback(update(request, Status::Ended(EndReason::Revoked)), now);
        assert_eq!(
            capture.mode_status(InputMode::Relative, true),
            InputModeStatus::Unavailable(InputMode::Relative)
        );
    }

    #[test]
    fn pending_confirmation_does_not_refresh_deadline_and_active_announces_once() {
        let now = Instant::now();
        let mut capture = Control::default();
        let request = capture.select(InputMode::Relative, now).unwrap();
        assert_eq!(capture.active_id(), None);
        assert!(
            capture
                .feedback(update(request, Status::Pending), now)
                .is_none()
        );
        assert_eq!(capture.deadline(), Some(now + ACTIVATION_TIMEOUT));
        assert!(
            capture
                .select(InputMode::Relative, now + Duration::from_secs(1))
                .is_none()
        );
        assert_eq!(capture.deadline(), Some(now + ACTIVATION_TIMEOUT));
        assert!(matches!(
            capture.feedback(update(request, Status::Active), now),
            Some(Effect::Activated)
        ));
        assert_eq!(capture.deadline(), None);
        assert_eq!(capture.active_id(), Some(request.id));
        assert!(
            capture
                .feedback(update(request, Status::Active), now)
                .is_none()
        );
        assert!(capture.expire(now + ACTIVATION_TIMEOUT).is_none());
    }

    #[test]
    fn activation_timeout_cancels_with_a_new_request_and_rejects_late_success() {
        let now = Instant::now();
        let mut capture = Control::default();
        let request = capture.select(InputMode::Relative, now).unwrap();
        assert!(
            capture
                .expire(now + ACTIVATION_TIMEOUT - Duration::from_nanos(1))
                .is_none()
        );
        let Some(Effect::Fallback {
            request: cancel,
            reason,
        }) = capture.expire(now + ACTIVATION_TIMEOUT)
        else {
            panic!("Expected timeout");
        };
        assert_eq!(reason, EndReason::TimedOut);
        assert_eq!(cancel.mode, InputMode::Absolute);
        assert_ne!(cancel.id, request.id);
        assert_eq!(capture.deadline(), None);
        assert!(
            capture
                .feedback(update(request, Status::Active), now)
                .is_none()
        );
        assert!(capture.select(InputMode::Absolute, now).is_none());
    }

    #[test]
    fn cancelled_or_revoked_session_cannot_change_a_new_capture() {
        let now = Instant::now();
        let mut capture = Control::default();
        let first = capture.select(InputMode::Relative, now).unwrap();
        capture.select(InputMode::Absolute, now).unwrap();
        let second = capture.select(InputMode::Relative, now).unwrap();
        for status in [Status::Active, Status::Ended(EndReason::Revoked)] {
            assert!(capture.feedback(update(first, status), now).is_none());
        }
        assert!(matches!(
            capture.feedback(update(second, Status::Active), now),
            Some(Effect::Activated)
        ));
        let Some(Effect::Fallback { request, reason }) =
            capture.feedback(update(second, Status::Ended(EndReason::Revoked)), now)
        else {
            panic!("Expected fallback");
        };
        assert_eq!(request.mode, InputMode::Absolute);
        assert_eq!(capture.active_id(), None);
        assert_eq!(reason, EndReason::Revoked);
        assert!(
            capture
                .feedback(update(second, Status::Active), now)
                .is_none()
        );
    }

    #[test]
    fn unsupported_or_missing_devices_return_to_absolute_without_retrying() {
        for reason in [EndReason::Unsupported, EndReason::Unavailable] {
            let now = Instant::now();
            let mut capture = Control::default();
            let request = capture.select(InputMode::Relative, now).unwrap();
            assert!(matches!(
                capture.feedback(update(request, Status::Ended(reason)), now),
                Some(Effect::Fallback {
                    request: Request {
                        mode: InputMode::Absolute,
                        ..
                    },
                    ..
                })
            ));
            assert_eq!(capture.deadline(), None);
            assert!(capture.select(InputMode::Absolute, now).is_none());
        }
    }
}
