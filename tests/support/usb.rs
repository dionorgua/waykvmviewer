//! Cable requests and independent USB observations for hardware tests.
//!
//! Optional executable: <package root>/hardware-test-usb.
//! Arguments: host|target connect|disconnect. Exit 0 means action performed;
//! exit 100 explicitly asks for manual action. Missing executable also asks manually.
//! Scripts must reserve 100 for deliberate fallback, normalizing any command
//! failure that could otherwise return 100. Exit 2 is an error, never fallback.
//! Other failures abort the phase. Each invocation has a 10-second deadline.
//! Script output inherits the IDE console; stdin is disabled.
//! Requests wait for independently observed USB state, not protocol readiness.

use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use waykvmviewer::device::Device;
use waykvmviewer::discovery::discover;
use waykvmviewer::hardware::Ch9329HidTransport;
use waykvmviewer::hardware::serial_io::SerialIo;

pub type TestResult<T> = Result<T, String>;

const MANUAL_TIMEOUT: Duration = Duration::from_secs(60);
const AUTOMATED_TIMEOUT: Duration = Duration::from_secs(5);
const MANUAL_REQUIRED_EXIT_CODE: i32 = 100;
const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsbEndpoint {
    Host,
    Target,
}

impl UsbEndpoint {
    fn name(self) -> &'static str {
        match self {
            Self::Host => "host",
            Self::Target => "target",
        }
    }

    fn product_id(self) -> &'static str {
        match self {
            Self::Host => "fe0c",
            Self::Target => "fe00",
        }
    }
}

fn prompt(message: &str) -> TestResult<()> {
    let mut stderr = io::stderr().lock();
    writeln!(stderr, "{message}").map_err(|error| format!("Write prompt: {error}"))?;
    stderr
        .flush()
        .map_err(|error| format!("Flush prompt: {error}"))
}

fn request_usb(endpoint: UsbEndpoint, action: &str) -> TestResult<Duration> {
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
fn wait_for<T>(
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

fn usb_paths(endpoint: UsbEndpoint) -> TestResult<Vec<PathBuf>> {
    let mut enumerator =
        udev::Enumerator::new().map_err(|error| format!("Create USB enumeration: {error}"))?;
    enumerator
        .match_subsystem("usb")
        .and_then(|()| enumerator.match_attribute("idVendor", "1a86"))
        .and_then(|()| enumerator.match_attribute("idProduct", endpoint.product_id()))
        .map_err(|error| format!("Configure USB enumeration: {error}"))?;
    let devices = enumerator
        .scan_devices()
        .map_err(|error| format!("Enumerate USB devices: {error}"))?;
    Ok(devices
        .map(|device| device.syspath().to_path_buf())
        .collect())
}

/// Physical USB port paths are fixture identity, not persistent device identity.
/// All reconnects must use the original ports. No production Device fields change.
pub struct UsbFixture {
    host: PathBuf,
    target: PathBuf,
}

impl UsbFixture {
    pub fn discover() -> TestResult<Self> {
        fn single(endpoint: UsbEndpoint) -> TestResult<PathBuf> {
            let mut paths = usb_paths(endpoint)?;
            if paths.len() != 1 {
                return Err(format!(
                    "Expected exactly one {} USB device. Connect both ends of one KVM-Go to this PC; found {paths:?}",
                    endpoint.name()
                ));
            }
            Ok(paths.remove(0))
        }
        Ok(Self {
            host: single(UsbEndpoint::Host)?,
            target: single(UsbEndpoint::Target)?,
        })
    }

    pub fn is_present(&self, endpoint: UsbEndpoint) -> TestResult<bool> {
        let expected = self.usb_path(endpoint);
        let paths = usb_paths(endpoint)?;
        if paths.iter().any(|path| path != expected) {
            return Err(format!(
                "Unexpected {} USB device or port: {paths:?}; expected {}",
                endpoint.name(),
                expected.display()
            ));
        }
        Ok(paths.iter().any(|path| path == expected))
    }

    pub fn usb_path(&self, endpoint: UsbEndpoint) -> &Path {
        match endpoint {
            UsbEndpoint::Host => &self.host,
            UsbEndpoint::Target => &self.target,
        }
    }

    pub fn request_usb_connect(&self, endpoint: UsbEndpoint) -> TestResult<()> {
        self.request_usb_state(endpoint, true)
    }

    pub fn request_usb_disconnect(&self, endpoint: UsbEndpoint) -> TestResult<()> {
        self.request_usb_state(endpoint, false)
    }

    fn request_usb_state(&self, endpoint: UsbEndpoint, connected: bool) -> TestResult<()> {
        // Already in the requested state: no script invocation or cable prompt.
        // On observation failure, still request the action (important for restoration).
        if matches!(self.is_present(endpoint), Ok(present) if present == connected) {
            return Ok(());
        }
        let action = if connected { "connect" } else { "disconnect" };
        let timeout = request_usb(endpoint, action)?;
        wait_for(
            &format!("{} USB connected={connected}", endpoint.name()),
            timeout,
            || Ok((self.is_present(endpoint)? == connected).then_some(())),
        )
    }

    /// Rediscover the tty node after replug; wait for udev permissions, but do not
    /// retry protocol commands here. Returned I/O has not been synchronized.
    pub fn open_host_io(&self) -> TestResult<SerialIo> {
        let mut last_open_error = None;
        let result = wait_for(
            "original HOST tty and read/write access",
            AUTOMATED_TIMEOUT,
            || {
                if !self.is_present(UsbEndpoint::Host)? {
                    return Ok(None);
                }
                let devices = discover().map_err(|error| format!("Discover HOST tty: {error}"))?;
                let candidates = Ch9329HidTransport::find(&devices);
                if candidates.len() > 1 {
                    return Err(format!("Ambiguous HOST tty endpoints: {candidates:?}"));
                }
                let Some(device) = candidates.first() else {
                    return Ok(None);
                };
                if usb_parent(device)? != self.host {
                    return Err("Rediscovered HOST tty belongs to another USB port".into());
                }
                match SerialIo::open(device) {
                    Ok(io) => Ok(Some(io)),
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::PermissionDenied | io::ErrorKind::NotFound
                        ) =>
                    {
                        let message = error.to_string();
                        if last_open_error.as_ref() != Some(&message) {
                            prompt(&format!("[WAITING] {message}"))?;
                        }
                        last_open_error = Some(message);
                        Ok(None)
                    }
                    Err(error) => Err(format!(
                        "Open rediscovered HOST: {error}; close other controller clients"
                    )),
                }
            },
        );
        result.map_err(|error| format!("{error}; last open error: {last_open_error:?}"))
    }
}

fn usb_parent(device: &Device) -> TestResult<PathBuf> {
    let mut enumerator = udev::Enumerator::new().map_err(|error| error.to_string())?;
    enumerator
        .match_subsystem("tty")
        .map_err(|error| error.to_string())?;
    for node in enumerator
        .scan_devices()
        .map_err(|error| error.to_string())?
    {
        if node.devnode() == Some(device.devnode.as_path()) {
            return node
                .parent_with_subsystem_devtype("usb", "usb_device")
                .map_err(|error| error.to_string())?
                .map(|parent| parent.syspath().to_path_buf())
                .ok_or_else(|| format!("No USB parent for {}", device.devnode.display()));
        }
    }
    Err(format!(
        "HOST tty disappeared: {}",
        device.devnode.display()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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
