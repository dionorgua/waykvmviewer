use super::{ScalerBackend, scaler::*, serial_byte_io::SerialByteIo, serial_io::SerialIo};
use crate::device::{Device, Subsystem, UsbId};
use std::time::{Duration, Instant};
use std::{fmt, str::FromStr};

mod geometry;
mod session;
use session::Session;

// Observed on the user's DSC 301 HD. These identify control-port candidates,
// not verified scaler models; SIS identification belongs to connection setup.
struct SupportedDevice {
    usb_id: UsbId,
    /// User-visible backend name. A connected identity replaces it.
    name: &'static str,
}

const SUPPORTED_DEVICES: &[SupportedDevice] = &[
    // Extron DSC 301 HD (front mini USB port)
    SupportedDevice {
        usb_id: UsbId {
            vendor_id: 0x1ce2,
            product_id: 0x0002,
        },
        name: "DSC 301 HD",
    },
    // Generic FTDI RS232 adapter, including the Waveshare back-port cable.
    SupportedDevice {
        usb_id: UsbId {
            vendor_id: 0x0403,
            product_id: 0x6001,
        },
        name: "DSC 301 HD (FT232)",
    },
];

/// Scaler control protocol, independent of the endpoint adapter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalerProtocol {
    ExtronSis,
}

impl ScalerProtocol {
    pub const ALL: &[Self] = &[Self::ExtronSis];

    pub const fn name(self) -> &'static str {
        match self {
            Self::ExtronSis => "extron-sis",
        }
    }

    pub const fn baud_rate(self) -> u32 {
        match self {
            Self::ExtronSis => 9_600,
        }
    }
}

impl fmt::Display for ScalerProtocol {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

impl FromStr for ScalerProtocol {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let name = raw.trim();
        Self::ALL
            .iter()
            .copied()
            .find(|protocol| protocol.name().eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                format!(
                    "Invalid scaler protocol {raw:?}: expected {}",
                    Self::ALL
                        .iter()
                        .map(|protocol| protocol.name())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
    }
}

// Rear-panel labels, as printed on the DSC 301 HD case (manual page 5).
const INPUTS: &[ScalerInputDescriptor] = &[
    ScalerInputDescriptor {
        id: ScalerInput(1),
        name: "VIDEO",
    },
    ScalerInputDescriptor {
        id: ScalerInput(2),
        name: "RGB/R-Y,Y,B-Y",
    },
    ScalerInputDescriptor {
        id: ScalerInput(3),
        name: "HDMI",
    },
];

/// Synchronous Extron SIS connection. Currently validates/supports DSC 301 HD only.
/// One owner serializes operations; keep all calls off the Wayland/input thread.
pub struct ExtronScaler {
    session: Option<Session>,
    timeout: Duration,
    protocol: Option<ScalerProtocol>,
    baud_rate: Option<u32>,
}

impl ExtronScaler {
    /// Creates a closed driver with one total budget per initialization/snapshot.
    pub fn new(timeout: Duration) -> Result<Self, ScalerError> {
        deadline(timeout)?;
        Ok(Self {
            session: None,
            timeout,
            protocol: None,
            baud_rate: None,
        })
    }

    /// Forces a known scaler protocol instead of looking it up by USB ID.
    pub fn with_protocol(mut self, protocol: Option<ScalerProtocol>) -> Self {
        self.protocol = protocol;
        self
    }

    /// Overrides the serial rate selected by protocol or USB ID.
    pub fn with_baud_rate(mut self, baud_rate: Option<u32>) -> Self {
        self.baud_rate = baud_rate;
        self
    }

    fn resolved_protocol(&self, device: &Device) -> Option<ScalerProtocol> {
        self.protocol.or_else(|| Self::protocol_for(device))
    }

    /// Resolves the control protocol from discovery metadata without device I/O.
    pub(crate) fn protocol_for(device: &Device) -> Option<ScalerProtocol> {
        Self::is_supported(device).then_some(ScalerProtocol::ExtronSis)
    }

    fn is_supported(device: &Device) -> bool {
        device.subsystem == Subsystem::Tty
            && device.usb_id().is_some_and(|usb_id| {
                SUPPORTED_DEVICES
                    .iter()
                    .any(|supported| supported.usb_id == usb_id)
            })
    }

    fn resolved_baud_rate(&self, protocol: ScalerProtocol) -> u32 {
        self.baud_rate.unwrap_or(protocol.baud_rate())
    }

    pub fn display_name(device: &Device) -> Option<&'static str> {
        if device.subsystem != Subsystem::Tty {
            return None;
        }
        let usb_id = device.usb_id()?;
        SUPPORTED_DEVICES
            .iter()
            .find_map(|supported| (supported.usb_id == usb_id).then_some(supported.name))
    }

    /// Finds control-port candidates without opening them or sending commands.
    /// Selection and ambiguity handling belong to application startup.
    pub fn find(devices: &[Device]) -> Vec<&Device> {
        devices
            .iter()
            .filter(|device| Self::is_supported(device))
            .collect()
    }

    fn ensure_closed(&self) -> Result<(), ScalerError> {
        if self.session.is_some() {
            return Err(ScalerError::InvalidRequest("Scaler already open".into()));
        }
        Ok(())
    }

    fn open_io(
        &mut self,
        io: Box<dyn SerialByteIo + Send>,
        end: Instant,
    ) -> Result<(), ScalerError> {
        self.ensure_closed()?;
        self.session = Some(Session::open(io, end)?);
        Ok(())
    }

    fn with_session<T>(
        &mut self,
        operation: impl FnOnce(&mut Session) -> Result<T, ScalerError>,
    ) -> Result<T, ScalerError> {
        let result = operation(self.session.as_mut().ok_or(ScalerError::NotOpen)?);
        if matches!(
            &result,
            Err(ScalerError::Timeout
                | ScalerError::Disconnected
                | ScalerError::Io(_)
                | ScalerError::Protocol(_)
                | ScalerError::IncompatibleDevice(_))
        ) {
            self.close();
        }
        result
    }
}

impl ScalerBackend for ExtronScaler {
    /// Opens exclusively at 9600 8N1, synchronizes, and validates part/firmware.
    /// Enables verbose mode 3; input, EDID, picture, and output settings are untouched.
    /// Failure leaves this driver closed; reopening requires an explicit call.
    fn open(&mut self, device: &Device) -> Result<(), ScalerError> {
        self.ensure_closed()?;
        if device.subsystem != Subsystem::Tty {
            return Err(ScalerError::InvalidRequest(
                "Scaler endpoint must be a tty".into(),
            ));
        }
        let protocol = self.resolved_protocol(device).ok_or_else(|| {
            ScalerError::InvalidRequest("Not an Extron control-port candidate".into())
        })?;
        let end = deadline(self.timeout)?;
        let io = SerialIo::open_at_baud(device, self.resolved_baud_rate(protocol))?
            .with_output_discard_on_close();
        self.open_io(Box::new(io), end)
    }

    fn identity(&self) -> Option<&ScalerIdentity> {
        self.session.as_ref().map(|session| &session.identity)
    }

    fn status(&self) -> Option<&ScalerStatus> {
        self.session.as_ref().and_then(Session::status)
    }

    /// A best-effort snapshot, not an atomic hardware read. Detected input/timing
    /// changes return ChangedDuringQuery; the caller may request fresh work later.
    /// Timeout, disconnect, or malformed replies close the connection to prevent
    /// late replies from satisfying another query. Valid rejections leave it open.
    fn refresh(&mut self) -> Result<(), ScalerError> {
        let end = deadline(self.timeout)?;
        self.with_session(|session| session.refresh(end))
    }

    fn refresh_pending(&mut self) -> Result<bool, ScalerError> {
        let end = deadline(self.timeout)?;
        self.with_session(|session| session.refresh_pending(end))
    }

    fn check_signal(&mut self) -> Result<ScalerSignalCheck, ScalerError> {
        let end = deadline(self.timeout)?;
        self.with_session(|session| session.check_signal(end))
    }

    /// Receives an idle change hint or None at timeout without sending a command.
    /// Partial idle lines survive timeout; transaction timeouts always close.
    fn wait_for_change(&mut self, timeout: Duration) -> Result<Option<ScalerChange>, ScalerError> {
        let end = deadline(timeout)?;
        self.with_session(|session| session.wait_for_change(end))
    }

    /// Releases the owned connection; harmless when already closed. Drop also closes.
    fn close(&mut self) {
        self.session = None;
    }
}

fn deadline(timeout: Duration) -> Result<Instant, ScalerError> {
    if timeout.is_zero() {
        return Err(ScalerError::InvalidRequest("Zero operation timeout".into()));
    }
    Instant::now()
        .checked_add(timeout)
        .ok_or_else(|| ScalerError::InvalidRequest("Timeout exceeds clock range".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::UsbIdentity;
    use std::{
        collections::VecDeque,
        io,
        sync::{Arc, Mutex},
    };

    enum Step {
        Write(Vec<u8>),
        Read(Vec<u8>),
        Fail(io::ErrorKind),
        Eof,
    }

    #[test]
    fn supported_scaler_endpoints_have_backend_names() {
        for (vendor_id, product_id, expected) in [
            (0x1ce2, 0x0002, "DSC 301 HD"),
            (0x0403, 0x6001, "DSC 301 HD (FT232)"),
        ] {
            let device = Device {
                subsystem: Subsystem::Tty,
                devnode: "/dev/ttyUSB0".into(),
                usb: Some(UsbIdentity {
                    id: UsbId {
                        vendor_id,
                        product_id,
                    },
                    syspath: "/sys/devices/test-scaler".into(),
                    link_speed_kbps: None,
                }),
                name: None,
            };
            assert_eq!(ExtronScaler::display_name(&device), Some(expected));
        }
    }

    #[test]
    fn forced_protocol_and_baud_override_usb_identity() {
        let device = Device {
            subsystem: Subsystem::Tty,
            devnode: "/dev/ttyUSB0".into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x1ce2,
                    product_id: 0x0002,
                },
                syspath: "/sys/devices/test-scaler".into(),
                link_speed_kbps: None,
            }),
            name: None,
        };
        let scaler = ExtronScaler::new(Duration::from_secs(1)).unwrap();
        assert_eq!(
            scaler.resolved_protocol(&device),
            Some(ScalerProtocol::ExtronSis)
        );
        assert_eq!(scaler.resolved_baud_rate(ScalerProtocol::ExtronSis), 9_600);

        let mut unsupported = device.clone();
        unsupported.usb.as_mut().unwrap().id = UsbId {
            vendor_id: 0x1234,
            product_id: 0x5678,
        };
        assert_eq!(scaler.resolved_protocol(&unsupported), None);

        let forced = scaler
            .with_protocol(Some(ScalerProtocol::ExtronSis))
            .with_baud_rate(Some(19_200));
        assert_eq!(
            forced.resolved_protocol(&unsupported),
            Some(ScalerProtocol::ExtronSis)
        );
        assert_eq!(forced.resolved_baud_rate(ScalerProtocol::ExtronSis), 19_200);
    }

    #[derive(Default)]
    struct Script {
        steps: VecDeque<Step>,
        deadlines: Vec<Instant>,
        closed: bool,
    }

    struct FakeIo(Arc<Mutex<Script>>);

    impl Drop for FakeIo {
        fn drop(&mut self) {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .closed = true;
        }
    }

    impl SerialByteIo for FakeIo {
        fn write(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<usize> {
            let mut script = self.0.lock().unwrap();
            script.deadlines.push(deadline);
            let Some(Step::Write(expected)) = script.steps.front_mut() else {
                panic!("Unexpected write {bytes:?}");
            };
            // Every command exercises partial writes without extending the budget.
            let count = bytes.len().min(2);
            assert_eq!(&bytes[..count], &expected[..count]);
            expected.drain(..count);
            if expected.is_empty() {
                script.steps.pop_front();
            }
            Ok(count)
        }

        fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> io::Result<usize> {
            let mut script = self.0.lock().unwrap();
            script.deadlines.push(deadline);
            match script.steps.pop_front() {
                Some(Step::Read(mut data)) => {
                    let count = bytes.len().min(data.len());
                    bytes[..count].copy_from_slice(&data[..count]);
                    if count < data.len() {
                        data.drain(..count);
                        script.steps.push_front(Step::Read(data));
                    }
                    Ok(count)
                }
                Some(Step::Fail(kind)) => Err(kind.into()),
                Some(Step::Eof) => Ok(0),
                None => Err(io::ErrorKind::TimedOut.into()),
                _ => panic!("Read before expected command"),
            }
        }
    }

    fn exchange(command: &[u8], reply: &[u8]) -> Vec<Step> {
        vec![Step::Write(command.into()), Step::Read(reply.into())]
    }

    fn startup(part: &[u8], firmware: &[u8], mode: &[u8]) -> Vec<Step> {
        let mut steps = vec![
            Step::Write(b"\r".to_vec()),
            Step::Fail(io::ErrorKind::TimedOut),
        ];
        steps.extend(exchange(b"N", part));
        steps.extend(exchange(b"*Q", firmware));
        steps.extend(exchange(b"\x1b3CV\r", mode));
        steps
    }

    fn scripted(steps: Vec<Step>) -> (ExtronScaler, Arc<Mutex<Script>>) {
        let script = Arc::new(Mutex::new(Script {
            steps: steps.into(),
            ..Script::default()
        }));
        let scaler = ExtronScaler::new(Duration::from_secs(1)).unwrap();
        (scaler, script)
    }

    fn connected(extra: Vec<Step>) -> (ExtronScaler, Arc<Mutex<Script>>) {
        let mut steps = startup(b"60-1253-01\r\n", b"1.28.0001\r\n", b"Vrb3\r\n");
        steps.extend(extra);
        let (mut scaler, script) = scripted(steps);
        scaler
            .open_io(
                Box::new(FakeIo(script.clone())),
                deadline(Duration::from_secs(1)).unwrap(),
            )
            .unwrap();
        (scaler, script)
    }

    const INFO: &[u8] = b"Vid3 Typ4 Std- Blk0 Hrt067.4 Vrt059.9\r\n";

    /// Independent wire transcript from the DSC, shared by state tests.
    fn snapshot() -> Vec<Step> {
        snapshot_with(true, true)
    }

    fn cached_snapshot() -> Vec<Step> {
        snapshot_with(true, false)
    }

    fn sampling_refresh(width: &[u8], height: &[u8], image: &[u8]) -> Vec<Step> {
        [
            (b"\x1bAPIX\r".as_slice(), width),
            (b"\x1bALIN\r", height),
            (b"\x1bXIMG\r", image),
        ]
        .into_iter()
        .flat_map(|(command, reply)| exchange(command, reply))
        .collect()
    }

    fn snapshot_with(present: bool, configuration: bool) -> Vec<Step> {
        [
            (b"I".as_slice(), INFO),
            (
                b"\x1b0LS\r",
                if present {
                    b"0*0*1\r\n".as_slice()
                } else {
                    b"0*0*0\r\n".as_slice()
                },
            ),
            (b"\x1bAPIX\r", b"1920\r\n"),
            (b"\x1bALIN\r", b"1080\r\n"),
            (b"\x1bRATE\r", b"84\r\n"),
            (b"\x1bXIMG\r", b"+00000*+00000*01920*01080\r\n"),
            (b"\x1b4OSCN\r", b"0\r\n"),
        ]
        .into_iter()
        .filter(|(command, _)| match *command {
            b"\x1bAPIX\r" | b"\x1bALIN\r" | b"\x1bXIMG\r" => present,
            b"\x1b4OSCN\r" => present && configuration,
            b"\x1bRATE\r" => configuration,
            _ => true,
        })
        .flat_map(|(cmd, reply)| exchange(cmd, reply))
        .collect()
    }

    fn replace_reply(steps: &mut [Step], command: &[u8], replacement: &[u8]) {
        let index = command_index(steps, command);
        steps[index + 1] = Step::Read(replacement.into());
    }

    fn command_index(steps: &[Step], command: &[u8]) -> usize {
        steps
            .iter()
            .position(|step| matches!(step, Step::Write(bytes) if bytes == command))
            .unwrap()
    }

    #[test]
    fn snapshot_observes_hardware_values_and_uses_one_deadline_for_all_transfers() {
        let (mut scaler, script) = connected(snapshot());
        script.lock().unwrap().deadlines.clear();
        let backend: &mut (dyn ScalerBackend + Send) = &mut scaler;
        backend.refresh().unwrap();
        let status = backend.status().unwrap().clone();
        assert_eq!(
            status.input_dimensions,
            Some(ScalerDimensions {
                width: 1920,
                height: 1080
            })
        );
        assert_eq!(status.vertical_hz, Some(59.9));
        let identity = scaler.identity().unwrap();
        assert_eq!(
            identity
                .inputs
                .iter()
                .map(|entry| (entry.id.number(), entry.name))
                .collect::<Vec<_>>(),
            vec![(1, "VIDEO"), (2, "RGB/R-Y,Y,B-Y"), (3, "HDMI")]
        );
        assert_eq!(identity.input_name(status.selected_input), Some("HDMI"));
        assert_eq!(identity.input_name(ScalerInput(4)), None);
        assert_eq!(
            status.geometry,
            Some(crate::video_geometry::TargetGeometry::uncropped(
                crate::video_geometry::NormalizedRect::WHOLE_FRAME
            ))
        );
        assert_eq!(status.output_timing.unwrap().rate_hundredths_hz, 6000);
        assert!(status.signal.unwrap().present);
        let trace = script.lock().unwrap();
        assert!(trace.steps.is_empty());
        assert!(trace.deadlines.len() > 16);
        assert!(trace.deadlines.iter().all(|end| *end == trace.deadlines[0]));
    }

    #[test]
    fn cached_status_reads_do_not_send_commands_or_change_sample_time() {
        let (mut scaler, script) = connected(snapshot());
        assert!(scaler.status().is_none());
        scaler.refresh().unwrap();
        let status = scaler.status().unwrap().clone();
        let transfers = script.lock().unwrap().deadlines.len();
        for _ in 0..3 {
            assert_eq!(scaler.status(), Some(&status));
        }
        assert_eq!(script.lock().unwrap().deadlines.len(), transfers);
        assert!(script.lock().unwrap().steps.is_empty());
        scaler.close();
        assert!(scaler.status().is_none());
    }

    #[test]
    fn configuration_is_read_once_and_is_reset_on_reopen() {
        let mut steps = snapshot();
        steps.extend(cached_snapshot());
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        scaler.refresh().unwrap();
        assert!(script.lock().unwrap().steps.is_empty());
        scaler.close();
        let mut steps = startup(b"Pno60-1253-01\r\n", b"Bld1.28.0001\r\n", b"Vrb3\r\n");
        steps.extend(snapshot());
        script.lock().unwrap().steps = steps.into();
        scaler
            .open_io(
                Box::new(FakeIo(script.clone())),
                deadline(Duration::from_secs(1)).unwrap(),
            )
            .unwrap();
        scaler.refresh().unwrap();
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn startup_notifications_supply_configuration_without_initial_queries() {
        let mut steps = startup(
            b"60-1253-01\r\n",
            b"1.28.0001\r\n",
            b"Rate84\r\nAspr3*1\r\nOscn4*0\r\nVrb3\r\n",
        );
        steps.extend(cached_snapshot());
        let (mut scaler, script) = scripted(steps);
        scaler
            .open_io(
                Box::new(FakeIo(script.clone())),
                deadline(Duration::from_secs(1)).unwrap(),
            )
            .unwrap();
        scaler.refresh().unwrap();
        assert_eq!(
            scaler.status().unwrap().geometry,
            Some(crate::video_geometry::TargetGeometry::uncropped(
                crate::video_geometry::NormalizedRect::WHOLE_FRAME
            ))
        );
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn configuration_notifications_update_cache_without_confirming_queries() {
        let mut steps = snapshot();
        steps.push(Step::Read(b"Rate92\r\nAspr3*1\r\nOscn4*1\r\n".to_vec()));
        steps.extend(exchange(b"\x1b0LS\r", b"In00 0*0*1\r\n"));
        steps.extend(sampling_refresh(
            b"1824\r\n",
            b"1026\r\n",
            b"+00000*+00000*01920*01080\r\n",
        ));
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        let before = scaler.status().unwrap().clone();
        for _ in 0..3 {
            assert_eq!(
                scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
                Some(ScalerChange::SettingsChanged)
            );
        }
        let status = scaler.status().unwrap();
        assert_eq!(status.output_timing.unwrap().dimensions.width, 2048);
        assert!(status.geometry.is_none());
        assert_eq!(status.sampled_at, before.sampled_at);
        assert_eq!(status.signal, before.signal);
        assert!(scaler.check_signal().unwrap().signal.unwrap().present);
        assert!(scaler.refresh_pending().unwrap());
        assert_eq!(scaler.status().unwrap().sampled_at, before.sampled_at);
        assert!(!scaler.refresh_pending().unwrap());
        assert_eq!(
            scaler
                .status()
                .unwrap()
                .output_timing
                .unwrap()
                .dimensions
                .width,
            2048
        );
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn inactive_settings_and_output_hotplug_do_not_read_or_invalidate_source() {
        let (mut scaler, script) = connected(snapshot());
        scaler.refresh().unwrap();
        let before = scaler.status().unwrap().clone();
        for (event, hint) in [
            (
                b"Aspr2*1\r\n".as_slice(),
                Some(ScalerChange::SettingsChanged),
            ),
            (
                b"Oscn1*2\r\n".as_slice(),
                Some(ScalerChange::SettingsChanged),
            ),
            (b"HplgO1\r\n".as_slice(), Some(ScalerChange::OutputHotplug)),
            (b"Test0\r\n".as_slice(), None),
            (b"Glok1\r\n".as_slice(), None),
            (b"SsavS0\r\n".as_slice(), None),
            (b"SsavM0\r\n".as_slice(), None),
            (b"SsavT0300\r\n".as_slice(), None),
            (b"Ausw0\r\n".as_slice(), None),
            (b"Psav0\r\n".as_slice(), None),
        ] {
            script
                .lock()
                .unwrap()
                .steps
                .push_back(Step::Read(event.into()));
            assert_eq!(
                scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
                hint
            );
            assert!(!scaler.refresh_pending().unwrap());
            assert_eq!(scaler.status(), Some(&before));
        }
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn auto_image_refreshes_only_sampling_and_geometry_without_freshening_source_rate() {
        let mut steps = snapshot();
        steps.push(Step::Read(b"Img\r\n".into()));
        steps.extend(sampling_refresh(
            b"1920\r\n",
            b"1080\r\n",
            b"+00000*+00000*01920*01080\r\n",
        ));
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        let before = scaler.status().unwrap().clone();
        scaler.wait_for_change(Duration::from_secs(1)).unwrap();
        assert!(scaler.status().unwrap().input_dimensions.is_none());
        assert!(scaler.refresh_pending().unwrap());
        assert_eq!(scaler.status(), Some(&before));
        assert!(!scaler.refresh_pending().unwrap());
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn reconfiguration_refreshes_source_without_configuration_or_consistency_queries() {
        for present in [true, false] {
            let mut steps = snapshot();
            steps.push(Step::Read(b"Reconfig\r\n".into()));
            steps.extend(snapshot_with(present, false));
            let (mut scaler, script) = connected(steps);
            scaler.refresh().unwrap();
            let before = scaler.status().unwrap().sampled_at;
            scaler.wait_for_change(Duration::from_secs(1)).unwrap();
            assert!(scaler.status().unwrap().signal.is_none());
            assert!(scaler.refresh_pending().unwrap());
            let after = scaler.status().unwrap();
            assert_eq!(after.signal.unwrap().present, present);
            assert!(after.sampled_at >= before);
            assert_eq!(after.input_dimensions.is_some(), present);
            assert!(!scaler.refresh_pending().unwrap());
            assert!(script.lock().unwrap().steps.is_empty());
        }
    }

    #[test]
    fn follow_mode_change_publishes_the_scaler_bars_from_the_observed_ximg_reply() {
        let mut steps = snapshot();
        steps.push(Step::Read(b"Reconfig\r\n".into()));
        let mut changed = cached_snapshot();
        for (command, reply) in [
            (
                b"I".as_slice(),
                b"Vid3 Typ4 Std- Blk0 Hrt037.9 Vrt060.3\r\n".as_slice(),
            ),
            (b"\x1bAPIX\r", b"Apix3*0800\r\n"),
            (b"\x1bALIN\r", b"Alin3*0600\r\n"),
            (b"\x1bXIMG\r", b"Ximg+00240*+00000*01440*01080\r\n"),
        ] {
            replace_reply(&mut changed, command, reply);
        }
        steps.extend(changed);
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        assert_eq!(
            scaler.status().unwrap().geometry,
            Some(crate::video_geometry::TargetGeometry::uncropped(
                crate::video_geometry::NormalizedRect::WHOLE_FRAME
            ))
        );
        assert_eq!(
            scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
            Some(ScalerChange::Reconfigured)
        );
        assert!(scaler.refresh_pending().unwrap());
        let status = scaler.status().unwrap();
        assert_eq!(
            status.input_dimensions,
            Some(ScalerDimensions {
                width: 800,
                height: 600
            })
        );
        assert_eq!(status.vertical_hz, Some(60.3));
        assert_eq!(
            status.geometry.unwrap().full_area.bounds(),
            (0.125, 0.0, 0.75, 1.0)
        );
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn ximg_and_overscan_changes_refresh_sampling_and_keep_source_freshness() {
        let mut steps = snapshot();
        steps.push(Step::Read(
            b"Oscn4*2\r\nXimg-00192*+00216*00960*01080\r\nAspr3*1\r\n".to_vec(),
        ));
        steps.extend(sampling_refresh(
            b"1728\r\n",
            b"0972\r\n",
            b"Ximg-00192*+00216*00960*01080\r\n",
        ));
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        let before = scaler.status().unwrap().clone();
        for _ in 0..3 {
            assert_eq!(
                scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
                Some(ScalerChange::SettingsChanged)
            );
        }
        assert!(scaler.status().unwrap().geometry.is_none());
        assert!(scaler.refresh_pending().unwrap());
        let after = scaler.status().unwrap();
        assert_eq!(after.sampled_at, before.sampled_at);
        assert_eq!(after.input_dimensions, before.input_dimensions);
        assert_eq!(after.vertical_hz, before.vertical_hz);
        assert_eq!(after.signal, before.signal);
        let geometry = after.geometry.unwrap();
        assert_eq!(geometry.visible_area.bounds(), (-0.1, 0.2, 0.5, 1.0));
        let (x, y, w, h) = geometry.full_area.bounds();
        for (actual, expected) in [
            (x, -23.0 / 180.0),
            (y, 13.0 / 90.0),
            (w, 5.0 / 9.0),
            (h, 10.0 / 9.0),
        ] {
            assert!((actual - expected).abs() < 1e-12);
        }
        assert!(!scaler.refresh_pending().unwrap());
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn observed_1080p_overscan_sampling_restores_full_source_and_mouse_projection() {
        let mut steps = snapshot();
        for (command, reply) in [
            (b"\x1bAPIX\r".as_slice(), b"Apix3*1728\r\n".as_slice()),
            (b"\x1bALIN\r", b"Alin3*0972\r\n"),
            (b"\x1b4OSCN\r", b"Oscn4*2\r\n"),
        ] {
            replace_reply(&mut steps, command, reply);
        }
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        let status = scaler.status().unwrap();
        assert_eq!(
            status.input_dimensions,
            Some(ScalerDimensions {
                width: 1920,
                height: 1080
            })
        );
        let geometry = status.geometry.unwrap();
        assert_eq!(
            geometry.visible_area,
            crate::video_geometry::NormalizedRect::WHOLE_FRAME
        );
        let (x, y, width, height) = geometry.full_area.bounds();
        for (actual, expected) in [
            (x, -1.0 / 18.0),
            (y, -1.0 / 18.0),
            (width, 10.0 / 9.0),
            (height, 10.0 / 9.0),
        ] {
            assert!((actual - expected).abs() < 1e-12);
        }
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn overscan_transitions_refresh_cropped_sampling_without_repolling_source_or_configuration() {
        const IMAGE: &[u8] = b"Ximg+00000*+00000*01920*01080\r\n";
        let changes = [
            (
                b"Oscn4*2\r\n".as_slice(),
                b"1728\r\n".as_slice(),
                b"0972\r\n".as_slice(),
                10.0 / 9.0,
            ),
            (
                b"Oscn4*1\r\n".as_slice(),
                b"1824\r\n".as_slice(),
                b"1026\r\n".as_slice(),
                20.0 / 19.0,
            ),
            (
                b"Oscn4*0\r\n".as_slice(),
                b"1920\r\n".as_slice(),
                b"1080\r\n".as_slice(),
                1.0,
            ),
            (
                b"Oscn4*2\r\n".as_slice(),
                b"1728\r\n".as_slice(),
                b"0972\r\n".as_slice(),
                10.0 / 9.0,
            ),
        ];
        let mut steps = snapshot();
        for (notification, width, height, _) in changes {
            steps.push(Step::Read(notification.to_vec()));
            steps.extend(sampling_refresh(width, height, IMAGE));
            // A later position-only event must use the retained raw sampling.
            steps.push(Step::Read(b"Hctr+00000\r\n".to_vec()));
            steps.extend(exchange(b"\x1bXIMG\r", IMAGE));
        }
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        let original = scaler.status().unwrap().clone();
        for (_, _, _, expected_width) in changes {
            assert_eq!(
                scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
                Some(ScalerChange::SettingsChanged)
            );
            assert!(scaler.status().unwrap().input_dimensions.is_none());
            assert!(scaler.refresh_pending().unwrap());
            let after = scaler.status().unwrap().clone();
            assert_eq!(after.input_dimensions, original.input_dimensions);
            assert_eq!(after.vertical_hz, original.vertical_hz);
            assert_eq!(after.signal, original.signal);
            assert_eq!(after.sampled_at, original.sampled_at);
            assert!((after.geometry.unwrap().full_area.bounds().2 - expected_width).abs() < 1e-12);
            assert_eq!(
                scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
                Some(ScalerChange::SettingsChanged)
            );
            assert!(scaler.refresh_pending().unwrap());
            assert_eq!(scaler.status(), Some(&after));
        }
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn pc_mode_ignores_saved_overscan_and_hd_mode_reuses_it_without_configuration_queries() {
        let mut steps = snapshot();
        replace_reply(&mut steps, b"\x1b4OSCN\r", b"2\r\n");
        let mut pc = cached_snapshot();
        replace_reply(&mut pc, b"\x1bAPIX\r", b"1280\r\n");
        replace_reply(&mut pc, b"\x1bALIN\r", b"1024\r\n");
        steps.extend(pc);
        steps.extend(cached_snapshot());
        let (mut scaler, script) = connected(steps);
        let mut first = None;
        for cropped in [true, false, true] {
            scaler.refresh().unwrap();
            let geometry = scaler.status().unwrap().geometry.unwrap();
            assert_eq!(
                geometry.visible_area,
                crate::video_geometry::NormalizedRect::WHOLE_FRAME
            );
            if cropped {
                assert!(geometry.full_area.bounds().0 < 0.0);
                assert_eq!(*first.get_or_insert(geometry), geometry);
            } else {
                assert_eq!(geometry.full_area, geometry.visible_area);
            }
        }
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn idle_signal_check_changes_only_signal_freshness_and_needs_no_refresh() {
        let mut steps = snapshot();
        steps.extend(exchange(b"\x1b0LS\r", b"In00 0*0*1\r\n"));
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        let mut before = scaler.status().unwrap().clone();
        let signal = scaler.check_signal().unwrap();
        before.signal.as_mut().unwrap().sampled_at = signal.sampled_at;
        assert_eq!(scaler.status(), Some(&before));
        assert!(!scaler.refresh_pending().unwrap());
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn heartbeat_absence_needs_no_reads_and_return_reuses_signal_result() {
        let mut steps = snapshot();
        steps.extend(exchange(b"\x1b0LS\r", b"In00 0*0*0\r\n"));
        steps.extend(exchange(b"\x1b0LS\r", b"In00 0*0*1\r\n"));
        let mut returned = cached_snapshot();
        let index = command_index(&returned, b"\x1b0LS\r");
        returned.drain(index..index + 2);
        steps.extend(returned);
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        let before = scaler.status().unwrap().sampled_at;
        assert!(!scaler.check_signal().unwrap().signal.unwrap().present);
        assert!(!scaler.refresh_pending().unwrap());
        let absent = scaler.status().unwrap();
        assert!(absent.input_dimensions.is_none());
        assert!(absent.vertical_hz.is_none());
        assert!(absent.geometry.is_none());
        assert_eq!(absent.sampled_at, before);
        let returned = scaler.check_signal().unwrap();
        assert!(returned.signal.unwrap().present);
        assert!(scaler.refresh_pending().unwrap());
        let present = scaler.status().unwrap();
        assert!(present.input_dimensions.is_some());
        assert_eq!(present.signal.unwrap().sampled_at, returned.sampled_at);
        assert!(!scaler.refresh_pending().unwrap());
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn trailing_source_event_interrupts_geometry_without_extra_queries_or_mixed_data() {
        let mut steps = snapshot();
        steps.push(Step::Read(b"Rate84\r\n".into()));
        steps.extend(exchange(
            b"\x1bXIMG\r",
            b"+00000*+00000*01920*01080\r\nReconfig\r\n",
        ));
        steps.extend(snapshot_with(false, false));
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        let before = scaler.status().unwrap().sampled_at;
        scaler.wait_for_change(Duration::from_secs(1)).unwrap();
        assert!(matches!(
            scaler.refresh_pending(),
            Err(ScalerError::ChangedDuringQuery)
        ));
        let status = scaler.status().unwrap();
        assert!(status.signal.is_none());
        assert!(status.geometry.is_none());
        assert!(status.input_dimensions.is_none());
        assert_eq!(status.sampled_at, before);
        assert!(scaler.refresh_pending().unwrap());
        assert!(!scaler.status().unwrap().signal.unwrap().present);
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn unavailable_configuration_is_cached_without_repeating_queries() {
        let mut steps = snapshot();
        replace_reply(&mut steps, b"\x1bRATE\r", b"2\r\n");
        replace_reply(&mut steps, b"\x1b4OSCN\r", b"E17\r\n");
        steps.extend(cached_snapshot());
        let (mut scaler, script) = connected(steps);
        for _ in 0..2 {
            scaler.refresh().unwrap();
            let status = scaler.status().unwrap();
            assert!(status.output_timing.is_none());
            assert!(status.geometry.is_none());
            assert!(status.input_dimensions.is_some());
        }
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn overscan_settings_are_cached_per_format_across_input_changes() {
        let for_source = |info: &[u8], overscan: Option<&[u8]>| {
            let mut steps = cached_snapshot();
            replace_reply(&mut steps, b"\x1b0LS\r", b"0*1*0\r\n");
            for step in &mut steps {
                if let Step::Read(bytes) = step
                    && bytes.as_slice() == INFO
                {
                    *bytes = info.to_vec();
                }
            }
            if let Some(command) = overscan {
                let index = steps.len();
                steps.splice(index..index, exchange(command, b"0\r\n"));
            }
            steps
        };
        let mut steps = snapshot();
        steps.extend(for_source(
            b"Vid2 Typ1 Std- Blk0 Hrt067.4 Vrt059.9\r\n",
            Some(b"\x1b1OSCN\r"),
        ));
        steps.extend(for_source(
            b"Vid2 Typ2 Std- Blk0 Hrt067.4 Vrt059.9\r\n",
            Some(b"\x1b2OSCN\r"),
        ));
        steps.extend(cached_snapshot());
        let (mut scaler, script) = connected(steps);
        for input in [3, 2, 2, 3] {
            scaler.refresh().unwrap();
            assert_eq!(scaler.status().unwrap().selected_input.number(), input);
        }
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn signal_check_before_initial_refresh_checks_communication_without_guessing_input() {
        let (mut scaler, script) = connected(exchange(b"\x1b0LS\r", b"In00 0*0*1\r\n"));
        let started = Instant::now();
        let backend: &mut dyn ScalerBackend = &mut scaler;
        let checked = backend.check_signal().unwrap();
        assert_eq!(checked.signal, None);
        assert!(checked.sampled_at >= started && checked.sampled_at <= Instant::now());
        assert!(backend.status().is_none());
        assert!(script.lock().unwrap().steps.is_empty());
        backend.close();
        assert!(matches!(backend.check_signal(), Err(ScalerError::NotOpen)));
    }

    #[test]
    fn signal_checks_use_one_command_and_do_not_refresh_cached_timing_or_geometry() {
        let mut steps = snapshot();
        steps.extend(exchange(b"\x1b0LS\r", b"In00 0*0*0\r\n"));
        steps.extend(exchange(b"\x1b0LS\r", b"In00 0*0*1\r\n"));
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        let before = scaler.status().unwrap().clone();
        for present in [false, true] {
            let checked = scaler.check_signal().unwrap();
            assert_eq!(
                checked.signal,
                Some(ScalerInputSignal {
                    input: ScalerInput(3),
                    present,
                })
            );
            assert!(checked.sampled_at >= before.sampled_at);
            let status = scaler.status().unwrap();
            assert_eq!(status.sampled_at, before.sampled_at);
            assert_eq!(status.output_timing, before.output_timing);
            assert_eq!(status.signal.unwrap().present, present);
            assert_eq!(status.signal.unwrap().sampled_at, checked.sampled_at);
            assert!(status.input_dimensions.is_none());
            assert!(status.vertical_hz.is_none());
            assert!(status.geometry.is_none());
        }
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn signal_checks_do_not_attach_presence_to_an_invalidated_source() {
        let mut steps = snapshot();
        steps.extend(exchange(b"\x1b0LS\r", b"In2 All\r\nIn00 0*1*0\r\n"));
        steps.extend(exchange(b"\x1b0LS\r", b"In00 0*1*0\r\n"));
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        let before = scaler.status().unwrap().clone();
        assert_eq!(scaler.check_signal().unwrap().signal, None);
        assert_eq!(
            scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
            Some(ScalerChange::InputChanged(ScalerInput(2)))
        );
        // The next check can use the selection explicitly supplied by In2 All.
        assert_eq!(
            scaler.check_signal().unwrap().signal,
            Some(ScalerInputSignal {
                input: ScalerInput(2),
                present: true
            })
        );
        let status = scaler.status().unwrap();
        assert_eq!(status.selected_input, ScalerInput(2));
        assert!(status.signal.unwrap().present);
        assert!(status.input_dimensions.is_none());
        assert_eq!(status.sampled_at, before.sampled_at);
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn nonfatal_refresh_failures_retain_cache_and_transport_failure_clears_it() {
        let mut steps = snapshot();
        steps.extend(exchange(b"I", b"E22\r\n"));
        let mut changed = cached_snapshot();
        replace_reply(&mut changed, b"\x1bAPIX\r", b"Reconfig\r\n1920\r\n");
        changed.truncate(command_index(&changed, b"\x1bAPIX\r") + 2);
        steps.extend(changed);
        steps.push(Step::Write(b"I".to_vec()));
        steps.push(Step::Fail(io::ErrorKind::TimedOut));
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        let before = scaler.status().unwrap().clone();
        assert!(matches!(scaler.refresh(), Err(ScalerError::Rejected(22))));
        assert_eq!(scaler.status(), Some(&before));
        assert!(matches!(
            scaler.refresh(),
            Err(ScalerError::ChangedDuringQuery)
        ));
        let status = scaler.status().unwrap();
        assert_eq!(status.sampled_at, before.sampled_at);
        assert!(status.signal.is_none());
        assert!(matches!(scaler.refresh(), Err(ScalerError::Timeout)));
        assert!(scaler.status().is_none());
        assert!(scaler.identity().is_none());
        assert!(script.lock().unwrap().closed);
    }

    #[test]
    fn signal_check_rejection_retains_cache_but_communication_failure_closes() {
        for failure in [
            Step::Fail(io::ErrorKind::TimedOut),
            Step::Read(b"In00 0*2*0\r\n".to_vec()),
        ] {
            let mut steps = snapshot();
            steps.extend(exchange(b"\x1b0LS\r", b"E22\r\n"));
            steps.push(Step::Write(b"\x1b0LS\r".to_vec()));
            steps.push(failure);
            let (mut scaler, script) = connected(steps);
            scaler.refresh().unwrap();
            let before = scaler.status().unwrap().clone();
            assert!(matches!(
                scaler.check_signal(),
                Err(ScalerError::Rejected(22))
            ));
            assert_eq!(scaler.status(), Some(&before));
            assert!(scaler.check_signal().is_err());
            assert!(scaler.status().is_none());
            assert!(script.lock().unwrap().closed);
            assert!(script.lock().unwrap().steps.is_empty());
        }
    }

    #[test]
    fn startup_and_reopen_enable_notifications_with_already_tagged_identification() {
        let (mut scaler, script) = scripted(vec![]);
        for _ in 0..2 {
            script.lock().unwrap().steps = startup(
                b"Reconfig\r\nPno60-1253-01\r\n",
                b"Test0\r\nBld1.28.0001\r\n",
                b"Img\r\nVrb3\r\n",
            )
            .into();
            scaler
                .open_io(
                    Box::new(FakeIo(script.clone())),
                    deadline(Duration::from_secs(1)).unwrap(),
                )
                .unwrap();
            assert_eq!(scaler.identity().unwrap().firmware, "1.28.0001");
            assert_eq!(
                scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
                Some(ScalerChange::Reconfigured)
            );
            assert_eq!(
                scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
                Some(ScalerChange::SettingsChanged)
            );
            assert!(script.lock().unwrap().steps.is_empty());
            scaler.close();
        }
    }

    #[test]
    fn notification_setup_failure_closes_without_retry_or_status_queries() {
        for reply in [
            Step::Read(b"Vrb2\r\n".to_vec()),
            Step::Read(b"E10\r\n".to_vec()),
            Step::Fail(io::ErrorKind::TimedOut),
            Step::Eof,
        ] {
            let mut steps = startup(b"60-1253-01\r\n", b"1.28.0001\r\n", b"");
            *steps.last_mut().unwrap() = reply;
            let (mut scaler, script) = scripted(steps);
            assert!(
                scaler
                    .open_io(
                        Box::new(FakeIo(script.clone())),
                        deadline(Duration::from_secs(1)).unwrap(),
                    )
                    .is_err()
            );
            assert!(scaler.identity().is_none());
            let script = script.lock().unwrap();
            assert!(script.closed);
            assert!(script.steps.is_empty());
        }
    }

    #[test]
    fn verbose_snapshot_accepts_tagged_replies_and_ignores_informational_events() {
        let mut steps = snapshot();
        for (command, reply) in [
            (
                b"\x1b0LS\r".as_slice(),
                b"SsavS0\r\nIn00 0*0*1\r\n".as_slice(),
            ),
            (b"\x1bAPIX\r", b"Test0\r\nApix3*01920\r\n"),
            (b"\x1bALIN\r", b"Glok1\r\nAlin3*01080\r\n"),
            (b"\x1bRATE\r", b"Rate84\r\n"),
            (b"\x1bXIMG\r", b"Ximg+00000*+00000*01920*01080\r\n"),
            (b"\x1b4OSCN\r", b"Oscn4*0\r\n"),
        ] {
            replace_reply(&mut steps, command, reply);
        }
        let (mut scaler, script) = connected(steps);
        scaler.refresh().unwrap();
        assert_eq!(
            scaler.status().unwrap().input_dimensions,
            Some(ScalerDimensions {
                width: 1920,
                height: 1080,
            })
        );
        assert_eq!(
            scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
            None
        );
        assert!(scaler.identity().is_some());
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn ignored_notifications_do_not_hide_the_wake_reconfiguration_or_send_commands() {
        let (mut scaler, script) = connected(vec![Step::Read(
            b"Test1\r\nGlok0\r\nSsavS2\r\nSsavS0\r\nHplgO1\r\nReconfig\r\nImg\r\n".to_vec(),
        )]);
        for expected in [
            ScalerChange::OutputHotplug,
            ScalerChange::Reconfigured,
            ScalerChange::SettingsChanged,
        ] {
            assert_eq!(
                scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
                Some(expected)
            );
        }
        assert_eq!(
            scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
            None
        );
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn changing_notification_values_are_coalesced_without_unbounded_history() {
        let (mut scaler, script) = connected(exchange(
            b"I",
            b"In1 All\r\nIn2 All\r\nIn3 All\r\nRate84\r\nRate92\r\nRate66\r\nAspr1*1\r\nAspr3*1\r\nAspr3*2\r\nE22\r\n",
        ));
        assert!(matches!(scaler.refresh(), Err(ScalerError::Rejected(22))));
        for expected in [
            ScalerChange::InputChanged(ScalerInput(3)),
            ScalerChange::SettingsChanged,
        ] {
            assert_eq!(
                scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
                Some(expected)
            );
        }
        assert_eq!(
            scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
            None
        );
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn events_and_split_crlf_are_received_while_idle_without_writes() {
        let (mut scaler, script) = connected(vec![
            Step::Read(b"Rec".to_vec()),
            Step::Fail(io::ErrorKind::TimedOut),
            Step::Read(b"onfig\r".to_vec()),
            Step::Read(b"\nIn2 All\r\nHplgO1\r\n".to_vec()),
        ]);
        let wait = Duration::from_secs(1);
        assert_eq!(scaler.wait_for_change(wait).unwrap(), None);
        assert!(scaler.identity().is_some());
        assert_eq!(
            scaler.wait_for_change(wait).unwrap(),
            Some(ScalerChange::Reconfigured)
        );
        assert_eq!(
            scaler.wait_for_change(wait).unwrap(),
            Some(ScalerChange::InputChanged(ScalerInput(2)))
        );
        assert_eq!(
            scaler.wait_for_change(wait).unwrap(),
            Some(ScalerChange::OutputHotplug)
        );
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn empty_lines_and_non_utf8_copyright_banner_do_not_hide_a_change() {
        let (mut scaler, _) = connected(vec![Step::Read(
            b"\r\n\xa9 Copyright 2014, Extron Electronics, DSC 301 HD\r\nReconfig\r\n".to_vec(),
        )]);
        assert_eq!(
            scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
            Some(ScalerChange::Reconfigured)
        );
        assert!(scaler.identity().is_some());
    }

    #[test]
    fn interleaved_events_invalidate_snapshot_but_do_not_break_the_connection() {
        for (event, hint) in [
            ("Reconfig", ScalerChange::Reconfigured),
            ("Img", ScalerChange::SettingsChanged),
            ("Rate92", ScalerChange::SettingsChanged),
            ("Aspr3*1", ScalerChange::SettingsChanged),
            ("Oscn4*1", ScalerChange::SettingsChanged),
        ] {
            let mut steps = snapshot();
            replace_reply(
                &mut steps,
                b"\x1bAPIX\r",
                format!("{event}\r\n1920\r\n").as_bytes(),
            );
            let end = command_index(&steps, b"\x1bAPIX\r") + 2;
            steps.truncate(end);
            let mut retry = snapshot();
            // Configuration already supplied by an event needs no query.
            let supplied = match event {
                "Rate92" => Some(b"\x1bRATE\r".as_slice()),
                "Oscn4*1" => Some(b"\x1b4OSCN\r".as_slice()),
                _ => None,
            };
            if let Some(command) = supplied {
                let index = command_index(&retry, command);
                retry.drain(index..index + 2);
            }
            steps.extend(retry);
            let (mut scaler, _) = connected(steps);
            assert!(matches!(
                scaler.refresh(),
                Err(ScalerError::ChangedDuringQuery)
            ));
            assert!(scaler.identity().is_some());
            assert_eq!(
                scaler.wait_for_change(Duration::from_secs(1)).unwrap(),
                Some(hint)
            );
            assert!(scaler.refresh().is_ok());
        }
    }

    #[test]
    fn source_refresh_does_not_send_a_second_information_query() {
        let (mut scaler, script) = connected(snapshot());
        scaler.refresh().unwrap();
        assert!(script.lock().unwrap().steps.is_empty());
        // Missing notifications can no longer be detected by comparing two I
        // replies. Observed notifications still interrupt dependent reads.
    }

    #[test]
    fn repeated_unsolicited_messages_are_bounded_and_cannot_starve_a_query() {
        let mut steps = exchange(b"I", &b"Reconfig\r\n".repeat(65));
        steps.push(Step::Read(INFO.into()));
        let (mut scaler, script) = connected(steps);
        assert!(matches!(scaler.refresh(), Err(ScalerError::Protocol(_))));
        assert!(scaler.identity().is_none());
        assert!(script.lock().unwrap().closed);
    }

    #[test]
    fn extra_numeric_reply_cannot_be_used_by_the_next_query() {
        let mut steps = exchange(b"I", INFO);
        steps.extend(exchange(b"\x1b0LS\r", b"0*0*1\r\n999\r\n"));
        let (mut scaler, script) = connected(steps);
        assert!(matches!(scaler.refresh(), Err(ScalerError::Protocol(_))));
        assert!(scaler.identity().is_none());
        assert!(script.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn absent_signal_is_success_and_does_not_publish_stale_source_timing() {
        let steps = snapshot_with(false, true);
        let (mut scaler, _) = connected(steps);
        scaler.refresh().unwrap();
        let status = scaler.status().unwrap();
        assert!(!status.signal.unwrap().present);
        assert_eq!(status.input_dimensions, None);
        assert_eq!(status.vertical_hz, None);
        assert_eq!(status.geometry, None);
        assert!(status.output_timing.is_some());
    }

    #[test]
    fn unresolved_geometry_does_not_hide_usable_source_metadata() {
        for (command, reply) in [
            (b"\x1bRATE\r".as_slice(), b"2\r\n".as_slice()),
            (b"\x1b4OSCN\r", b"E17\r\n"),
            (b"\x1bXIMG\r", b"+00000*+00000*00000*01080\r\n"),
        ] {
            let mut steps = snapshot();
            replace_reply(&mut steps, command, reply);
            let (mut scaler, _) = connected(steps);
            scaler.refresh().unwrap();
            let status = scaler.status().unwrap();
            assert_eq!(status.geometry, None);
            assert!(status.input_dimensions.is_some());
            assert_eq!(status.vertical_hz, Some(59.9));
            assert!(scaler.identity().is_some());
        }
    }

    #[test]
    fn inapplicable_sampling_reads_and_valid_rejections_preserve_connection() {
        let mut steps = snapshot();
        replace_reply(&mut steps, b"\x1bAPIX\r", b"E17\r\n");
        replace_reply(&mut steps, b"\x1bXIMG\r", b"E14\r\n");
        let (mut scaler, _) = connected(steps);
        scaler.refresh().unwrap();
        let status = scaler.status().unwrap();
        assert_eq!(status.input_dimensions, None);
        assert_eq!(status.geometry, None);
        assert!(scaler.identity().is_some());

        let (mut scaler, _) = connected(exchange(b"I", b"E22\r\n"));
        assert!(matches!(scaler.refresh(), Err(ScalerError::Rejected(22))));
        assert!(scaler.identity().is_some());
    }

    #[test]
    fn timeout_disconnect_malformed_and_oversize_replies_close_without_retry() {
        for reply in [
            Step::Fail(io::ErrorKind::TimedOut),
            Step::Eof,
            Step::Read(b"not a reply\r\n".to_vec()),
            Step::Read(vec![b'x'; 1024]),
            Step::Read(b"Vid3 Typ4 Std- Blk0 Hrt067.4 Vrt059.9\n".to_vec()),
        ] {
            let (mut scaler, script) = connected(vec![Step::Write(b"I".to_vec()), reply]);
            assert!(scaler.refresh().is_err());
            assert!(scaler.identity().is_none());
            assert!(script.lock().unwrap().closed);
            assert!(matches!(scaler.refresh(), Err(ScalerError::NotOpen)));
            assert!(
                !script
                    .lock()
                    .unwrap()
                    .steps
                    .iter()
                    .any(|step| matches!(step, Step::Write(_)))
            );
        }
    }

    #[test]
    fn startup_rejects_other_models_and_configuration_errors_without_losing_healthy_session() {
        assert!(ExtronScaler::new(Duration::ZERO).is_err());
        let script = Arc::new(Mutex::new(Script {
            steps: [
                vec![
                    Step::Write(b"\r".to_vec()),
                    Step::Fail(io::ErrorKind::TimedOut),
                ],
                exchange(b"N", b"60-9999-01\r\n"),
            ]
            .into_iter()
            .flatten()
            .collect(),
            ..Script::default()
        }));
        let mut scaler = ExtronScaler::new(Duration::from_secs(1)).unwrap();
        assert!(matches!(
            scaler.open_io(
                Box::new(FakeIo(script.clone())),
                deadline(Duration::from_secs(1)).unwrap()
            ),
            Err(ScalerError::IncompatibleDevice(_))
        ));
        assert!(script.lock().unwrap().closed);
        assert!(scaler.identity().is_none());
        let (mut scaler, _) = connected(vec![]);
        assert!(matches!(
            scaler.wait_for_change(Duration::ZERO),
            Err(ScalerError::InvalidRequest(_))
        ));
        assert!(scaler.ensure_closed().is_err());
        assert!(scaler.identity().is_some());
        scaler.close();
        scaler.close();
    }

    #[test]
    fn matches_only_known_extron_tty_candidates_without_assuming_node_numbers() {
        let devices = [
            (Subsystem::Tty, 0x1ce2, 0x0002),
            (Subsystem::Hidraw, 0x1ce2, 0x0002),
            (Subsystem::Tty, 0x1ce2, 0xffff),
            (Subsystem::Tty, 0xffff, 0x0002),
            (Subsystem::Tty, 0x1a86, 0xfe0c),
            (Subsystem::Tty, 0x1ce2, 0x0002),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, (subsystem, vendor_id, product_id))| Device {
            subsystem,
            devnode: format!("/dev/test-{index}").into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id,
                    product_id,
                },
                syspath: format!("/sys/devices/test-{index}").into(),
                link_speed_kbps: None,
            }),
            name: None,
        })
        .collect::<Vec<_>>();

        assert_eq!(ExtronScaler::find(&devices), vec![&devices[0], &devices[5]]);
        assert!(ExtronScaler::find(&devices[1..5]).is_empty());
        assert!(ExtronScaler::find(&[]).is_empty());
    }
}
