use super::ch9329_io::Ch9329Io;
use super::ch9329_protocol::{Command, ControllerKind, Reply};
use super::ch9329_session::Ch9329Session;
use super::find_candidates;
use super::hid_connection::{HidConnection, HidStatus, KeyboardLeds, TargetStatus};
use super::hid_device::HidDevice;
use super::hid_error::{HidConnectionError, HidError};
use super::hid_transport::{
    ABSOLUTE_COORDINATE_MAX, AbsoluteMouseReport, HidTransport, KeyboardReport, MOUSE_DELTA_MAX,
    MOUSE_DELTA_MIN, MouseButtons, RelativeMouseReport,
};
use super::serial_io::SerialIo;
use crate::device::{Device, Subsystem, UsbId};
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Serial-coordinate scale for the Windows 98 absolute-mouse workaround.
///
/// Windows 98's HID driver interprets each absolute axis as 0..65535 instead of
/// the descriptor's 0..32767. The firmware shifts the serial coordinate left by
/// three, so the normal 0..4095 range reaches only 0..32760 (the upper-left
/// quarter). Doubling the serial coordinate before that shift reaches 0..65520,
/// spanning the range Windows 98 expects. This is opt-in because it overflows
/// the descriptor maximum for a normally behaved target.
const WIN98_ABSOLUTE_SCALE: u16 = 2;

const SUPPORTED_CONTROLLERS: &[(UsbId, ControllerKind, &str)] = &[
    (
        UsbId {
            vendor_id: 0x1a86,
            product_id: 0xfe0c,
        },
        ControllerKind::KvmGo,
        "KVM-Go",
    ),
    // Explicit adapter support supplies a recovery hint, not proof of UART readiness.
    (
        UsbId {
            vendor_id: 0x1a86,
            product_id: 0x55d3,
        },
        ControllerKind::Ch9329,
        "CH9329",
    ),
    // CH340 bridge used by genuine CH9329-based Openterface products.
    (
        UsbId {
            vendor_id: 0x1a86,
            product_id: 0x7523,
        },
        ControllerKind::Ch9329,
        "CH9329+CH340",
    ),
];

const TARGET_USB_IDS: &[UsbId] = &[
    UsbId {
        vendor_id: 0x1a86,
        product_id: 0xfe00,
    },
    UsbId {
        vendor_id: 0x1a86,
        product_id: 0xe129,
    },
    // Genuine CH9329 compatibility operating mode 2, observed on the V1.8 module.
    UsbId {
        vendor_id: 0x1a86,
        product_id: 0xe329,
    },
];

fn unsupported_identity(device: &Device) -> String {
    match device.usb_id() {
        Some(usb_id) => format!("Unsupported HOST USB identity: {usb_id:?}"),
        None => "HID controller has no USB identity; a protocol override is required".into(),
    }
}

/// HID transport targeting KVM-Go's CH9329-like HOST serial firmware.
/// Owns at most one synchronized session; opening never injects input reports.
/// Genuine CH9329 opening selects persistent compatibility mode 2 when needed;
/// applying a change retires the connection for the recovery owner to reopen.
/// Discovery and serial synchronization/status have also been checked on a
/// genuine CH9329 module; its input delivery and reset remain unverified.
pub struct Ch9329HidTransport {
    session: Option<Ch9329Session>,
    timeout: Duration,
    protocol: Option<ControllerKind>,
    baud_rate: Option<u32>,
    /// Shared opt-in for the Windows 98 absolute-mouse workaround. Read at
    /// encode time so the application can toggle it while the worker runs.
    win98_flag: Arc<AtomicBool>,
}

impl Ch9329HidTransport {
    /// Creates a closed backend. Configuration survives close/open cycles.
    pub fn new(timeout: Duration) -> Result<Self, HidError> {
        if timeout.is_zero() || Instant::now().checked_add(timeout).is_none() {
            return Err(HidError::InvalidRequest(
                "Invalid transaction timeout".into(),
            ));
        }
        Ok(Self {
            session: None,
            timeout,
            protocol: None,
            baud_rate: None,
            win98_flag: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Forces a known controller kind instead of looking it up by USB ID.
    pub fn with_protocol(mut self, protocol: Option<ControllerKind>) -> Self {
        self.protocol = protocol;
        self
    }

    /// Overrides the serial rate selected by protocol or USB ID.
    pub fn with_baud_rate(mut self, baud_rate: Option<u32>) -> Self {
        self.baud_rate = baud_rate;
        self
    }

    /// Shares the runtime Windows 98 workaround flag with the application.
    pub fn with_win98_workaround(mut self, flag: Arc<AtomicBool>) -> Self {
        self.win98_flag = flag;
        self
    }

    fn open_io(
        &mut self,
        io: Box<dyn Ch9329Io + Send>,
        kind: ControllerKind,
    ) -> Result<(), HidError> {
        self.session = Some(
            Ch9329Session::new_for_controller(io, self.timeout, kind)?.with_compatibility_mode()?,
        );
        Ok(())
    }

    fn transact(&mut self, command: Command, payload: &[u8]) -> Result<Reply, HidError> {
        let result = self
            .session
            .as_mut()
            .ok_or(HidError::ConnectionFailed(HidConnectionError::NotOpen))?
            .transact(command, payload);
        // The session retains ownership after failure; this backend is its owner
        // and disposes of unusable I/O. Reopening always constructs a fresh session.
        if matches!(&result, Err(HidError::ConnectionFailed(_))) {
            self.session = None;
        }
        result
    }

    /// Returns all HOST serial controller candidates from the inventory.
    /// The application will select a candidate and handle ambiguity.
    pub fn find(devices: &[Device]) -> Vec<&Device> {
        devices
            .iter()
            .filter(|device| {
                device.subsystem == Subsystem::Tty
                    && device.usb_id().and_then(Self::controller_kind).is_some()
            })
            .collect()
    }

    /// Initial recovery family for an explicitly supported HOST USB identity.
    /// GetInfo verifies communication and supplies the actual controller identity.
    pub fn controller_kind(usb_id: UsbId) -> Option<ControllerKind> {
        SUPPORTED_CONTROLLERS
            .iter()
            .find_map(|(id, kind, _)| (*id == usb_id).then_some(*kind))
    }

    /// Backend model name for a supported HOST USB identity.
    pub fn display_name(device: &Device) -> Option<&'static str> {
        let usb_id = device.usb_id()?;
        SUPPORTED_CONTROLLERS
            .iter()
            .find_map(|(id, _, name)| (*id == usb_id).then_some(*name))
    }

    /// Opens raw serial I/O at the fixed rate selected by HOST USB identity.
    /// This does not synchronize the protocol or change the chip configuration.
    pub fn open_serial(device: &Device) -> io::Result<SerialIo> {
        let kind = device
            .usb_id()
            .and_then(Self::controller_kind)
            .ok_or_else(|| {
                io::Error::new(io::ErrorKind::InvalidInput, unsupported_identity(device))
            })?;
        Self::open_serial_for(device, kind, None)
    }

    fn open_serial_for(
        device: &Device,
        kind: ControllerKind,
        baud_rate: Option<u32>,
    ) -> io::Result<SerialIo> {
        SerialIo::open_at_baud(device, baud_rate.unwrap_or(kind.baud_rate()))
    }

    fn resolved_kind(&self, device: &Device) -> Option<ControllerKind> {
        self.protocol
            .or_else(|| device.usb_id().and_then(Self::controller_kind))
    }

    fn resolved_baud_rate(&self, kind: ControllerKind) -> u32 {
        self.baud_rate.unwrap_or(kind.baud_rate())
    }

    /// TARGET event-node candidates when TARGET USB is attached to this computer.
    /// Capabilities and exclusive access are checked separately by the caller.
    pub fn find_target_inputs(devices: &[Device]) -> Vec<&Device> {
        find_candidates(devices, Subsystem::Input, TARGET_USB_IDS)
    }
}

impl HidConnection for Ch9329HidTransport {
    fn open(&mut self, device: &Device) -> Result<(), HidError> {
        if self.session.is_some() {
            return Err(HidError::InvalidRequest(
                "Connection is already open".into(),
            ));
        }
        let kind = self
            .resolved_kind(device)
            .ok_or_else(|| HidError::InvalidRequest(unsupported_identity(device)))?;
        let io =
            SerialIo::open_at_baud(device, self.resolved_baud_rate(kind)).map_err(|error| {
                if error.kind() == io::ErrorKind::InvalidInput {
                    HidError::InvalidRequest(error.to_string())
                } else {
                    HidError::ConnectionFailed(error.into())
                }
            })?;
        self.open_io(Box::new(io), kind)
    }

    fn close(&mut self) {
        self.session = None;
    }

    fn reboot(&mut self) -> Result<(), HidError> {
        let session = self
            .session
            .take()
            .ok_or(HidError::ConnectionFailed(HidConnectionError::NotOpen))?;
        session.reboot()
    }

    fn query_status(&mut self) -> Result<HidStatus, HidError> {
        let reply = self.transact(Command::GetInfo, &[])?;
        // The session already validated the payload length and the 0/1 flag.
        Ok(HidStatus {
            target: if reply.payload[1] == 1 {
                TargetStatus::Enumerated
            } else {
                TargetStatus::NotEnumerated
            },
            keyboard_leds: Some(KeyboardLeds {
                num_lock: reply.payload[2] & 0x01 != 0,
                caps_lock: reply.payload[2] & 0x02 != 0,
                scroll_lock: reply.payload[2] & 0x04 != 0,
            }),
        })
    }
}

impl HidTransport for Ch9329HidTransport {
    fn win98_workaround(&self) -> bool {
        self.win98_flag.load(Ordering::Relaxed)
    }

    fn send_keyboard(&mut self, report: &KeyboardReport) -> Result<(), HidError> {
        let mut payload = [0; 8];
        payload[0] = report.modifiers;
        for (index, key) in report.keys.iter().enumerate() {
            if let Some(key) = key {
                let code = *key as u8;
                // Modifiers belong in the modifier byte, and ordinary-key slots
                // must not repeat a key already present in an earlier slot.
                if (0xe0..=0xe7).contains(&code) || report.keys[..index].contains(&Some(*key)) {
                    return Err(HidError::InvalidRequest(format!(
                        "Invalid ordinary keyboard usage: 0x{code:02x}"
                    )));
                }
                payload[index + 2] = code;
            }
        }
        self.transact(Command::Keyboard, &payload).map(|_| ())
    }

    /// Panics if coordinates or wheel exceed CH9329 bounds; callers map and split input.
    fn send_absolute_mouse(&mut self, report: &AbsoluteMouseReport) -> Result<(), HidError> {
        // Caller invariants: policy maps coordinates and splits wider deltas.
        assert!(
            report.x <= ABSOLUTE_COORDINATE_MAX && report.y <= ABSOLUTE_COORDINATE_MAX,
            "Absolute coordinates exceed CH9329 bounds"
        );
        assert!(
            (MOUSE_DELTA_MIN..=MOUSE_DELTA_MAX).contains(&report.wheel),
            "Wheel exceeds CH9329 bounds"
        );
        let (x, y) = if self.win98_flag.load(Ordering::Relaxed) {
            // The logical 0..=ABSOLUTE_COORDINATE_MAX range is validated above;
            // the workaround scales only the wire coordinate, which the firmware
            // then shifts left by three.
            (
                report.x * WIN98_ABSOLUTE_SCALE,
                report.y * WIN98_ABSOLUTE_SCALE,
            )
        } else {
            (report.x, report.y)
        };
        let [x_low, x_high] = x.to_le_bytes();
        let [y_low, y_high] = y.to_le_bytes();
        self.transact(
            Command::AbsoluteMouse,
            &[
                2,
                button_bits(report.buttons),
                x_low,
                x_high,
                y_low,
                y_high,
                report.wheel as u8,
            ],
        )
        .map(|_| ())
    }

    /// Panics if movement or wheel exceed -127..=127; callers split wider input.
    fn send_relative_mouse(&mut self, report: &RelativeMouseReport) -> Result<(), HidError> {
        assert!(
            [report.dx, report.dy, report.wheel]
                .into_iter()
                .all(|delta| (MOUSE_DELTA_MIN..=MOUSE_DELTA_MAX).contains(&delta)),
            "Relative movement or wheel exceeds CH9329 bounds"
        );
        self.transact(
            Command::RelativeMouse,
            &[
                1,
                button_bits(report.buttons),
                report.dx as u8,
                report.dy as u8,
                report.wheel as u8,
            ],
        )
        .map(|_| ())
    }
}

impl HidDevice for Ch9329HidTransport {}

fn button_bits(buttons: MouseButtons) -> u8 {
    u8::from(buttons.left) | (u8::from(buttons.right) << 1) | (u8::from(buttons.middle) << 2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::{Device, Subsystem, UsbId, UsbIdentity};
    use crate::hardware::ch9329_session::test_support::{
        ACK, INFO, Step, Trace, config_packet, keyboard_request, parameter_config, read,
        scripted_io, session, write,
    };
    use crate::hid_key::HidKey;
    use std::sync::{Arc, Mutex};

    fn backend(steps: Vec<Step>) -> (Ch9329HidTransport, Arc<Mutex<Trace>>) {
        let (session, trace) = session(steps);
        (
            Ch9329HidTransport {
                session: Some(session),
                timeout: Duration::from_secs(60),
                protocol: None,
                baud_rate: None,
                win98_flag: Arc::new(AtomicBool::new(false)),
            },
            trace,
        )
    }

    fn startup(info: &[u8]) -> Vec<Step> {
        vec![
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
            write(&[0x57, 0xab, 0, 0x0a, 1, 2, 0x0f]),
            read(&[0x57, 0xab, 0, 0xca, 1, 0xe3, 0xb0]),
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
            write(&[0x57, 0xab, 0, 1, 0, 3]),
            read(info),
        ]
    }

    #[test]
    fn genuine_open_checks_compatibility_mode_before_exposing_status_or_input() {
        let info = [0x57, 0xab, 0, 0x81, 8, 0x38, 1, 0, 0, 0, 0, 0, 0, 0xc4];
        let mut steps = startup(&info);
        steps.extend([
            write(&[0x57, 0xab, 0, 8, 0, 0x0a]),
            read(&config_packet(0x88, &parameter_config(2, 0))),
            write(&[0x57, 0xab, 0, 1, 0, 3]),
            read(&info),
        ]);
        let (io, trace) = scripted_io(steps);
        let mut backend = Ch9329HidTransport::new(Duration::from_secs(1)).unwrap();
        backend.open_io(io, ControllerKind::Ch9329).unwrap();
        assert_eq!(
            backend.query_status().unwrap().target,
            TargetStatus::Enumerated
        );
        assert!(trace.lock().unwrap().steps.is_empty());
        drop(backend);
        assert_eq!(trace.lock().unwrap().closes, 1);
    }

    fn neutral_keyboard() -> KeyboardReport {
        KeyboardReport {
            modifiers: 0,
            keys: [None; 6],
        }
    }

    #[test]
    fn closed_backend_is_a_sendable_non_generic_hid_device() {
        let mut backend: Box<dyn HidDevice + Send> =
            Box::new(Ch9329HidTransport::new(Duration::from_secs(1)).unwrap());
        assert!(matches!(
            backend.send_keyboard(&neutral_keyboard()),
            Err(HidError::ConnectionFailed(HidConnectionError::NotOpen))
        ));
        assert!(matches!(
            backend.reboot(),
            Err(HidError::ConnectionFailed(HidConnectionError::NotOpen))
        ));
        backend.close();
    }

    #[test]
    fn report_methods_send_exact_packets_without_merging_or_splitting() {
        let (mut backend, trace) = backend(vec![
            // Left Shift + A, twice; absolute with all buttons, signed wheel;
            // relative at the signed limits with middle button.
            write(&[0x57, 0xab, 0, 2, 8, 2, 0, 4, 0, 0, 0, 0, 0, 0x12]),
            read(ACK),
            write(&[0x57, 0xab, 0, 2, 8, 2, 0, 4, 0, 0, 0, 0, 0, 0x12]),
            read(ACK),
            write(&[
                0x57, 0xab, 0, 4, 7, 2, 7, 0xff, 0x0f, 0x34, 0x02, 0xfe, 0x58,
            ]),
            read(&[0x57, 0xab, 0, 0x84, 1, 0, 0x87]),
            write(&[0x57, 0xab, 0, 5, 5, 1, 4, 0x81, 0x7f, 0xff, 0x10]),
            read(&[0x57, 0xab, 0, 0x85, 1, 0, 0x88]),
        ]);
        let mut keyboard = neutral_keyboard();
        keyboard.modifiers = 2;
        keyboard.keys[0] = Some(HidKey::A);
        backend.send_keyboard(&keyboard).unwrap();
        backend.send_keyboard(&keyboard).unwrap();
        backend
            .send_absolute_mouse(&AbsoluteMouseReport {
                x: 4095,
                y: 0x234,
                buttons: MouseButtons {
                    left: true,
                    right: true,
                    middle: true,
                },
                wheel: -2,
            })
            .unwrap();
        backend
            .send_relative_mouse(&RelativeMouseReport {
                dx: -127,
                dy: 127,
                buttons: MouseButtons {
                    left: false,
                    right: false,
                    middle: true,
                },
                wheel: -1,
            })
            .unwrap();
        assert!(trace.lock().unwrap().steps.is_empty());
        backend.close();
        backend.close();
        assert_eq!(trace.lock().unwrap().closes, 1);
    }

    #[test]
    fn win98_workaround_doubles_absolute_coordinates() {
        let (mut backend, trace) = {
            let (session, trace) = session(vec![
                write(&[
                    0x57, 0xab, 0, 4, 7, 2, 7, 0xfe, 0x1f, 0x68, 0x04, 0xfe, 0x9d,
                ]),
                read(&[0x57, 0xab, 0, 0x84, 1, 0, 0x87]),
            ]);
            (
                Ch9329HidTransport {
                    session: Some(session),
                    timeout: Duration::from_secs(60),
                    protocol: None,
                    baud_rate: None,
                    win98_flag: Arc::new(AtomicBool::new(true)),
                },
                trace,
            )
        };
        backend
            .send_absolute_mouse(&AbsoluteMouseReport {
                x: 4095,
                y: 0x234,
                buttons: MouseButtons {
                    left: true,
                    right: true,
                    middle: true,
                },
                wheel: -2,
            })
            .unwrap();
        assert!(trace.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn invalid_keyboard_reports_do_not_touch_io_and_rejection_preserves_connection() {
        let (mut backend, trace) = backend(vec![
            write(&keyboard_request()),
            read(&[0x57, 0xab, 0, 0xc2, 1, 0xe5, 0xaa]),
            write(&keyboard_request()),
            read(ACK),
        ]);
        for keys in [
            [Some(HidKey::A), Some(HidKey::A), None, None, None, None],
            [Some(HidKey::LeftCtrl), None, None, None, None, None],
        ] {
            assert!(matches!(
                backend.send_keyboard(&KeyboardReport { modifiers: 0, keys }),
                Err(HidError::InvalidRequest(_))
            ));
        }
        assert!(trace.lock().unwrap().deadlines.is_empty());
        assert!(matches!(
            backend.send_keyboard(&neutral_keyboard()),
            Err(HidError::Rejected { status: 0xe5 })
        ));
        assert_eq!(trace.lock().unwrap().closes, 0);
        backend.send_keyboard(&neutral_keyboard()).unwrap();
        assert!(trace.lock().unwrap().steps.is_empty());
    }

    #[test]
    fn synchronization_status_and_reopen_use_fresh_sessions_without_neutral_input() {
        let mut backend = Ch9329HidTransport::new(Duration::from_secs(2)).unwrap();
        for (info, expected) in [
            (
                &[0x57, 0xab, 0, 0x81, 8, 1, 0, 0, 6, 0, 0, 0, 0, 0x92][..],
                TargetStatus::NotEnumerated,
            ),
            (INFO, TargetStatus::Enumerated),
        ] {
            let mut steps = startup(info);
            steps.extend([write(&[0x57, 0xab, 0, 1, 0, 3]), read(info)]);
            let (io, trace) = scripted_io(steps);
            backend.open_io(io, ControllerKind::KvmGo).unwrap();
            assert_eq!(backend.query_status().unwrap().target, expected);
            // A second open must not replace the working connection or touch a tty.
            assert!(matches!(
                backend.open(&device("/does/not/exist", Subsystem::Tty, 0, 0)),
                Err(HidError::InvalidRequest(_))
            ));
            assert!(trace.lock().unwrap().steps.is_empty());
            backend.close();
            assert_eq!(trace.lock().unwrap().closes, 1);
        }
    }

    #[test]
    fn one_status_transaction_decodes_target_and_all_keyboard_led_combinations() {
        for bits in (0..8).chain([0xff]) {
            let mut reply = vec![0x57_u8, 0xab, 0, 0x81, 8, 1, 1, bits, 6, 0, 0, 0, 0];
            reply.push(reply.iter().fold(0_u8, |sum, byte| sum.wrapping_add(*byte)));
            let (mut backend, trace) =
                backend(vec![write(&[0x57, 0xab, 0, 1, 0, 3]), read(&reply)]);
            assert_eq!(
                backend.query_status().unwrap(),
                HidStatus {
                    target: TargetStatus::Enumerated,
                    keyboard_leds: Some(KeyboardLeds {
                        num_lock: bits & 1 != 0,
                        caps_lock: bits & 2 != 0,
                        scroll_lock: bits & 4 != 0,
                    }),
                }
            );
            assert!(trace.lock().unwrap().steps.is_empty());
        }
    }

    #[test]
    fn failed_transaction_retires_session_without_retry_and_allows_fresh_open() {
        for (failure, expected_timeout) in [
            (io::ErrorKind::TimedOut, true),
            (io::ErrorKind::BrokenPipe, false),
        ] {
            let (mut backend, trace) = backend(vec![
                write(&keyboard_request()),
                Step::Read(Err(failure.into())),
            ]);
            match backend.send_keyboard(&neutral_keyboard()) {
                Err(HidError::ConnectionFailed(HidConnectionError::Timeout)) => {
                    assert!(expected_timeout)
                }
                Err(HidError::ConnectionFailed(HidConnectionError::Disconnected)) => {
                    assert!(!expected_timeout)
                }
                result => panic!("Unexpected result: {result:?}"),
            }
            assert_eq!(trace.lock().unwrap().closes, 1);
            assert!(trace.lock().unwrap().steps.is_empty());
            assert!(matches!(
                backend.send_keyboard(&neutral_keyboard()),
                Err(HidError::ConnectionFailed(HidConnectionError::NotOpen))
            ));
            let mut steps = startup(INFO);
            steps.extend([write(&keyboard_request()), read(ACK)]);
            let (io, new_trace) = scripted_io(steps);
            backend.open_io(io, ControllerKind::KvmGo).unwrap();
            backend.send_keyboard(&neutral_keyboard()).unwrap();
            assert!(new_trace.lock().unwrap().steps.is_empty());
            drop(backend);
            assert_eq!(new_trace.lock().unwrap().closes, 1);
        }
    }

    #[test]
    fn failed_open_releases_io_and_reports_incompatible_board() {
        for timeout in [Duration::ZERO, Duration::MAX] {
            assert!(matches!(
                Ch9329HidTransport::new(timeout),
                Err(HidError::InvalidRequest(_))
            ));
        }
        let mut backend = Ch9329HidTransport::new(Duration::from_secs(1)).unwrap();
        let (io, trace) = scripted_io(startup(&[
            0x57, 0xab, 0, 0x81, 8, 2, 1, 0, 6, 0, 0, 0, 0, 0x94,
        ]));
        assert!(matches!(
            backend.open_io(io, ControllerKind::KvmGo),
            Err(HidError::ConnectionFailed(
                HidConnectionError::IncompatibleDevice(_)
            ))
        ));
        assert_eq!(trace.lock().unwrap().closes, 1);
        assert!(trace.lock().unwrap().steps.is_empty());
        assert!(matches!(
            backend.query_status(),
            Err(HidError::ConnectionFailed(HidConnectionError::NotOpen))
        ));
        assert!(matches!(
            backend.open(&device("/does/not/exist", Subsystem::Input, 0, 0)),
            Err(HidError::InvalidRequest(_))
        ));
    }

    #[test]
    fn explicit_reboot_closes_backend_even_when_ack_is_missing() {
        let (mut backend, trace) = backend(vec![
            write(&[0x57, 0xab, 0, 0x31, 0, 0x33]),
            Step::Read(Err(io::ErrorKind::TimedOut.into())),
        ]);
        assert!(matches!(
            backend.reboot(),
            Err(HidError::ConnectionFailed(HidConnectionError::Timeout))
        ));
        assert!(trace.lock().unwrap().steps.is_empty());
        assert_eq!(trace.lock().unwrap().closes, 1);
        assert!(matches!(
            backend.query_status(),
            Err(HidError::ConnectionFailed(HidConnectionError::NotOpen))
        ));
    }

    fn device(path: &str, subsystem: Subsystem, vendor_id: u16, product_id: u16) -> Device {
        Device {
            subsystem,
            devnode: path.into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id,
                    product_id,
                },
                syspath: "/sys/devices/test-usb".into(),
                link_speed_kbps: None,
            }),
            name: None,
        }
    }

    #[test]
    fn supported_controllers_have_backend_names() {
        for (product_id, expected) in [
            (0xfe0c, "KVM-Go"),
            (0x55d3, "CH9329"),
            (0x7523, "CH9329+CH340"),
        ] {
            let device = device("/dev/ttyACM0", Subsystem::Tty, 0x1a86, product_id);
            assert_eq!(Ch9329HidTransport::display_name(&device), Some(expected));
        }
    }

    #[test]
    fn returns_all_host_serial_candidates() {
        for product_id in [0xfe0c, 0x55d3, 0x7523] {
            let devices = [
                device("/dev/ttyACM0", Subsystem::Tty, 0x1a86, 0xfe0c),
                device("/dev/input/event0", Subsystem::Input, 0x1a86, 0xfe00),
                device("/dev/hidraw0", Subsystem::Hidraw, 0x1a86, 0xfe0c),
                device("/dev/ttyACM1", Subsystem::Tty, 0x1234, 0xfe0c),
                device("/dev/ttyACM2", Subsystem::Tty, 0x1a86, 0xfe00),
                device("/dev/ttyUSB9", Subsystem::Tty, 0x1a86, product_id),
                device("/dev/hidraw1", Subsystem::Hidraw, 0x1a86, product_id),
                device("/dev/ttyACM3", Subsystem::Tty, 0x1234, product_id),
                device("/dev/ttyACM4", Subsystem::Tty, 0x1a86, 0xe129),
                device("/dev/ttyACM5", Subsystem::Tty, 0x1a86, 0x1234),
                device("/dev/ttyACM6", Subsystem::Tty, 0x1a86, 0xe329),
            ];

            assert_eq!(
                Ch9329HidTransport::find(&devices),
                vec![&devices[0], &devices[5]]
            );
            assert!(Ch9329HidTransport::find(&devices[1..5]).is_empty());
            assert!(Ch9329HidTransport::find(&devices[6..]).is_empty());
            assert_eq!(
                Ch9329HidTransport::controller_kind(devices[5].usb_id().unwrap()),
                Some(if product_id == 0xfe0c {
                    ControllerKind::KvmGo
                } else {
                    ControllerKind::Ch9329
                })
            );
            for device in &devices[7..] {
                assert_eq!(
                    Ch9329HidTransport::controller_kind(device.usb_id().unwrap()),
                    None
                );
            }
        }
    }

    #[test]
    fn target_inputs_match_the_target_identity_and_input_subsystem() {
        for product_id in [0xfe00, 0xe129, 0xe329] {
            let devices = [
                device("/dev/input/event4", Subsystem::Input, 0x1a86, product_id),
                device("/dev/input/event5", Subsystem::Input, 0x1a86, product_id),
                device("/dev/input/event6", Subsystem::Input, 0x1a86, 0xfe0c),
                device("/dev/input/event7", Subsystem::Input, 0x1234, product_id),
                device("/dev/hidraw0", Subsystem::Hidraw, 0x1a86, product_id),
                device("/dev/ttyACM0", Subsystem::Tty, 0x1a86, product_id),
                device("/dev/input/event8", Subsystem::Input, 0x1a86, 0x55d3),
                device("/dev/input/event9", Subsystem::Input, 0x1a86, 0x1234),
                device("/dev/input/event10", Subsystem::Input, 0x1a86, 0x7523),
            ];
            assert_eq!(
                Ch9329HidTransport::find_target_inputs(&devices),
                [&devices[0], &devices[1]]
            );
            assert!(Ch9329HidTransport::find_target_inputs(&devices[2..]).is_empty());
        }
    }

    #[test]
    fn forced_protocol_and_baud_override_the_usb_identity() {
        let device = device("/dev/ttyACM0", Subsystem::Tty, 0x1a86, 0xfe0c);
        let backend = Ch9329HidTransport::new(Duration::from_secs(1)).unwrap();
        assert_eq!(backend.resolved_kind(&device), Some(ControllerKind::KvmGo));
        assert_eq!(backend.resolved_baud_rate(ControllerKind::KvmGo), 115_200);

        let backend = backend.with_protocol(Some(ControllerKind::Ch9329));
        assert_eq!(backend.resolved_kind(&device), Some(ControllerKind::Ch9329));
        assert_eq!(backend.resolved_baud_rate(ControllerKind::Ch9329), 9_600);

        let backend = backend.with_baud_rate(Some(57_600));
        assert_eq!(backend.resolved_baud_rate(ControllerKind::Ch9329), 57_600);
    }

    #[test]
    fn empty_inventory_has_no_candidates() {
        assert!(Ch9329HidTransport::find(&[]).is_empty());
        assert!(Ch9329HidTransport::find_target_inputs(&[]).is_empty());
    }
}
