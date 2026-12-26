use super::ms21xx_protocol::{MetadataDecoder, parse_reply, read_request, validate_decoder};
use super::ms2109_decoder::Ms2109Decoder;
use super::ms2109s_decoder::Ms2109sDecoder;
use super::ms2130_decoder::Ms2130Decoder;
use super::ms2130s_decoder::Ms2130sDecoder;
use super::video_metadata::{SignalState, VideoMetadata, VideoMetadataError};
use super::video_metadata_backend::VideoMetadataBackend;
use super::{DeviceFailure, permission_denied};
use crate::device::{Device, Subsystem, UsbId};
use hidapi::{HidApi, HidDevice, HidError};
use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::time::{Duration, Instant};
use std::{fmt, str::FromStr};

/// Metadata register protocol, independent of an endpoint's USB identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MetadataProtocol {
    Ms2109,
    Ms2109s,
    Ms2130,
    Ms2130s,
}

impl MetadataProtocol {
    pub const ALL: &[Self] = &[Self::Ms2109, Self::Ms2109s, Self::Ms2130, Self::Ms2130s];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Ms2109 => "ms2109",
            Self::Ms2109s => "ms2109s",
            Self::Ms2130 => "ms2130",
            Self::Ms2130s => "ms2130s",
        }
    }

    fn create_decoder(self) -> Box<dyn MetadataDecoder> {
        match self {
            Self::Ms2109 => Box::new(Ms2109Decoder),
            Self::Ms2109s => Box::new(Ms2109sDecoder),
            Self::Ms2130 => Box::new(Ms2130Decoder),
            Self::Ms2130s => Box::new(Ms2130sDecoder),
        }
    }
}

impl fmt::Display for MetadataProtocol {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

impl FromStr for MetadataProtocol {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let name = raw.trim();
        Self::ALL
            .iter()
            .copied()
            .find(|protocol| protocol.name().eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                format!(
                    "Invalid metadata protocol {raw:?}: expected {}",
                    Self::ALL
                        .iter()
                        .map(|protocol| protocol.name())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
    }
}

struct SupportedDevice {
    usb_id: UsbId,
    name: &'static str,
    protocol: MetadataProtocol,
}

const SUPPORTED_DEVICES: &[SupportedDevice] = &[
    SupportedDevice {
        usb_id: UsbId {
            vendor_id: 0x534d,
            product_id: 0x2109,
        },
        name: "MS2109",
        protocol: MetadataProtocol::Ms2109,
    },
    SupportedDevice {
        usb_id: UsbId {
            vendor_id: 0x345f,
            product_id: 0x2109,
        },
        name: "MS2109S",
        protocol: MetadataProtocol::Ms2109s,
    },
    SupportedDevice {
        usb_id: UsbId {
            vendor_id: 0x345f,
            product_id: 0x2130,
        },
        name: "MS2130",
        protocol: MetadataProtocol::Ms2130,
    },
    SupportedDevice {
        usb_id: UsbId {
            vendor_id: 0x345f,
            product_id: 0x2132,
        },
        name: "MS2130S",
        protocol: MetadataProtocol::Ms2130s,
    },
];

fn supported_device(device: &Device) -> Option<&'static SupportedDevice> {
    SUPPORTED_DEVICES
        .iter()
        .find(|entry| device.matches(Subsystem::Hidraw, std::slice::from_ref(&entry.usb_id)))
}

/// Synchronous MS2130/MS2130S capture-control HID metadata backend.
/// Owns one connection; use it on a hardware worker, not the Wayland/input thread.
/// Query deadlines are checked between ioctls and cannot cancel an in-flight ioctl.
pub struct Ms21xxMetadata {
    connection: Option<Connection>,
    timeout: Duration,
    protocol: Option<MetadataProtocol>,
}

struct Connection {
    io: Box<dyn FeatureIo + Send>,
    decoder: Box<dyn MetadataDecoder>,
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
        Ok(Self {
            connection: None,
            timeout,
            protocol: None,
        })
    }

    /// Forces a known register protocol instead of looking it up by USB ID.
    /// Intended for rebranded or reflashed devices that keep a compatible protocol.
    pub fn with_protocol(mut self, protocol: MetadataProtocol) -> Self {
        self.protocol = Some(protocol);
        self
    }

    /// Returns recognized capture-control HID candidates from the inventory.
    /// The application will select a candidate and handle ambiguity.
    pub fn display_name(device: &Device) -> Option<&'static str> {
        supported_device(device).map(|supported| supported.name)
    }

    /// Resolves the register protocol from discovery metadata without device I/O.
    pub(crate) fn protocol_for(device: &Device) -> Option<MetadataProtocol> {
        supported_device(device).map(|supported| supported.protocol)
    }

    pub fn find(devices: &[Device]) -> Vec<&Device> {
        devices
            .iter()
            .filter(|device| supported_device(device).is_some())
            .collect()
    }

    fn ensure_closed(&self) -> Result<(), VideoMetadataError> {
        if self.connection.is_some() {
            return Err(VideoMetadataError::InvalidRequest(
                "Capture metadata connection is already open".into(),
            ));
        }
        Ok(())
    }

    fn open_io(
        &mut self,
        mut io: Box<dyn FeatureIo + Send>,
        decoder: Box<dyn MetadataDecoder>,
        deadline: Instant,
        now: impl Fn() -> Instant,
    ) -> Result<(), VideoMetadataError> {
        self.ensure_closed()?;
        validate_decoder(&*decoder)?;
        read_register(&mut *io, &*decoder, decoder.registers()[0], deadline, &now)?;
        log::debug!("Capture metadata decoder ready");
        self.connection = Some(Connection { io, decoder });
        Ok(())
    }

    fn query_with_clock(
        &mut self,
        now: impl Fn() -> Instant,
    ) -> Result<VideoMetadata, VideoMetadataError> {
        let connection = self.connection.as_mut().ok_or_else(|| {
            VideoMetadataError::InvalidRequest("Capture metadata connection is closed".into())
        })?;
        let result = (|| {
            let deadline = query_deadline(now(), self.timeout)?;
            let decoder = &*connection.decoder;
            let registers = decoder.registers();
            let mut values = vec![0; registers.len()];
            let mut read_count = 0;
            for (index, &address) in registers.iter().enumerate() {
                values[index] =
                    read_register(&mut *connection.io, decoder, address, deadline, &now)?;
                read_count += 1;
                if decoder.signal(&values[..read_count]) == SignalState::Absent {
                    break;
                }
            }
            let completed_at = now();
            check_deadline(completed_at, deadline)?;
            log::debug!(
                "Capture metadata register bytes (read {read_count}/{}): {:02x?}",
                registers.len(),
                &values[..read_count]
            );
            if let Some((h_total, v_total)) = decoder.timing_totals(&values) {
                log::debug!("Capture metadata timing totals: HTotal={h_total}, VTotal={v_total}");
            }
            decoder.log_diagnostics(&values);
            let metadata = decoder.decode(&values, completed_at)?;
            log::debug!(
                "Capture metadata decoded: {}x{}, {:.2} Hz, clock={:.2} MHz, signal={:?}",
                metadata.width,
                metadata.height,
                metadata.fps,
                metadata.pixel_clock_mhz,
                metadata.signal
            );
            Ok(metadata)
        })();
        if result.is_err() {
            self.connection = None;
        }
        result
    }
}

impl VideoMetadataBackend for Ms21xxMetadata {
    fn open(&mut self, device: &Device) -> Result<(), VideoMetadataError> {
        self.ensure_closed()?;
        let usb_id = device.usb_id().ok_or_else(|| {
            VideoMetadataError::InvalidRequest(
                "Capture metadata endpoint has no USB identity".into(),
            )
        })?;
        let deadline = query_deadline(Instant::now(), self.timeout)?;
        let protocol = match self.protocol {
            Some(protocol) => protocol,
            None => Self::protocol_for(device).ok_or_else(|| {
                VideoMetadataError::InvalidRequest(format!(
                    "Not a supported capture metadata endpoint: {}",
                    device.devnode.display()
                ))
            })?,
        };
        let decoder = protocol.create_decoder();
        let path = CString::new(device.devnode.as_os_str().as_bytes()).map_err(|_| {
            VideoMetadataError::InvalidRequest("HID endpoint path contains a NUL byte".into())
        })?;
        let api = HidApi::new().map_err(hid_error)?;
        check_deadline(Instant::now(), deadline)?;
        let hid = api.open_path(&path).map_err(|error| {
            let error = hid_error(error);
            log::debug!(
                "Cannot open capture metadata endpoint {}: {error:?}",
                device.devnode.display()
            );
            if let Some(access_error) = permission_denied(&device.devnode) {
                VideoMetadataError::PermissionDenied(access_error.to_string())
            } else {
                error
            }
        })?;
        check_deadline(Instant::now(), deadline)?;
        let info = hid.get_device_info().map_err(hid_error)?;
        if info.vendor_id() != usb_id.vendor_id || info.product_id() != usb_id.product_id {
            return Err(VideoMetadataError::InvalidRequest(format!(
                "Opened HID identity {:04x}:{:04x} differs from selected capture metadata endpoint",
                info.vendor_id(),
                info.product_id()
            )));
        }
        self.open_io(Box::new(hid), decoder, deadline, Instant::now)
    }

    fn close(&mut self) {
        self.connection = None;
    }

    fn query(&mut self) -> Result<VideoMetadata, VideoMetadataError> {
        self.query_with_clock(Instant::now)
    }
}

fn query_deadline(now: Instant, timeout: Duration) -> Result<Instant, VideoMetadataError> {
    if timeout.is_zero() {
        return Err(VideoMetadataError::InvalidRequest(
            "Capture metadata query timeout must be nonzero".into(),
        ));
    }
    now.checked_add(timeout).ok_or_else(|| {
        VideoMetadataError::InvalidRequest(
            "Capture metadata query deadline exceeds clock range".into(),
        )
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
    decoder: &dyn MetadataDecoder,
    address: u16,
    deadline: Instant,
    now: &impl Fn() -> Instant,
) -> Result<u8, VideoMetadataError> {
    let result = (|| {
        check_deadline(now(), deadline)?;
        let request = read_request(decoder, address)?;
        let sent = io.send(&request);
        check_deadline(now(), deadline)?;
        sent?;
        let mut reply = vec![0; decoder.report_len()];
        reply[0] = decoder.report_id();
        let received = io.receive(&mut reply);
        check_deadline(now(), deadline)?;
        let received = received?;
        if received > reply.len() {
            return Err(VideoMetadataError::Protocol(format!(
                "Capture returned {received} bytes into a {}-byte report",
                reply.len()
            )));
        }
        parse_reply(decoder, &reply[..received])
    })();
    if let Err(error) = &result {
        log::debug!("Capture metadata register {address:#06x}: {error:?}");
    }
    result
}

fn hid_error(error: HidError) -> VideoMetadataError {
    match error {
        HidError::IoError { error } => io_error(&error),
        // hidapi 2.6's Linux-native backend stringifies errno. Its text is not
        // interpreted; permission is established by an access probe at open.
        HidError::HidApiError { message } => VideoMetadataError::Io(message),
        HidError::IncompleteSendError { sent, all } => VideoMetadataError::Protocol(format!(
            "Capture feature request accepted {sent} of {all} bytes"
        )),
        other => VideoMetadataError::Io(other.to_string()),
    }
}

fn io_error(error: &io::Error) -> VideoMetadataError {
    if error.kind() == io::ErrorKind::TimedOut {
        return VideoMetadataError::Timeout;
    }
    match DeviceFailure::from_io_kind(error.kind()) {
        DeviceFailure::PermissionDenied => VideoMetadataError::PermissionDenied(error.to_string()),
        DeviceFailure::Busy => VideoMetadataError::Busy,
        DeviceFailure::NotConnected | DeviceFailure::Failed => {
            VideoMetadataError::Io(error.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{FeatureIo, Ms21xxMetadata, hid_error, query_deadline, supported_device};
    use crate::device::{Device, Subsystem, UsbId, UsbIdentity};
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
            self.open_decoder(backend, Box::new(super::Ms2130sDecoder))
        }

        fn open_decoder(
            &self,
            backend: &mut Ms21xxMetadata,
            decoder: Box<dyn super::MetadataDecoder>,
        ) -> Result<(), VideoMetadataError> {
            let deadline = query_deadline(self.now(), backend.timeout)?;
            let io = FakeIo(self.clone(), decoder.report_len(), decoder.report_id());
            backend.open_io(Box::new(io), decoder, deadline, || self.now())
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

    struct FakeIo(Control, usize, u8);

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
                    assert_eq!(report.len(), self.1);
                    assert_eq!(report[0], self.2);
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
        // Independent 1920x1080, 59.94 Hz, 148.50 MHz vector with 2200x1125 totals.
        query_steps_with_values([
            1, 0x07, 0x80, 0x04, 0x38, 0x3a, 0x02, 0x17, 0x6a, 0x08, 0x98, 0x04, 0x65,
        ])
    }

    fn query_steps_with_values(values: [u8; 13]) -> Vec<Step> {
        query_steps_with_avi(values, [2, 13, 0, 0, 0, 0x20, 0, 16])
    }

    fn query_steps_with_avi(values: [u8; 13], avi: [u8; 8]) -> Vec<Step> {
        [
            0xfa8d, 0x1cfc, 0x1cfd, 0x1cfe, 0x1cff, 0x1d00, 0x1d01, 0x1d02, 0x1d03, 0x1cf8, 0x1cf9,
            0x1cfa, 0x1cfb, 0xe3a0, 0xe3a1, 0xe3a2, 0xe3a3, 0xe3a4, 0xe3a5, 0xe3a6, 0xe3a7,
        ]
        .into_iter()
        .zip(values.into_iter().chain(avi))
        .flat_map(|(address, value)| register(address, value))
        .chain(receiver_signal_steps(7, 0x362f9))
        .collect()
    }

    #[test]
    fn implausible_timing_is_unavailable_and_next_query_uses_the_same_connection() {
        let mut steps = register(0xfa8d, 1);
        steps.extend(query_steps_with_values([
            0xff, 0x0c, 0xbb, 0x72, 0xa1, 0x44, 0xe3, 0x5c, 0xa5, 0, 0, 0, 0,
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
    fn normal_query_corrects_chromecast_420_width_using_live_avi() {
        let mut steps = register(0xfa8d, 1);
        steps.extend(query_steps_with_avi(
            [
                0xff, 0x07, 0x80, 0x08, 0x70, 0x73, 0xe6, 0x17, 0x68, 0x08, 0x98, 0x08, 0xca,
            ],
            [0x02, 0x0d, 0xf6, 0, 0x70, 0xa8, 0, 0x61],
        ));
        // A later RGB 1080p sample must not inherit the 4:2:0 correction.
        steps.extend(query_steps());
        let control = Control::new(steps);
        let mut backend = backend();
        control.open(&mut backend).unwrap();
        let metadata = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!((metadata.width, metadata.height), (3840, 2160));
        assert_eq!(metadata.fps, 59.92);
        assert_eq!(metadata.pixel_clock_mhz, 296.70);
        let metadata = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!((metadata.width, metadata.height), (1920, 1080));
        backend.close();
        control.assert_consumed_and_dropped();
    }

    #[test]
    fn failed_avi_read_rejects_the_whole_sample_and_closes_the_connection() {
        let mut steps = register(0xfa8d, 1);
        // The 13 firmware timing registers succeed, then the first AVI read fails.
        steps.extend(query_steps().into_iter().take(26));
        steps.push(Step::Send(request(0xe3a0), Err(VideoMetadataError::Busy)));
        let control = Control::new(steps);
        let mut backend = backend();
        control.open(&mut backend).unwrap();
        assert!(matches!(
            backend.query_with_clock(|| control.now()),
            Err(VideoMetadataError::Busy)
        ));
        assert!(backend.connection.is_none());
        control.assert_consumed_and_dropped();
    }

    fn receiver_signal_steps(video: u32, clock: u32) -> Vec<Step> {
        [
            0xe088, 0xe089, 0xe08a, 0xe08b, 0xe09c, 0xe09d, 0xe09e, 0xe09f,
        ]
        .into_iter()
        .zip(video.to_le_bytes().into_iter().chain(clock.to_le_bytes()))
        .flat_map(|(address, value)| register(address, value))
        .collect()
    }

    #[test]
    fn a0_firmware_flag_with_locked_receiver_publishes_live_timing() {
        let mut steps = register(0xfa8d, 1);
        steps.extend(query_steps_with_values([
            0xa0, 7, 0x80, 4, 0x38, 0x3a, 2, 0x17, 0x6e, 8, 0x98, 4, 0x65,
        ]));
        let control = Control::new(steps);
        let mut backend = backend();
        control.open(&mut backend).unwrap();
        let metadata = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!(metadata.signal, SignalState::Present);
        assert_eq!((metadata.width, metadata.height), (1920, 1080));
        assert_eq!(metadata.fps, 59.98);
        assert_eq!(metadata.pixel_clock_mhz, 148.50);
        backend.close();
        control.assert_consumed_and_dropped();
    }

    #[test]
    fn receiver_signal_reads_share_the_original_query_deadline() {
        let mut steps = register(0xfa8d, 1);
        steps.extend(query_steps().into_iter().take(44));
        let control = Control::new(steps);
        let mut backend = backend();
        control.open(&mut backend).unwrap();
        // 42 timing/AVI operations fit; the E088 receive reaches 1012 ms.
        control.0.lock().unwrap().step_time = Duration::from_millis(23);
        assert_eq!(
            backend.query_with_clock(|| control.now()),
            Err(VideoMetadataError::Timeout)
        );
        control.assert_consumed_and_dropped();
    }

    #[test]
    fn receiver_clock_read_failure_is_an_io_failure_not_signal_absence() {
        let mut steps = register(0xfa8d, 1);
        // Firmware timing, AVI, and the video-lock word succeed.
        steps.extend(query_steps().into_iter().take(50));
        steps.push(Step::Send(
            request(0xe09c),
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
    fn backend_is_sendable_and_rejects_invalid_configuration_and_endpoints() {
        fn assert_backend<T: VideoMetadataBackend + Send + 'static>() {}
        assert_backend::<Ms21xxMetadata>();
        assert!(Ms21xxMetadata::new(Duration::ZERO).is_err());
        assert!(Ms21xxMetadata::new(Duration::MAX).is_err());
        let device = Device {
            subsystem: Subsystem::Tty,
            devnode: "/unused".into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                },
                syspath: "/unused".into(),
                link_speed_kbps: None,
            }),
            name: None,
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
    fn supported_metadata_endpoints_have_backend_names() {
        for (vendor_id, product_id, expected) in [
            (0x534d, 0x2109, "MS2109"),
            (0x345f, 0x2109, "MS2109S"),
            (0x345f, 0x2130, "MS2130"),
            (0x345f, 0x2132, "MS2130S"),
        ] {
            let endpoint = Device {
                subsystem: Subsystem::Hidraw,
                devnode: "/dev/hidraw0".into(),
                usb: Some(UsbIdentity {
                    id: UsbId {
                        vendor_id,
                        product_id,
                    },
                    syspath: "/sys/test".into(),
                    link_speed_kbps: None,
                }),
                name: None,
            };
            assert_eq!(Ms21xxMetadata::display_name(&endpoint), Some(expected));
        }
    }

    #[test]
    fn device_table_selects_the_matching_decoder() {
        let mut device = Device {
            subsystem: Subsystem::Hidraw,
            devnode: "/does-not-exist".into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                },
                syspath: "/unused".into(),
                link_speed_kbps: None,
            }),
            name: None,
        };
        let decoder = supported_device(&device).unwrap().protocol.create_decoder();
        assert_eq!((decoder.report_id(), decoder.report_len()), (1, 11));
        assert_eq!(decoder.registers()[0], 0xfa8d);

        device.usb.as_mut().unwrap().id.product_id = 0x2130;
        let decoder = supported_device(&device).unwrap().protocol.create_decoder();
        assert_eq!((decoder.report_id(), decoder.report_len()), (0, 9));
        assert_eq!(decoder.registers()[0], 0xf6e9);
        assert_eq!(Ms21xxMetadata::find(std::slice::from_ref(&device)).len(), 1);

        device.usb.as_mut().unwrap().id.product_id = 0x2109;
        let decoder = supported_device(&device).unwrap().protocol.create_decoder();
        assert_eq!((decoder.report_id(), decoder.report_len()), (0, 11));
        assert_eq!(decoder.registers()[0], 0xfd9c);
        assert_eq!(Ms21xxMetadata::find(std::slice::from_ref(&device)).len(), 1);
    }

    fn ms2130_register(address: u16, values: [u8; 4]) -> [Step; 2] {
        let [high, low] = address.to_be_bytes();
        let mut reply = vec![0, 0xb5, high, low];
        reply.extend(values);
        reply.push(0);
        [
            Step::Send(vec![0, 0xb5, high, low, 0, 0, 0, 0, 0], Ok(())),
            Step::Receive(Ok(reply)),
        ]
    }

    #[test]
    fn ms2130_queries_use_id_zero_and_skip_timing_when_signal_is_absent() {
        let mut steps = Vec::from(ms2130_register(0xf6e9, [0; 4])); // open probe
        for (address, value) in [
            (0xf6e9, 0),
            (0x19c9, 0x07),
            (0x19ca, 0x80),
            (0x19cb, 0x04),
            (0x19cc, 0x38),
            (0x19cd, 0x39),
            (0x19ce, 0xf6),
            (0x19cf, 0x17),
            (0x19d0, 0x6a),
            (0xf6e9, 1), // absent: no timing reads
            (0xf6e9, 0),
            (0x19c9, 0x02),
            (0x19ca, 0xd0),
            (0x19cb, 0x02),
            (0x19cc, 0x40),
            (0x19cd, 0x0a),
            (0x19ce, 0x8c),
            (0x19cf, 0x13),
            (0x19d0, 0x88),
        ] {
            steps.extend(ms2130_register(address, [value, 0, 0, 0]));
        }
        let control = Control::new(steps);
        let mut backend = backend();
        control
            .open_decoder(&mut backend, Box::new(super::Ms2130Decoder))
            .unwrap();
        let connected = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!(connected.signal, SignalState::Present);
        assert_eq!((connected.width, connected.height), (1920, 1080));
        assert!((connected.fps - 59.94).abs() < 0.001);
        assert!((connected.pixel_clock_mhz - 148.38).abs() < 0.001);
        let absent = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!(absent.signal, SignalState::Absent);
        assert_eq!((absent.width, absent.height), (0, 0));
        assert_eq!((absent.fps, absent.pixel_clock_mhz), (0.0, 0.0));
        let restored = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!(restored.signal, SignalState::Present);
        assert_eq!((restored.width, restored.height), (720, 576));
        assert_eq!((restored.fps, restored.pixel_clock_mhz), (50.0, 27.0));
        backend.close();
        control.assert_consumed_and_dropped();
    }

    fn ms2109s_register(address: u16, value: u8) -> [Step; 2] {
        let [high, low] = address.to_be_bytes();
        let reply = vec![0, 0xb5, high, low, value, 0, 0, 0, 0, 0, 0];
        [
            Step::Send(vec![0, 0xb5, high, low, 0, 0, 0, 0, 0, 0, 0], Ok(())),
            Step::Receive(Ok(reply)),
        ]
    }

    #[test]
    fn ms2109s_queries_use_id_zero_and_eleven_byte_reports() {
        let mut steps = Vec::from(ms2109s_register(0xfd9c, 1));
        for (address, value) in [
            (0xfd9c, 1),
            (0xc71f, 0x07),
            (0xc720, 0x80),
            (0xc721, 0x04),
            (0xc722, 0x38),
            (0xc723, 0x3a),
            (0xc724, 0x02),
            (0xc725, 0x17),
            (0xc726, 0x70),
            (0xfd9c, 0),
        ] {
            steps.extend(ms2109s_register(address, value));
        }
        let control = Control::new(steps);
        let mut backend = backend();
        control
            .open_decoder(&mut backend, Box::new(super::Ms2109sDecoder))
            .unwrap();
        let connected = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!(connected.signal, SignalState::Present);
        assert_eq!((connected.width, connected.height), (1920, 1080));
        assert_eq!(connected.fps, 60.0);
        assert_eq!(connected.pixel_clock_mhz, 148.5);
        let absent = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!(absent.signal, SignalState::Absent);
        assert_eq!((absent.width, absent.height), (0, 0));
        assert_eq!((absent.fps, absent.pixel_clock_mhz), (0.0, 0.0));
        backend.close();
        control.assert_consumed_and_dropped();
    }

    fn ms2109_register(address: u16, value: u8) -> [Step; 2] {
        let [high, low] = address.to_be_bytes();
        let reply = vec![0, 0xb5, high, low, value, 0, 0, 0, 0];
        [
            Step::Send(vec![0, 0xb5, high, low, 0, 0, 0, 0, 0], Ok(())),
            Step::Receive(Ok(reply)),
        ]
    }

    #[test]
    fn ms2109_queries_use_id_zero_and_nine_byte_reports() {
        let mut steps = Vec::from(ms2109_register(0xfa8c, 1));
        for (address, value) in [
            (0xfa8c, 1),
            (0xc6af, 0x07),
            (0xc6b0, 0x80),
            (0xc6b1, 0x04),
            (0xc6b2, 0x38),
            (0xc73c, 0x3a),
            (0xc73d, 0x02),
            (0xc6b5, 0x17),
            (0xc6b6, 0x70),
            (0xfa8c, 0),
        ] {
            steps.extend(ms2109_register(address, value));
        }
        let control = Control::new(steps);
        let mut backend = backend();
        control
            .open_decoder(&mut backend, Box::new(super::Ms2109Decoder))
            .unwrap();
        let connected = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!(connected.signal, SignalState::Present);
        assert_eq!((connected.width, connected.height), (1920, 1080));
        assert_eq!(connected.fps, 60.0);
        assert_eq!(connected.pixel_clock_mhz, 148.5);
        let absent = backend.query_with_clock(|| control.now()).unwrap();
        assert_eq!(absent.signal, SignalState::Absent);
        assert_eq!((absent.width, absent.height), (0, 0));
        assert_eq!((absent.fps, absent.pixel_clock_mhz), (0.0, 0.0));
        backend.close();
        control.assert_consumed_and_dropped();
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
    fn receiver_signal_loss_hides_timing_and_allows_signal_return() {
        for (video, clock) in [(0x10, 0x10000), (7, 0x10000), (0, 0)] {
            let mut steps = register(0xfa8d, 1);
            steps.extend(query_steps());
            // Firmware timing and flag remain positive while receiver lock is lost.
            steps.extend(query_steps().into_iter().take(42));
            steps.extend(receiver_signal_steps(video, clock));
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
        assert!(backend.connection.is_some());
        duplicate.assert_consumed_and_dropped();
        drop(backend);
        control.assert_consumed_and_dropped();
    }

    #[test]
    fn hid_errors_keep_permission_busy_timeout_and_protocol_failures_distinct() {
        assert_eq!(
            hid_error(HidError::IoError {
                error: io::ErrorKind::TimedOut.into()
            }),
            VideoMetadataError::Timeout
        );
        assert!(matches!(
            hid_error(HidError::IoError {
                error: io::ErrorKind::NotConnected.into()
            }),
            VideoMetadataError::Io(_)
        ));
        for error in [
            io::ErrorKind::PermissionDenied.into(),
            io::Error::from_raw_os_error(13),
            io::Error::from_raw_os_error(1),
        ] {
            assert!(matches!(
                hid_error(HidError::IoError { error }),
                VideoMetadataError::PermissionDenied(_)
            ));
        }
        for errno in [2, 6, 19, 108] {
            assert!(
                matches!(
                    hid_error(HidError::IoError {
                        error: io::Error::from_raw_os_error(errno)
                    }),
                    VideoMetadataError::Io(_)
                ),
                "{errno}"
            );
        }
        assert_eq!(
            hid_error(HidError::IoError {
                error: io::Error::from_raw_os_error(16)
            }),
            VideoMetadataError::Busy
        );
        for message in [
            "failed to open device with path /dev/hidraw0: Permission denied (os error 13)",
            "failed to open device with path /dev/hidraw0: Device or resource busy (os error 16)",
            "ioctl (GFEATURE): EPROTO: Protocol error",
            "ioctl (GFEATURE): ENODEV: No such device",
        ] {
            assert!(
                matches!(
                    hid_error(HidError::HidApiError {
                        message: message.into()
                    }),
                    VideoMetadataError::Io(_)
                ),
                "{message}"
            );
        }
        assert!(matches!(
            hid_error(HidError::IncompleteSendError { sent: 4, all: 11 }),
            VideoMetadataError::Protocol(_)
        ));
    }
}
