//! Independent USB fixture observations and HOST transport readiness.

pub(crate) use super::usb_action::wait_for;
use super::usb_action::{AUTOMATED_TIMEOUT, UsbAction, prompt, request_usb};
pub use super::usb_action::{TestResult, UsbEndpoint};
use std::io;
use std::path::{Path, PathBuf};
use waykvmviewer::device::{Device, UsbId};
use waykvmviewer::discovery::discover;
use waykvmviewer::hardware::Ch9329HidTransport;
use waykvmviewer::hardware::serial_io::SerialIo;

fn usb_paths(device: &UsbDevice) -> TestResult<Vec<PathBuf>> {
    let mut enumerator =
        udev::Enumerator::new().map_err(|error| format!("Create USB enumeration: {error}"))?;
    let vendor = format!("{:04x}", device.id.vendor_id);
    let product = format!("{:04x}", device.id.product_id);
    enumerator
        .match_subsystem("usb")
        .and_then(|()| enumerator.match_attribute("idVendor", &vendor))
        .and_then(|()| enumerator.match_attribute("idProduct", &product))
        .map_err(|error| format!("Configure USB enumeration: {error}"))?;
    let devices = enumerator
        .scan_devices()
        .map_err(|error| format!("Enumerate USB devices: {error}"))?;
    Ok(devices
        .map(|device| device.syspath().to_path_buf())
        .collect())
}

/// Snapshot of a physical USB ancestor selected by production endpoint matching.
struct UsbDevice {
    path: PathBuf,
    id: UsbId,
}

fn select_usb_device(endpoint: UsbEndpoint, candidates: &[&Device]) -> TestResult<UsbDevice> {
    let Some(device) = candidates.first() else {
        return Err(format!(
            "No {} endpoint discovered; connect both USB ends and check their drivers",
            endpoint.name()
        ));
    };
    if candidates.iter().any(|candidate| {
        candidate.usb_syspath != device.usb_syspath || candidate.usb_id != device.usb_id
    }) {
        return Err(format!(
            "Ambiguous {} USB devices: {candidates:?}",
            endpoint.name()
        ));
    }
    Ok(UsbDevice {
        path: device.usb_syspath.clone(),
        id: device.usb_id,
    })
}

/// Captures the original USB ancestors through production discovery/matching.
/// Attachment paths identify fixture ports, not persistent hardware identities.
pub struct UsbFixture {
    host: UsbDevice,
    target: UsbDevice,
}

impl UsbFixture {
    pub fn discover() -> TestResult<Self> {
        let devices = discover().map_err(|error| format!("Discover fixture endpoints: {error}"))?;
        Ok(Self {
            host: select_usb_device(UsbEndpoint::Host, &Ch9329HidTransport::find(&devices))?,
            target: select_usb_device(
                UsbEndpoint::Target,
                &Ch9329HidTransport::find_target_inputs(&devices),
            )?,
        })
    }

    pub fn is_present(&self, endpoint: UsbEndpoint) -> TestResult<bool> {
        let device = self.usb_device(endpoint);
        let expected = self.usb_path(endpoint);
        // Observe physical USB presence independently of tty/input readiness.
        let paths = usb_paths(device)?;
        if paths.iter().any(|path| path != expected) {
            return Err(format!(
                "Unexpected {} USB device or port: {paths:?}; expected {}",
                endpoint.name(),
                expected.display()
            ));
        }
        Ok(paths.iter().any(|path| path == expected))
    }

    fn usb_device(&self, endpoint: UsbEndpoint) -> &UsbDevice {
        match endpoint {
            UsbEndpoint::Host => &self.host,
            UsbEndpoint::Target => &self.target,
        }
    }

    pub fn usb_path(&self, endpoint: UsbEndpoint) -> &Path {
        &self.usb_device(endpoint).path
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
        let action = if connected {
            UsbAction::Connect
        } else {
            UsbAction::Disconnect
        };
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
                if device.usb_syspath != self.host.path {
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

#[cfg(test)]
mod tests {
    use super::*;
    use waykvmviewer::device::Subsystem;

    #[test]
    fn fixture_selection_captures_metadata_and_groups_nodes_by_usb_ancestor() {
        // Deliberately unrelated IDs: the fixture must retain discovered values.
        let first = Device {
            subsystem: Subsystem::Input,
            devnode: "/dev/input/event4".into(),
            usb_id: UsbId {
                vendor_id: 0x1234,
                product_id: 0x5678,
            },
            usb_syspath: "/sys/devices/usb1/1-2".into(),
            usb_link_speed_kbps: None,
        };
        let mut second = Device {
            devnode: "/dev/input/event5".into(),
            usb_syspath: first.usb_syspath.clone(),
            usb_link_speed_kbps: None,
            usb_id: first.usb_id,
            subsystem: Subsystem::Input,
        };
        let selected = select_usb_device(UsbEndpoint::Target, &[&first, &second]).unwrap();
        assert_eq!(selected.path, first.usb_syspath);
        assert_eq!(selected.id, first.usb_id);
        assert!(select_usb_device(UsbEndpoint::Target, &[]).is_err());
        second.usb_syspath = "/sys/devices/usb1/1-3".into();
        assert!(select_usb_device(UsbEndpoint::Target, &[&first, &second]).is_err());
        second.usb_syspath = first.usb_syspath.clone();
        second.usb_id.product_id = 0x9999;
        assert!(select_usb_device(UsbEndpoint::Target, &[&first, &second]).is_err());
    }
}
