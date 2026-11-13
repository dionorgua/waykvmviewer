//! Independent USB fixture observations and HOST transport readiness.

pub(crate) use super::usb_action::wait_for;
use super::usb_action::{AUTOMATED_TIMEOUT, UsbAction, prompt, request_usb};
pub use super::usb_action::{TestResult, UsbEndpoint};
use std::io;
use std::path::{Path, PathBuf};
use waykvmviewer::device::{Device, UsbId, UsbIdentity};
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

fn select_usb_device(
    endpoint: UsbEndpoint,
    candidates: &[&Device],
) -> TestResult<Option<UsbDevice>> {
    let Some(device) = candidates.first() else {
        return Ok(None);
    };
    let Some(usb) = device.usb.as_ref() else {
        return Err(format!(
            "{} candidate has no USB identity: {}",
            endpoint.name(),
            device.devnode.display()
        ));
    };
    if candidates.iter().any(|candidate| match &candidate.usb {
        Some(candidate_usb) => candidate_usb.syspath != usb.syspath || candidate_usb.id != usb.id,
        None => true,
    }) {
        return Err(format!(
            "Ambiguous {} USB devices: {candidates:?}",
            endpoint.name()
        ));
    }
    Ok(Some(UsbDevice {
        path: usb.syspath.clone(),
        id: usb.id,
    }))
}

/// Captures the original USB ancestors through production discovery/matching.
/// Attachment paths identify fixture ports, not persistent hardware identities.
pub struct UsbFixture {
    host: UsbDevice,
    target: UsbDevice,
}

impl UsbFixture {
    pub fn discover() -> TestResult<Self> {
        super::retry_missing_discovery("supported HOST and TARGET fixture endpoints", || {
            let devices =
                discover().map_err(|error| format!("Discover fixture endpoints: {error}"))?;
            Self::from_inventory(&devices)
        })
    }

    fn from_inventory(devices: &[Device]) -> TestResult<Option<Self>> {
        let host = select_usb_device(UsbEndpoint::Host, &Ch9329HidTransport::find(devices))?;
        let target = select_usb_device(
            UsbEndpoint::Target,
            &Ch9329HidTransport::find_target_inputs(devices),
        )?;
        log::debug!(
            "Fixture endpoint discovery: HOST present={}, TARGET present={}",
            host.is_some(),
            target.is_some()
        );
        Ok(host.zip(target).map(|(host, target)| Self { host, target }))
    }

    pub fn controller_kind(&self) -> waykvmviewer::hardware::ch9329_protocol::ControllerKind {
        Ch9329HidTransport::controller_kind(self.host.id)
            .expect("Fixture HOST was matched at discovery")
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
                if device.usb_syspath() != Some(self.host.path.as_path()) {
                    return Err("Rediscovered HOST tty belongs to another USB port".into());
                }
                match Ch9329HidTransport::open_serial(device) {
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
    fn fixture_inventory_distinguishes_missing_endpoints_from_ambiguity() {
        assert!(UsbFixture::from_inventory(&[]).unwrap().is_none());
        for (host_pid, target_pid) in [(0xfe0c, 0xfe00), (0x55d3, 0xe329), (0x7523, 0xe129)] {
            let host = Device {
                subsystem: Subsystem::Tty,
                devnode: "/dev/ttyUSB0".into(),
                usb: Some(UsbIdentity {
                    id: UsbId {
                        vendor_id: 0x1a86,
                        product_id: host_pid,
                    },
                    syspath: "/sys/devices/usb1/1-2".into(),
                    link_speed_kbps: None,
                }),
                name: None,
            };
            let target = Device {
                subsystem: Subsystem::Input,
                devnode: "/dev/input/event4".into(),
                usb: Some(UsbIdentity {
                    id: UsbId {
                        vendor_id: 0x1a86,
                        product_id: target_pid,
                    },
                    syspath: "/sys/devices/usb1/1-3".into(),
                    link_speed_kbps: None,
                }),
                name: None,
            };
            for endpoint in [&host, &target] {
                assert!(
                    UsbFixture::from_inventory(std::slice::from_ref(endpoint))
                        .unwrap()
                        .is_none()
                );
                let mut other = endpoint.clone();
                other.usb.as_mut().unwrap().syspath = "/sys/devices/usb1/1-4".into();
                // Ambiguity remains fatal even when the other role is absent.
                assert!(UsbFixture::from_inventory(&[endpoint.clone(), other]).is_err());
            }
            let fixture = UsbFixture::from_inventory(&[host.clone(), target.clone()])
                .unwrap()
                .unwrap();
            assert_eq!(fixture.host.path, host.usb_syspath().unwrap());
            assert_eq!(fixture.target.path, target.usb_syspath().unwrap());
        }
    }

    #[test]
    fn fixture_selection_captures_metadata_and_groups_nodes_by_usb_ancestor() {
        // Deliberately unrelated IDs: the fixture must retain discovered values.
        let first = Device {
            subsystem: Subsystem::Input,
            devnode: "/dev/input/event4".into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x1234,
                    product_id: 0x5678,
                },
                syspath: "/sys/devices/usb1/1-2".into(),
                link_speed_kbps: None,
            }),
            name: None,
        };
        let mut second = first.clone();
        second.devnode = "/dev/input/event5".into();
        let selected = select_usb_device(UsbEndpoint::Target, &[&first, &second])
            .unwrap()
            .unwrap();
        assert_eq!(selected.path, first.usb_syspath().unwrap());
        assert_eq!(selected.id, first.usb_id().unwrap());
        assert!(
            select_usb_device(UsbEndpoint::Target, &[])
                .unwrap()
                .is_none()
        );
        second.usb.as_mut().unwrap().syspath = "/sys/devices/usb1/1-3".into();
        assert!(select_usb_device(UsbEndpoint::Target, &[&first, &second]).is_err());
        second.usb.as_mut().unwrap().syspath = first.usb.as_ref().unwrap().syspath.clone();
        second.usb.as_mut().unwrap().id.product_id = 0x9999;
        assert!(select_usb_device(UsbEndpoint::Target, &[&first, &second]).is_err());
    }
}
