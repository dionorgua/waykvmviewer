use super::find_candidates;
use super::ms21xx_protocol::{
    METADATA_REGISTERS, REPORT_ID, REPORT_LEN, SIGNAL_REGISTER, decode_metadata, parse_reply,
    read_request,
};
use super::video_metadata::{VideoMetadata, VideoMetadataError};
use super::video_metadata_backend::VideoMetadataBackend;
use crate::device::{Device, Subsystem, UsbId};
use hidapi::{HidApi, HidDevice, HidError};
use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::time::{Duration, Instant};

const SUPPORTED_USB_IDS: &[UsbId] = &[UsbId {
    vendor_id: 0x345f,
    product_id: 0x2132,
}];

/// Synchronous MS2130S metadata backend for KVM-Go's capture-control HID.
/// Owns one connection; use it on a hardware worker, not the Wayland/input thread.
/// Query deadlines are checked between ioctls and cannot cancel an in-flight ioctl.
pub struct Ms21xxMetadata {
    io: Option<Box<dyn FeatureIo + Send>>,
    timeout: Duration,
}

/// Narrow feature-report seam; protocol encoding and deadlines belong to the owner.
trait FeatureIo {
    fn send(&mut self, report: &[u8]) -> Result<(), VideoMetadataError>;
    fn receive(&mut self, report: &mut [u8]) -> Result<usize, VideoMetadataError>;
}

impl FeatureIo for HidDevice {
    fn send(&mut self, report: &[u8]) -> Result<(), VideoMetadataError> {
        self.send_feature_report(report).map_err(hid_error)
    }

    fn receive(&mut self, report: &mut [u8]) -> Result<usize, VideoMetadataError> {
        self.get_feature_report(report).map_err(hid_error)
    }
}

impl Ms21xxMetadata {
    /// Construct a closed backend with one overall budget per open/query.
    /// The budget stops further I/O once expired; kernel ioctl timeouts still
    /// determine how long an already-running operation can block.
    pub fn new(timeout: Duration) -> Result<Self, VideoMetadataError> {
        query_deadline(Instant::now(), timeout)?;
        Ok(Self { io: None, timeout })
    }

    /// Returns all compatible capture-control HID candidates from the inventory.
    /// The application will select a candidate and handle ambiguity.
    pub fn find(devices: &[Device]) -> Vec<&Device> {
        find_candidates(devices, Subsystem::Hidraw, SUPPORTED_USB_IDS)
    }

    fn ensure_closed(&self) -> Result<(), VideoMetadataError> {
        if self.io.is_some() {
            return Err(VideoMetadataError::InvalidRequest(
                "MS2130S connection is already open".into(),
            ));
        }
        Ok(())
    }

    fn open_io(
        &mut self,
        mut io: Box<dyn FeatureIo + Send>,
        deadline: Instant,
        now: impl Fn() -> Instant,
    ) -> Result<(), VideoMetadataError> {
        self.ensure_closed()?;
        read_register(&mut *io, SIGNAL_REGISTER, deadline, &now)?;
        log::debug!("MS2130S metadata ready: {REPORT_LEN}-byte feature reports, ID {REPORT_ID}");
        self.io = Some(io);
        Ok(())
    }

    fn query_with_clock(
        &mut self,
        now: impl Fn() -> Instant,
    ) -> Result<VideoMetadata, VideoMetadataError> {
        let io = self.io.as_mut().ok_or_else(|| {
            VideoMetadataError::InvalidRequest("MS2130S connection is closed".into())
        })?;
        let result = (|| {
            let deadline = query_deadline(now(), self.timeout)?;
            let mut values = [0; 9];
            for (address, value) in METADATA_REGISTERS.into_iter().zip(&mut values) {
                *value = read_register(&mut **io, address, deadline, &now)?;
                if address == SIGNAL_REGISTER && *value & 1 == 0 {
                    break;
                }
            }
            let completed_at = now();
            check_deadline(completed_at, deadline)?;
            log::debug!("MS2130S metadata register bytes: {values:02x?}");
            Ok(decode_metadata(values, completed_at))
        })();
        if result.is_err() {
            self.io = None;
        }
        result
    }
}

impl VideoMetadataBackend for Ms21xxMetadata {
    fn open(&mut self, device: &Device) -> Result<(), VideoMetadataError> {
        self.ensure_closed()?;
        let deadline = query_deadline(Instant::now(), self.timeout)?;
        if !device.matches(Subsystem::Hidraw, SUPPORTED_USB_IDS) {
            return Err(VideoMetadataError::InvalidRequest(format!(
                "Not an MS2130S metadata endpoint: {}",
                device.devnode.display()
            )));
        }
        let path = CString::new(device.devnode.as_os_str().as_bytes()).map_err(|_| {
            VideoMetadataError::InvalidRequest("HID endpoint path contains a NUL byte".into())
        })?;
        let api = HidApi::new().map_err(hid_error)?;
        check_deadline(Instant::now(), deadline)?;
        let hid = api.open_path(&path).map_err(|error| {
            let error = hid_error(error);
            log::debug!(
                "Cannot open MS2130S endpoint {}: {error:?}",
                device.devnode.display()
            );
            error
        })?;
        check_deadline(Instant::now(), deadline)?;
        let info = hid.get_device_info().map_err(hid_error)?;
        if info.vendor_id() != device.usb_id.vendor_id
            || info.product_id() != device.usb_id.product_id
        {
            return Err(VideoMetadataError::InvalidRequest(format!(
                "Opened HID identity {:04x}:{:04x} differs from selected MS2130S endpoint",
                info.vendor_id(),
                info.product_id()
            )));
        }
        self.open_io(Box::new(hid), deadline, Instant::now)
    }

    fn close(&mut self) {
        self.io = None;
    }

    fn query(&mut self) -> Result<VideoMetadata, VideoMetadataError> {
        self.query_with_clock(Instant::now)
    }
}

fn query_deadline(now: Instant, timeout: Duration) -> Result<Instant, VideoMetadataError> {
    if timeout.is_zero() {
        return Err(VideoMetadataError::InvalidRequest(
            "MS2130S query timeout must be nonzero".into(),
        ));
    }
    now.checked_add(timeout).ok_or_else(|| {
        VideoMetadataError::InvalidRequest("MS2130S query deadline exceeds clock range".into())
    })
}

fn check_deadline(now: Instant, deadline: Instant) -> Result<(), VideoMetadataError> {
    if now >= deadline {
        return Err(VideoMetadataError::Timeout);
    }
    Ok(())
}

fn read_register(
    io: &mut dyn FeatureIo,
    address: u16,
    deadline: Instant,
    now: &impl Fn() -> Instant,
) -> Result<u8, VideoMetadataError> {
    let result = (|| {
        check_deadline(now(), deadline)?;
        let request = read_request(address);
        let sent = io.send(&request);
        check_deadline(now(), deadline)?;
        sent?;
        let mut reply = [0; REPORT_LEN];
        reply[0] = REPORT_ID;
        let received = io.receive(&mut reply);
        check_deadline(now(), deadline)?;
        let received = received?;
        if received > REPORT_LEN {
            return Err(VideoMetadataError::Protocol(format!(
                "MS2130S returned {received} bytes into a {REPORT_LEN}-byte report"
            )));
        }
        parse_reply(&reply[..received])
    })();
    if let Err(error) = &result {
        log::debug!("MS2130S register {address:#06x}: {error:?}");
    }
    result
}

fn hid_error(error: HidError) -> VideoMetadataError {
    match error {
        HidError::IoError { error } => match error.kind() {
            io::ErrorKind::TimedOut => VideoMetadataError::Timeout,
            io::ErrorKind::NotFound
            | io::ErrorKind::NotConnected
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::UnexpectedEof => VideoMetadataError::Disconnected,
            _ => VideoMetadataError::Io(error.to_string()),
        },
        // hidapi 2.6's Linux-native feature ioctls stringify errno rather than
        // exposing IoError. Recognize its explicit errno prefix, never arbitrary
        // substrings in user/device text; preserve every other diagnostic.
        HidError::HidApiError { message } => {
            let errno = message.strip_prefix("ioctl (GFEATURE): ");
            match errno {
                Some(value) if value.starts_with("ETIMEDOUT:") => VideoMetadataError::Timeout,
                Some(value)
                    if ["ENODEV:", "ENXIO:", "ESHUTDOWN:"]
                        .iter()
                        .any(|prefix| value.starts_with(prefix)) =>
                {
                    VideoMetadataError::Disconnected
                }
                _ => VideoMetadataError::Io(message),
            }
        }
        HidError::IncompleteSendError { sent, all } => VideoMetadataError::Protocol(format!(
            "MS2130S feature request accepted {sent} of {all} bytes"
        )),
        other => VideoMetadataError::Io(other.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::{FeatureIo, Ms21xxMetadata, hid_error, query_deadline};
    use crate::device::{Device, Subsystem, UsbId};
    use crate::hardware::video_metadata::{SignalState, VideoMetadataError};
    use crate::hardware::video_metadata_backend::VideoMetadataBackend;
    use hidapi::HidError;
    use std::collections::VecDeque;
    use std::io;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    #[derive(Debug)]
    enum Step {
        Send(Vec<u8>, Result<(), VideoMetadataError>),
        Receive(Result<Vec<u8>, VideoMetadataError>),
    }

    struct Script {
        steps: VecDeque<Step>,
        now: Instant,
        step_time: Duration,
        drops: usize,
    }

    #[derive(Clone)]
    struct Control(Arc<Mutex<Script>>);

    impl Control {
        fn new(steps: Vec<Step>) -> Self {
            Self(Arc::new(Mutex::new(Script {
                steps: steps.into(),
                now: Instant::now(),
                step_time: Duration::ZERO,
                drops: 0,
            })))
        }

        fn now(&self) -> Instant {
            self.0.lock().unwrap().now
        }

        fn open(&self, backend: &mut Ms21xxMetadata) -> Result<(), VideoMetadataError> {
            let deadline = query_deadline(self.now(), backend.timeout)?;
            backend.open_io(Box::new(FakeIo(self.clone())), deadline, || self.now())
        }

        fn assert_consumed_and_dropped(&self) {
            let script = self.0.lock().unwrap();
            assert!(
                script.steps.is_empty(),
                "Unused I/O steps: {:?}",
                script.steps
            );
            assert_eq!(script.drops, 1);
        }
    }

    struct FakeIo(Control);

    impl FeatureIo for FakeIo {
        fn send(&mut self, report: &[u8]) -> Result<(), VideoMetadataError> {
            let mut script = self.0.0.lock().unwrap();
            let elapsed = script.step_time;
            script.now += elapsed;
            match script.steps.pop_front().expect("Unexpected feature send") {
                Step::Send(expected, result) => {
                    assert_eq!(report, expected);
                    result
                }
                step => panic!("Expected {step:?}, got feature send"),
            }
        }

        fn receive(&mut self, report: &mut [u8]) -> Result<usize, VideoMetadataError> {
            let mut script = self.0.0.lock().unwrap();
            let elapsed = script.step_time;
            script.now += elapsed;
            match script
                .steps
                .pop_front()
                .expect("Unexpected feature receive")
            {
                Step::Receive(result) => {
                    assert_eq!(report.len(), 11);
                    assert_eq!(report[0], 1);
                    assert!(report[1..].iter().all(|byte| *byte == 0));
                    let bytes = result?;
                    let copied = bytes.len().min(report.len());
                    report[..copied].copy_from_slice(&bytes[..copied]);
                    Ok(bytes.len())
                }
                step => panic!("Expected {step:?}, got feature receive"),
            }
        }
    }

    impl Drop for FakeIo {
        fn drop(&mut self) {
            self.0.0.lock().unwrap().drops += 1;
        }
    }

    fn request(address: u16) -> Vec<u8> {
        vec![
            1,
            0xb5,
            (address >> 8) as u8,
            address as u8,
            0,
            0,
            0,
            0,
            0,
            0,
            0,
        ]
    }

    fn register(address: u16, value: u8) -> Vec<Step> {
        vec![
            Step::Send(request(address), Ok(())),
            Step::Receive(Ok(vec![1, 0, 0, 0, value])),
        ]
    }

    fn query_steps() -> Vec<Step> {
        // Independent 1920x1080, 59.94 Hz, 148.50 MHz vector.
        query_steps_with_values([1, 0x07, 0x80, 0x04, 0x38, 0x3a, 0x02, 0x17, 0x6a])
    }

    fn query_steps_with_values(values: [u8; 9]) -> Vec<Step> {
        [
            0xfa8d, 0x1cfc, 0x1cfd, 0x1cfe, 0x1cff, 0x1d00, 0x1d01, 0x1d02, 0x1d03,
        ]
        .into_iter()
        .zip(values)
        .flat_map(|(address, value)| register(address, value))
        .collect()
    }

    #[test]
    fn implausible_timing_is_unavailable_and_next_query_uses_the_same_connection() {
        let mut steps = register(0xfa8d, 1);
        steps.extend(query_steps_with_values([
            0xff, 0x0c, 0xbb, 0x72, 0xa1, 0x44, 0xe3, 0x5c, 0xa5,
        ]));
        steps.extend(query_steps());
        let control = Control::new(steps);
        let mut backend = backend();
        control.open(&mut backend).unwrap();

        let invalid = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!(invalid.signal, SignalState::Present);
        assert_eq!((invalid.width, invalid.height, invalid.fps), (0, 0, 0.0));

        let valid = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!((valid.width, valid.height), (1920, 1080));
        assert!((valid.fps - 59.94).abs() < 0.001);
        backend.close();
        control.assert_consumed_and_dropped();
    }

    fn backend() -> Ms21xxMetadata {
        Ms21xxMetadata::new(Duration::from_secs(1)).unwrap()
    }

    #[test]
    fn backend_is_sendable_and_rejects_invalid_configuration_and_endpoints() {
        fn assert_backend<T: VideoMetadataBackend + Send + 'static>() {}
        assert_backend::<Ms21xxMetadata>();
        assert!(Ms21xxMetadata::new(Duration::ZERO).is_err());
        assert!(Ms21xxMetadata::new(Duration::MAX).is_err());
        let device = Device {
            subsystem: Subsystem::Tty,
            devnode: "/unused".into(),
            usb_id: UsbId {
                vendor_id: 0x345f,
                product_id: 0x2132,
            },
            usb_syspath: "/unused".into(),
            usb_link_speed_kbps: None,
        };
        let mut backend = backend();
        assert!(matches!(
            backend.open(&device),
            Err(VideoMetadataError::InvalidRequest(_))
        ));
        assert!(matches!(
            backend.query(),
            Err(VideoMetadataError::InvalidRequest(_))
        ));
        backend.close();
    }

    #[test]
    fn open_probes_compatibility_and_query_reads_registers_once_without_correction() {
        let mut steps = register(0xfa8d, 0);
        steps.extend(query_steps());
        let control = Control::new(steps);
        let mut backend = backend();
        control.open(&mut backend).unwrap();
        let metadata = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!(metadata.signal, SignalState::Present);
        assert_eq!((metadata.width, metadata.height), (1920, 1080));
        assert!((metadata.fps - 59.94).abs() < 0.001);
        assert_eq!(metadata.pixel_clock_mhz, 148.5);
        assert_eq!(metadata.last_updated, control.now());
        backend.close();
        backend.close();
        control.assert_consumed_and_dropped();
    }

    #[test]
    fn absent_signal_skips_timing_reads_returns_zeros_and_allows_signal_return() {
        for absent_signal in [0, 0x80] {
            let mut steps = register(0xfa8d, 1);
            steps.extend(query_steps());
            // No timing reads are scripted for the absent-signal query.
            steps.extend(register(0xfa8d, absent_signal));
            steps.extend(query_steps());
            let control = Control::new(steps);
            let mut backend = backend();
            control.open(&mut backend).unwrap();
            let connected = backend.query_with_clock(|| control.now()).unwrap();
            control.0.lock().unwrap().step_time = Duration::from_millis(1);

            let absent = backend.query_with_clock(|| control.now()).unwrap();

            assert_eq!(absent.signal, SignalState::Absent);
            assert_eq!((absent.width, absent.height), (0, 0));
            assert_eq!(absent.fps, 0.0);
            assert_eq!(absent.pixel_clock_mhz, 0.0);
            assert!(absent.last_updated > connected.last_updated);
            assert_eq!(absent.last_updated, control.now());
            let restored = backend.query_with_clock(|| control.now()).unwrap();
            assert_eq!(restored.signal, SignalState::Present);
            assert_eq!((restored.width, restored.height), (1920, 1080));
            assert!(restored.last_updated > absent.last_updated);
            backend.close();
            control.assert_consumed_and_dropped();
        }
    }

    #[test]
    fn failed_open_probe_drops_io_without_retry_and_allows_fresh_open() {
        for error in [
            VideoMetadataError::Disconnected,
            VideoMetadataError::Timeout,
            VideoMetadataError::Io("unsupported report".into()),
            VideoMetadataError::Protocol("short feature send".into()),
        ] {
            let failed = Control::new(vec![Step::Send(request(0xfa8d), Err(error.clone()))]);
            let mut backend = backend();
            assert_eq!(failed.open(&mut backend), Err(error));
            failed.assert_consumed_and_dropped();
            let fresh = Control::new(register(0xfa8d, 1));
            fresh.open(&mut backend).unwrap();
            drop(backend);
            fresh.assert_consumed_and_dropped();
        }
    }

    #[test]
    fn malformed_open_reply_closes_without_retry() {
        let control = Control::new(vec![
            Step::Send(request(0xfa8d), Ok(())),
            Step::Receive(Ok(vec![1, 0, 0, 0])),
        ]);
        let mut backend = backend();
        assert!(matches!(
            control.open(&mut backend),
            Err(VideoMetadataError::Protocol(_))
        ));
        control.assert_consumed_and_dropped();
    }

    #[test]
    fn query_failure_retires_connection_without_retry() {
        for reply in [vec![], vec![1, 0, 0, 0], vec![0, 0, 0, 0, 1], vec![1; 12]] {
            let mut steps = register(0xfa8d, 1);
            steps.extend([
                Step::Send(request(0xfa8d), Ok(())),
                Step::Receive(Ok(reply)),
            ]);
            let control = Control::new(steps);
            let mut backend = backend();
            control.open(&mut backend).unwrap();
            assert!(matches!(
                backend.query_with_clock(|| control.now()),
                Err(VideoMetadataError::Protocol(_))
            ));
            assert!(matches!(
                backend.query(),
                Err(VideoMetadataError::InvalidRequest(_))
            ));
            control.assert_consumed_and_dropped();
        }
    }

    #[test]
    fn query_io_failure_after_partial_progress_closes_without_publishing_metadata() {
        let mut steps = register(0xfa8d, 1);
        steps.extend(register(0xfa8d, 1));
        steps.push(Step::Send(
            request(0x1cfc),
            Err(VideoMetadataError::Disconnected),
        ));
        let control = Control::new(steps);
        let mut backend = backend();
        control.open(&mut backend).unwrap();
        assert_eq!(
            backend.query_with_clock(|| control.now()),
            Err(VideoMetadataError::Disconnected)
        );
        control.assert_consumed_and_dropped();
    }

    #[test]
    fn timeout_after_send_prevents_receive_and_retires_connection() {
        let mut steps = register(0xfa8d, 1);
        steps.push(Step::Send(request(0xfa8d), Ok(())));
        let control = Control::new(steps);
        let mut backend = backend();
        control.open(&mut backend).unwrap();
        control.0.lock().unwrap().step_time = Duration::from_secs(1);
        assert_eq!(
            backend.query_with_clock(|| control.now()),
            Err(VideoMetadataError::Timeout)
        );
        control.assert_consumed_and_dropped();
    }

    #[test]
    fn one_deadline_covers_the_whole_query_despite_register_progress() {
        let mut steps = register(0xfa8d, 1);
        steps.extend(query_steps().into_iter().take(4));
        let control = Control::new(steps);
        let mut backend = backend();
        control.open(&mut backend).unwrap();
        control.0.lock().unwrap().step_time = Duration::from_millis(250);
        assert_eq!(
            backend.query_with_clock(|| control.now()),
            Err(VideoMetadataError::Timeout)
        );
        control.assert_consumed_and_dropped();
    }

    #[test]
    fn duplicate_open_preserves_connection_and_drop_releases_owner() {
        let control = Control::new(register(0xfa8d, 1));
        let duplicate = Control::new(vec![]);
        let mut backend = backend();
        control.open(&mut backend).unwrap();
        assert!(matches!(
            duplicate.open(&mut backend),
            Err(VideoMetadataError::InvalidRequest(_))
        ));
        assert!(backend.io.is_some());
        duplicate.assert_consumed_and_dropped();
        drop(backend);
        control.assert_consumed_and_dropped();
    }

    #[test]
    fn hid_errors_keep_timeout_disconnect_and_protocol_failures_distinct() {
        assert_eq!(
            hid_error(HidError::IoError {
                error: io::ErrorKind::TimedOut.into()
            }),
            VideoMetadataError::Timeout
        );
        assert_eq!(
            hid_error(HidError::IoError {
                error: io::ErrorKind::NotConnected.into()
            }),
            VideoMetadataError::Disconnected
        );
        for errno in [
            "ENODEV: No such device",
            "ENXIO: No such device or address",
            "ESHUTDOWN: Cannot send after transport endpoint shutdown",
        ] {
            assert_eq!(
                hid_error(HidError::HidApiError {
                    message: format!("ioctl (GFEATURE): {errno}")
                }),
                VideoMetadataError::Disconnected
            );
        }
        assert_eq!(
            hid_error(HidError::HidApiError {
                message: "ioctl (GFEATURE): ETIMEDOUT: Connection timed out".into()
            }),
            VideoMetadataError::Timeout
        );
        assert!(matches!(
            hid_error(HidError::HidApiError {
                message: "ioctl (GFEATURE): EPIPE: Broken pipe".into()
            }),
            VideoMetadataError::Io(_)
        ));
        assert!(matches!(
            hid_error(HidError::IncompleteSendError { sent: 4, all: 11 }),
            VideoMetadataError::Protocol(_)
        ));
    }
}
