pub mod connection;
pub mod target_hid;
pub mod usb;
pub mod usb_action;

use waykvmviewer::device::Device;
use waykvmviewer::discovery::discover;
use waykvmviewer::hardware::Ch9329HidTransport;
use waykvmviewer::hardware::ch9329_session::Ch9329Session;
pub use waykvmviewer::hardware::ch9329_session::DEFAULT_TRANSACTION_TIMEOUT;
use waykvmviewer::hardware::serial_io::SerialIo;

/// Initial discovery may overlap a previous test's reboot or USB restoration.
/// Retry missing endpoints once; enumeration and ambiguity failures stay fatal.
fn retry_missing_discovery<T>(
    description: &str,
    probe: impl FnMut() -> usb::TestResult<Option<T>>,
) -> usb::TestResult<T> {
    retry_missing_with(description, probe, || {
        std::thread::sleep(std::time::Duration::from_secs(3));
    })
}

fn retry_missing_with<T>(
    description: &str,
    mut probe: impl FnMut() -> usb::TestResult<Option<T>>,
    pause: impl FnOnce(),
) -> usb::TestResult<T> {
    if let Some(found) = probe()? {
        return Ok(found);
    }
    log::info!("Missing {description}; waiting three seconds before one discovery retry");
    pause();
    probe()?.ok_or_else(|| {
        format!(
            "Missing {description} after one three-second discovery retry; connect the required USB ends and check their drivers"
        )
    })
}

pub fn init_logging() {
    let _ = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,waykvmviewer=info,ch9329=info"),
    )
    .is_test(true)
    .try_init();
}

pub fn discover_controller() -> Device {
    retry_missing_discovery("supported HOST controller", || {
        let mut candidates = discover().map_err(|error| format!("Discover HOST: {error}"))?;
        candidates
            .retain(|device| !Ch9329HidTransport::find(std::slice::from_ref(device)).is_empty());
        match candidates.len() {
            0 | 1 => Ok(candidates.pop()),
            _ => Err(format!(
                "Ambiguous supported HOST controllers: {candidates:#?}"
            )),
        }
    })
    .expect("Unable to discover exactly one supported HOST controller")
}

pub fn open_io(device: &Device) -> SerialIo {
    Ch9329HidTransport::open_serial(device).unwrap_or_else(|error| {
        panic!(
            "Cannot open {}: {error}. Check tty read/write permission and other controller clients",
            device.devnode.display()
        );
    })
}

pub fn open_session(device: &Device) -> Ch9329Session {
    let kind = Ch9329HidTransport::controller_kind(
        device.usb_id().expect("HOST endpoint has no USB identity"),
    )
    .expect("Unsupported HOST controller identity");
    Ch9329Session::new_for_controller(Box::new(open_io(device)), DEFAULT_TRANSACTION_TIMEOUT, kind)
        .expect("Session construction/synchronization failed")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn missing_discovery_retries_once_and_stops_on_success_or_persistent_absence() {
        for (outcomes, expected_attempts, expected_pauses, expected) in [
            (vec![Some(7)], 1, 0, Some(7)),
            (vec![None, Some(9)], 2, 1, Some(9)),
            (vec![None, None], 2, 1, None),
        ] {
            let mut outcomes = VecDeque::from(outcomes);
            let mut attempts = 0;
            let mut pauses = 0;
            let result = retry_missing_with(
                "fixture endpoints",
                || {
                    attempts += 1;
                    Ok(outcomes.pop_front().expect("Too many discovery attempts"))
                },
                || pauses += 1,
            );
            assert_eq!(attempts, expected_attempts);
            assert_eq!(pauses, expected_pauses);
            match expected {
                Some(value) => assert_eq!(result, Ok(value)),
                None => assert!(
                    result
                        .unwrap_err()
                        .contains("Missing fixture endpoints after one")
                ),
            }
        }
    }

    #[test]
    fn discovery_errors_abort_without_another_pause_or_probe() {
        for error in ["Ambiguous HOST controllers", "Enumeration failed"] {
            for initially_missing in [false, true] {
                let mut attempts = 0;
                let mut pauses = 0;
                let result = retry_missing_with::<()>(
                    "fixture endpoints",
                    || {
                        attempts += 1;
                        if initially_missing && attempts == 1 {
                            Ok(None)
                        } else {
                            Err(error.into())
                        }
                    },
                    || pauses += 1,
                );
                assert_eq!(result, Err(error.into()));
                assert_eq!(attempts, if initially_missing { 2 } else { 1 });
                assert_eq!(pauses, usize::from(initially_missing));
            }
        }
    }
}
