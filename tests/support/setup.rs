//! Optional baseline setup for tests that do not assert connection recovery.

use crate::support::DEFAULT_TRANSACTION_TIMEOUT;
use crate::support::usb::{TestResult, UsbFixture};
use std::time::Duration;
use waykvmviewer::hardware::ch9329_session::Ch9329Session;
use waykvmviewer::hardware::hid_error::{HidConnectionError, HidError};

/// Baseline setup for input tests, before grabbing TARGET nodes or sending input.
/// Unlike open_synchronized_host, this handles one recovery-requested
/// reopen. Reconnect and recovery assertions must use the direct open path.
pub fn open_host_for_setup(fixture: &UsbFixture) -> TestResult<Ch9329Session> {
    let io = fixture.open_host_io()?;
    let initial = Ch9329Session::new_for_controller(
        Box::new(io),
        DEFAULT_TRANSACTION_TIMEOUT,
        fixture.controller_kind(),
    );
    finish_setup(initial, || {
        // The failed constructor has dropped its I/O. Match explicit reboot's
        // settling interval before even opening the rediscovered tty.
        std::thread::sleep(Duration::from_secs(3));
        open_host_without_reset_recovery(fixture)
    })
}

/// One fresh session after reset, without permitting another reset or mode write
/// to change the state whose recovery or enumeration the test is checking.
pub fn open_host_without_reset_recovery(fixture: &UsbFixture) -> TestResult<Ch9329Session> {
    let io = fixture.open_host_io()?;
    Ch9329Session::new_without_reset_recovery(
        Box::new(io),
        DEFAULT_TRANSACTION_TIMEOUT,
        fixture.controller_kind(),
    )
    .map_err(|error| format!("HOST synchronization failed; reset recovery is disabled: {error:?}"))
}

fn finish_setup<T>(
    initial: Result<T, HidError>,
    reopen: impl FnOnce() -> TestResult<T>,
) -> TestResult<T> {
    match initial {
        Ok(session) => Ok(session),
        Err(HidError::ConnectionFailed(HidConnectionError::ReopenRequired(reason))) => {
            log::info!(
                "HOST setup requires reopening: {reason}; waiting three seconds, then trying one fresh session without reset recovery"
            );
            reopen().map_err(|error| format!("HOST setup requested reopen ({reason}); {error}"))
        }
        Err(error) => Err(format!("HOST setup synchronization failed: {error:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_reopens_only_when_synchronization_explicitly_requests_it() {
        assert_eq!(
            finish_setup(Ok(7), || panic!("Healthy setup must not reopen")),
            Ok(7)
        );

        for reason in [
            "Reboot acknowledged",
            "Reboot recovery I/O failed: Device disconnected",
            "Reboot attempts exhausted",
        ] {
            let initial = Err(HidError::ConnectionFailed(
                HidConnectionError::ReopenRequired(reason.into()),
            ));
            let mut attempts = 0;
            let session = finish_setup(initial, || {
                attempts += 1;
                Ok(9)
            });
            assert_eq!(session, Ok(9));
            assert_eq!(attempts, 1);
        }

        for error in [
            HidError::ConnectionFailed(HidConnectionError::Timeout),
            HidError::ConnectionFailed(HidConnectionError::Disconnected),
            HidError::ConnectionFailed(HidConnectionError::Protocol("Wrong ACK".into())),
            HidError::ConnectionFailed(HidConnectionError::IncompatibleDevice(
                "Unknown controller".into(),
            )),
            HidError::Rejected { status: 0xe5 },
            HidError::UnsupportedCommand,
        ] {
            assert!(
                finish_setup::<()>(Err(error), || panic!("Unrelated errors must not reopen"))
                    .is_err()
            );
        }
    }

    #[test]
    fn setup_returns_a_failed_reopen_without_retrying() {
        let initial = Err(HidError::ConnectionFailed(
            HidConnectionError::ReopenRequired("Reset disconnected".into()),
        ));
        let mut attempts = 0;
        let error = finish_setup::<()>(initial, || {
            attempts += 1;
            Err("Fresh session failed; reset recovery is disabled".into())
        })
        .unwrap_err();
        assert_eq!(attempts, 1);
        assert!(error.contains("Reset disconnected"));
        assert!(error.contains("Fresh session failed"));
    }
}
