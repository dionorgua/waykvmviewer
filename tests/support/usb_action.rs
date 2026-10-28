//! Cable requests and independent USB observations for hardware tests.
//!
//! Optional executable: <package root>/hardware-test-usb.
//! Arguments: host|target connect|disconnect. Exit 0 means action performed;
//! exit 100 explicitly asks for manual action. Missing executable also asks manually.
//! Scripts must reserve 100 for deliberate fallback, normalizing any command
//! failure that could otherwise return 100. Exit 2 is an error, never fallback.
//! Other failures abort the phase. Each invocation has a 10-second deadline.
//! Script output inherits the IDE console; stdin is disabled.
//! Callers observe USB state separately; helper success does not establish readiness.

use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

pub type TestResult<T> = Result<T, String>;

const MANUAL_TIMEOUT: Duration = Duration::from_secs(60);
pub(super) const AUTOMATED_TIMEOUT: Duration = Duration::from_secs(5);
const MANUAL_REQUIRED_EXIT_CODE: i32 = 100;
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbEndpoint {
    Host,
    Target,
}

impl UsbEndpoint {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Target => "target",
        }
    }
}

pub(super) fn prompt(message: &str) -> TestResult<()> {
    let mut stderr = io::stderr().lock();
    writeln!(stderr, "{message}").map_err(|error| format!("Write prompt: {error}"))?;
    stderr
        .flush()
        .map_err(|error| format!("Flush prompt: {error}"))
}

#[derive(Clone, Copy, Debug)]
pub enum UsbAction {
    Connect,
    Disconnect,
}

impl UsbAction {
    fn name(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Disconnect => "disconnect",
        }
    }
}

/// Requests one cable action and returns its observation timeout. The caller
/// observes USB state separately. Call off the Wayland thread.
pub fn request_usb(endpoint: UsbEndpoint, action: UsbAction) -> TestResult<Duration> {
    let action = action.name();
    let helper = Path::new(env!("CARGO_MANIFEST_DIR")).join("hardware-test-usb");
    let automated = match helper.try_exists() {
        Ok(true) => {
            prompt(&format!("[AUTOMATION] {} {action}", endpoint.name()))?;
            let mut command = Command::new(&helper);
            command.current_dir(env!("CARGO_MANIFEST_DIR"));
            command.args([endpoint.name(), action]);
            automation_completed(run_helper(&mut command, Duration::from_secs(10))?)?
        }
        Ok(false) => false,
        Err(error) => return Err(format!("Inspect {}: {error}", helper.display())),
    };
    if !automated {
        prompt(&format!(
            "[ACTION] Please {action} {} USB (waiting up to {} seconds)",
            endpoint.name().to_uppercase(),
            MANUAL_TIMEOUT.as_secs()
        ))?;
    }
    Ok(if automated {
        AUTOMATED_TIMEOUT
    } else {
        MANUAL_TIMEOUT
    })
}

fn automation_completed(status: ExitStatus) -> TestResult<bool> {
    match status.code() {
        Some(0) => Ok(true),
        Some(MANUAL_REQUIRED_EXIT_CODE) => Ok(false),
        _ => Err(format!(
            "USB helper failed: {status}; see its console output"
        )),
    }
}

fn run_helper(command: &mut Command, timeout: Duration) -> TestResult<ExitStatus> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| format!("Launch USB helper: {error}"))?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(
                    POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())),
                );
            }
            result => {
                // Always reap the direct child on timeout or wait failure.
                let killed = child.kill();
                let reaped = child.wait();
                return Err(format!(
                    "USB helper timed out or wait failed ({result:?}); kill: {killed:?}; reap: {reaped:?}. Helpers must not leave background actions running"
                ));
            }
        }
    }
}

/// Polls observations, not actions: the caller sends each cable request once.
/// The closure must remain quick; device transactions have their own deadlines.
pub(crate) fn wait_for<T>(
    description: &str,
    timeout: Duration,
    mut observe: impl FnMut() -> TestResult<Option<T>>,
) -> TestResult<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if Instant::now() >= deadline {
            return Err(format!("Timed out: {description}"));
        }
        if let Some(value) = observe()? {
            log::debug!("observed: {description}");
            return Ok(value);
        }
        std::thread::sleep(POLL_INTERVAL.min(deadline.saturating_duration_since(Instant::now())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_wait_returns_ready_propagates_errors_and_obeys_deadline() {
        assert_eq!(
            wait_for("ready", Duration::from_secs(1), || Ok(Some(42))).unwrap(),
            42
        );
        let error = wait_for::<()>("failed", Duration::from_secs(1), || {
            Err("wrong USB port".into())
        })
        .unwrap_err();
        assert_eq!(error, "wrong USB port");
        let error = wait_for::<()>("input readiness", Duration::ZERO, || {
            panic!("Must not observe after the deadline")
        })
        .unwrap_err();
        assert_eq!(error, "Timed out: input readiness");
    }

    #[test]
    fn helper_status_distinguishes_automation_manual_and_failure() {
        for (exit, expected) in [
            ("0", Some(true)),
            ("100", Some(false)),
            ("1", None),
            ("2", None),
        ] {
            let mut command = Command::new("/bin/sh");
            command.args(["-c", &format!("exit {exit}")]);
            let status = run_helper(&mut command, Duration::from_secs(2)).unwrap();
            match expected {
                Some(expected) => assert_eq!(automation_completed(status).unwrap(), expected),
                None => assert!(automation_completed(status).is_err()),
            }
        }
    }

    #[test]
    fn helper_timeout_kills_and_reaps_child() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "exec sleep 60"]);
        let error = run_helper(&mut command, Duration::ZERO).unwrap_err();
        assert!(error.contains("kill: Ok(())"), "{error}");
        assert!(error.contains("reap: Ok("), "{error}");
    }

    #[test]
    fn errexit_status_two_is_failure_not_manual_fallback() {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", "set -e; (exit 2); exit 0"]);
        let status = run_helper(&mut command, Duration::from_secs(2)).unwrap();
        assert_eq!(status.code(), Some(2));
        assert!(automation_completed(status).is_err());
    }
}
