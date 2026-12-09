//! TARGET evdev discovery and exclusive access for same-PC hardware tests.
//! No controller commands or input injection are performed here.

use crate::support::usb::{TestResult, UsbEndpoint, UsbFixture, wait_for};
use evdev::raw_stream::RawDevice;
use evdev::{
    AbsInfo, AbsoluteAxisCode, AttributeSetRef, BusType, EventType, InputEvent, KeyCode,
    RelativeAxisCode, SynchronizationCode,
};
use nix::errno::Errno;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use waykvmviewer::discovery::discover;
use waykvmviewer::hardware::Ch9329HidTransport;

const MAX_OBSERVED_EVENTS: usize = 256;
const OBSERVATION_TIMEOUT: Duration = Duration::from_secs(1);
const QUIET_INTERVAL: Duration = Duration::from_millis(100);
const INPUT_READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Index into this owner's sorted event nodes, plus one raw kernel event.
#[derive(Debug)]
pub struct ObservedEvent {
    pub node: usize,
    pub event: InputEvent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputRole {
    Keyboard,
    AbsoluteMouse,
    RelativeMouse,
}

const REQUIRED_ROLES: [InputRole; 3] = [
    InputRole::Keyboard,
    InputRole::AbsoluteMouse,
    InputRole::RelativeMouse,
];

struct TargetNode {
    path: PathBuf,
    roles: Vec<InputRole>,
    device: RawDevice,
}

enum TargetInputs {
    Pending(String),
    Ready(Vec<TargetNode>),
}

/// Owns every relevant TARGET event node and its exclusive grab.
/// Dropping the file descriptors releases grabs, including on setup failure.
pub struct GrabbedTarget {
    nodes: Vec<TargetNode>,
}

impl GrabbedTarget {
    /// USB presence can precede event-node creation and udev permission updates.
    pub fn discover_and_grab(fixture: &UsbFixture) -> TestResult<Self> {
        let mut last_pending = String::new();
        let mut nodes = wait_for(
            "original TARGET input interfaces and read/write access",
            INPUT_READY_TIMEOUT,
            || match Self::try_open_target_inputs(fixture)? {
                TargetInputs::Ready(nodes) => Ok(Some(nodes)),
                TargetInputs::Pending(reason) => {
                    if reason != last_pending {
                        log::debug!("Waiting for TARGET input readiness: {reason}");
                    }
                    last_pending = reason;
                    Ok(None)
                }
            },
        )
        .map_err(|error| format!("{error}; last input readiness observation: {last_pending}"))?;

        // Validate all roles before grabbing. Any later failure drops this vector,
        // closing the already-grabbed nodes as well as the remaining open nodes.
        for node in &mut nodes {
            let fd = node.device.as_raw_fd();
            let flags = fcntl(fd, FcntlArg::F_GETFL).map_err(|error| {
                format!("Read flags for TARGET {}: {error}", node.path.display())
            })?;
            fcntl(
                fd,
                FcntlArg::F_SETFL(OFlag::from_bits_retain(flags) | OFlag::O_NONBLOCK),
            )
            .map_err(|error| format!("Set nonblocking TARGET {}: {error}", node.path.display()))?;
            node.device.grab().map_err(|error| {
                format!(
                    "Grab TARGET {}: {error}; close other input-grabbing clients",
                    node.path.display()
                )
            })?;
            log::debug!("Grabbed TARGET {}", node.path.display());
        }
        if !fixture.is_present(UsbEndpoint::Target)? {
            return Err("TARGET disappeared during input setup".into());
        }
        Ok(Self { nodes })
    }

    fn try_open_target_inputs(fixture: &UsbFixture) -> TestResult<TargetInputs> {
        if !fixture.is_present(UsbEndpoint::Target)? {
            return Err("TARGET USB is absent".into());
        }
        let devices = discover().map_err(|error| format!("Discover TARGET endpoints: {error}"))?;
        let mut nodes = Vec::new();
        for endpoint in Ch9329HidTransport::find_target_inputs(&devices) {
            let Some(usb) = endpoint.usb.as_ref() else {
                return Err(format!("TARGET input has no USB identity: {endpoint:?}"));
            };
            if usb.syspath != fixture.usb_path(UsbEndpoint::Target) {
                return Err(format!(
                    "TARGET input belongs to another USB port: {endpoint:?}"
                ));
            }
            let path = endpoint.devnode.as_path();
            if !is_event_node(path) {
                continue;
            }
            let device = match RawDevice::open(path) {
                Ok(device) => device,
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    return Ok(TargetInputs::Pending(format!(
                        "Open TARGET {}: {error}; check input-node permissions",
                        path.display()
                    )));
                }
                Err(error) => {
                    return Err(format!("Open TARGET {}: {error}", path.display()));
                }
            };
            let identity = device.input_id();
            if identity.bus_type() != BusType::BUS_USB
                || identity.vendor() != usb.id.vendor_id
                || identity.product() != usb.id.product_id
            {
                return Err(format!(
                    "TARGET identity changed at {}: {identity:?}",
                    path.display()
                ));
            }
            let absolute: Vec<_> = device
                .get_absinfo()
                .map_err(|error| format!("Inspect TARGET axes at {}: {error}", path.display()))?
                .collect();
            let roles = classify(
                device.supported_keys(),
                device.supported_relative_axes(),
                &absolute,
            );
            if !roles.is_empty() {
                log::debug!("TARGET {}: {roles:?}", path.display());
                nodes.push(TargetNode {
                    path: path.to_path_buf(),
                    roles,
                    device,
                });
            }
        }
        nodes.sort_by(|left, right| left.path.cmp(&right.path));
        let roles: Vec<_> = nodes.iter().flat_map(|node| &node.roles).copied().collect();
        let missing = missing_roles(&roles);
        if !missing.is_empty() {
            return Ok(TargetInputs::Pending(format!(
                "TARGET input interfaces missing: {missing:?}; found {roles:?}"
            )));
        }
        Ok(TargetInputs::Ready(nodes))
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Discards queued baseline/cleanup events until a quiet interval is observed.
    pub fn drain_events(&mut self) -> TestResult<()> {
        let deadline = Instant::now() + OBSERVATION_TIMEOUT;
        let mut count = 0;
        while Instant::now() < deadline {
            let events = self.read_events((Instant::now() + QUIET_INTERVAL).min(deadline))?;
            if events.is_empty() && Instant::now() < deadline {
                return Ok(());
            }
            count += events.len();
            if count > MAX_OBSERVED_EVENTS {
                return Err("Too many TARGET events while waiting for a quiet baseline".into());
            }
        }
        Err("TARGET did not reach a quiet baseline within one second".into())
    }

    /// Checks actual kernel key state, including when a neutral report emits no event.
    pub fn check_key_released(&self, key: KeyCode) -> TestResult<()> {
        self.check_released(InputRole::Keyboard, &[key])
    }

    pub(crate) fn check_released(&self, role: InputRole, keys: &[KeyCode]) -> TestResult<()> {
        for node in self.nodes.iter().filter(|node| node.roles.contains(&role)) {
            let held = node.device.get_key_state().map_err(|error| {
                format!("Read TARGET key state at {}: {error}", node.path.display())
            })?;
            for key in keys {
                if held.contains(*key) {
                    return Err(format!(
                        "TARGET {} still holds {key:?}",
                        node.path.display()
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn expect_keyboard_transitions(&mut self, expected: &[(KeyCode, i32)]) -> TestResult<()> {
        self.expect_input(InputRole::Keyboard, expected, [0; 3], None)
    }

    fn absolute_at(&self, position: [u16; 2]) -> TestResult<bool> {
        for node in self
            .nodes
            .iter()
            .filter(|node| node.roles.contains(&InputRole::AbsoluteMouse))
        {
            let axes: Vec<_> = node
                .device
                .get_absinfo()
                .map_err(|error| format!("Read TARGET axes at {}: {error}", node.path.display()))?
                .collect();
            if absolute_position_matches(&axes, position) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Accumulates events across batches, within one deadline and event budget.
    pub(crate) fn expect_input(
        &mut self,
        role: InputRole,
        expected_keys: &[(KeyCode, i32)],
        expected_motion: [i64; 3],
        position: Option<[u16; 2]>,
    ) -> TestResult<()> {
        let deadline = Instant::now() + OBSERVATION_TIMEOUT;
        let mut observed = InputObservation::default();
        let mut count = 0;
        while Instant::now() < deadline {
            let events = self.read_events(deadline)?;
            if events.is_empty() {
                break;
            }
            count += events.len();
            if count > MAX_OBSERVED_EVENTS {
                return Err(format!("Too many TARGET events while waiting for {role:?}"));
            }
            for observation in events {
                if self.nodes[observation.node].roles.contains(&role) {
                    observed.append(observation.event);
                }
            }
            if !expected_keys.starts_with(&observed.keys) {
                return Err(format!(
                    "Unexpected TARGET {role:?} transitions; expected {expected_keys:?}; observed {observed:?}"
                ));
            }
            if observed.report_seen
                && observed.keys == expected_keys
                && observed.motion == expected_motion
            {
                let position_matches = match position {
                    Some(position) => self.absolute_at(position)?,
                    None => true,
                };
                if position_matches {
                    return Ok(());
                }
            }
        }
        Err(format!(
            "Timed out waiting for TARGET {role:?}: keys={expected_keys:?}, motion={expected_motion:?}, position={position:?}; observed {observed:?}"
        ))
    }

    /// Returns one bounded batch, or an empty vector when the deadline expires.
    /// Timeout is an idle observation. Disconnect, dropped events, or exceeding
    /// the batch limit invalidates the observation and returns an error.
    pub fn read_events(&mut self, deadline: Instant) -> TestResult<Vec<ObservedEvent>> {
        loop {
            // PollFd borrows each fd. End those borrows before reading mutably.
            let ready = {
                let mut descriptors: Vec<_> = self
                    .nodes
                    .iter()
                    .map(|node| PollFd::new(node.device.as_fd(), PollFlags::POLLIN))
                    .collect();
                wait_readable(&mut descriptors, deadline)?
            };
            if ready.is_empty() {
                return Ok(Vec::new());
            }
            let mut observations = Vec::new();
            for index in ready {
                let node = &mut self.nodes[index];
                match node.device.fetch_events() {
                    Ok(events) => append_events(&mut observations, index, events)
                        .map_err(|error| format!("TARGET {}: {error}", node.path.display()))?,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) =>
                    {
                        continue;
                    }
                    Err(error) => {
                        return Err(format!("Read TARGET {}: {error}", node.path.display()));
                    }
                }
            }
            if !observations.is_empty() {
                return Ok(observations);
            }
            // Spurious readiness or interruption must not restart the deadline.
        }
    }
}

#[derive(Debug, Default)]
struct InputObservation {
    keys: Vec<(KeyCode, i32)>,
    motion: [i64; 3],
    report_seen: bool,
}

impl InputObservation {
    fn append(&mut self, event: InputEvent) {
        if let Some(key) = key_transition(event) {
            self.keys.push(key);
        }
        if event.event_type() == EventType::RELATIVE {
            let axis = match RelativeAxisCode(event.code()) {
                RelativeAxisCode::REL_X => Some(0),
                RelativeAxisCode::REL_Y => Some(1),
                RelativeAxisCode::REL_WHEEL => Some(2),
                _ => None,
            };
            if let Some(axis) = axis {
                self.motion[axis] += i64::from(event.value());
            }
        }
        if event.event_type() == EventType::SYNCHRONIZATION
            && event.code() == SynchronizationCode::SYN_REPORT.0
        {
            self.report_seen = true;
        }
    }
}

fn absolute_position_matches(axes: &[(AbsoluteAxisCode, AbsInfo)], position: [u16; 2]) -> bool {
    // The 12-bit serial position maps into the TARGET descriptor's range.
    // Rounding and the firmware's left shift can differ by up to eight units.
    const TOLERANCE: f64 = 8.0;
    [
        (AbsoluteAxisCode::ABS_X, position[0]),
        (AbsoluteAxisCode::ABS_Y, position[1]),
    ]
    .iter()
    .all(|(axis, coordinate)| {
        axes.iter()
            .find(|(code, _)| code == axis)
            .is_some_and(|(_, info)| {
                let span = f64::from(info.maximum()) - f64::from(info.minimum());
                let expected = f64::from(info.minimum()) + f64::from(*coordinate) / 4095.0 * span;
                span > 0.0 && (f64::from(info.value()) - expected).abs() <= TOLERANCE
            })
    })
}

fn key_transition(event: InputEvent) -> Option<(KeyCode, i32)> {
    if event.event_type() == EventType::KEY && event.value() != 2 {
        Some((KeyCode(event.code()), event.value()))
    } else {
        None
    }
}

fn wait_readable(descriptors: &mut [PollFd<'_>], deadline: Instant) -> TestResult<Vec<usize>> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(Vec::new());
        }
        // poll has millisecond resolution; avoid a busy loop below one millisecond.
        let timeout = PollTimeout::try_from(remaining.max(Duration::from_millis(1)))
            .unwrap_or(PollTimeout::MAX);
        match poll(descriptors, timeout) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Err(error) => return Err(format!("Poll TARGET event nodes: {error}")),
            Ok(_) => {}
        }
        let mut ready = Vec::new();
        for (index, descriptor) in descriptors.iter().enumerate() {
            let flags = descriptor
                .revents()
                .ok_or_else(|| format!("Invalid poll flags for TARGET node {index}"))?;
            if flags.intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL) {
                return Err(format!(
                    "TARGET node {index} disconnected or failed: {flags:?}"
                ));
            }
            if flags.contains(PollFlags::POLLIN) {
                ready.push(index);
            }
        }
        if !ready.is_empty() {
            return Ok(ready);
        }
    }
}

fn append_events(
    observations: &mut Vec<ObservedEvent>,
    node: usize,
    events: impl Iterator<Item = InputEvent>,
) -> TestResult<()> {
    let mut received = false;
    for event in events {
        received = true;
        if event.event_type() == EventType::SYNCHRONIZATION
            && event.code() == SynchronizationCode::SYN_DROPPED.0
        {
            return Err("SYN_DROPPED invalidated TARGET event observation".into());
        }
        if observations.len() >= MAX_OBSERVED_EVENTS {
            return Err(format!(
                "TARGET observation exceeded {MAX_OBSERVED_EVENTS} events"
            ));
        }
        log::trace!("TARGET node {node} RX: {event:?}");
        observations.push(ObservedEvent { node, event });
    }
    if !received {
        return Err("EOF while reading TARGET events".into());
    }
    Ok(())
}

fn is_event_node(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("event"))
        .is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn missing_roles(roles: &[InputRole]) -> Vec<InputRole> {
    REQUIRED_ROLES
        .into_iter()
        .filter(|role| !roles.contains(role))
        .collect()
}

fn classify(
    keys: Option<&AttributeSetRef<KeyCode>>,
    relative: Option<&AttributeSetRef<RelativeAxisCode>>,
    absolute: &[(AbsoluteAxisCode, AbsInfo)],
) -> Vec<InputRole> {
    let mut roles = Vec::new();
    let has_keys = |required: &[KeyCode]| {
        keys.is_some_and(|keys| required.iter().all(|key| keys.contains(*key)))
    };
    if has_keys(&[
        KeyCode::KEY_A,
        KeyCode::KEY_Z,
        KeyCode::KEY_ENTER,
        KeyCode::KEY_LEFTSHIFT,
        KeyCode::KEY_RIGHTSHIFT,
    ]) {
        roles.push(InputRole::Keyboard);
    }
    if has_keys(&[KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE]) {
        let has_axis = |axis| relative.is_some_and(|axes| axes.contains(axis));
        if has_axis(RelativeAxisCode::REL_WHEEL) {
            if has_axis(RelativeAxisCode::REL_X) && has_axis(RelativeAxisCode::REL_Y) {
                roles.push(InputRole::RelativeMouse);
            }
            let valid_absolute = |axis| {
                absolute
                    .iter()
                    .any(|(code, info)| *code == axis && info.minimum() < info.maximum())
            };
            if valid_absolute(AbsoluteAxisCode::ABS_X) && valid_absolute(AbsoluteAxisCode::ABS_Y) {
                roles.push(InputRole::AbsoluteMouse);
            }
        }
    }
    roles
}

#[cfg(test)]
mod tests {
    use super::*;
    use evdev::AttributeSet;
    use std::io::Write;
    use std::os::unix::net::UnixStream;

    #[test]
    fn mouse_observation_sums_signed_motion_and_preserves_button_transitions() {
        let mut observed = InputObservation::default();
        observed.append(InputEvent::new(EventType::KEY.0, KeyCode::BTN_LEFT.0, 1));
        for (x, y, wheel) in [(40, -30, 2), (-15, 25, -1)] {
            for (code, value) in [
                (RelativeAxisCode::REL_X, x),
                (RelativeAxisCode::REL_Y, y),
                (RelativeAxisCode::REL_WHEEL, wheel),
            ] {
                observed.append(InputEvent::new(EventType::RELATIVE.0, code.0, value));
            }
        }
        assert!(!observed.report_seen);
        observed.append(InputEvent::new(EventType::KEY.0, KeyCode::BTN_LEFT.0, 0));
        observed.append(InputEvent::new(
            EventType::SYNCHRONIZATION.0,
            SynchronizationCode::SYN_REPORT.0,
            0,
        ));
        assert_eq!(observed.motion, [25, -5, 1]);
        assert_eq!(
            observed.keys,
            [(KeyCode::BTN_LEFT, 1), (KeyCode::BTN_LEFT, 0)]
        );
        assert!(observed.report_seen);
    }

    #[test]
    fn absolute_positions_use_both_advertised_ranges_and_allow_quantization() {
        let mut axes = [
            (
                AbsoluteAxisCode::ABS_X,
                AbsInfo::new(32760, 0, 32767, 0, 0, 0),
            ),
            (AbsoluteAxisCode::ABS_Y, AbsInfo::new(0, 0, 32767, 0, 0, 0)),
        ];
        assert!(absolute_position_matches(&axes, [4095, 0]));
        assert!(!absolute_position_matches(&axes, [0, 4095]));
        assert!(!absolute_position_matches(&axes[..1], [4095, 0]));
        axes[0].1 = AbsInfo::new(32758, 0, 32767, 0, 0, 0);
        assert!(!absolute_position_matches(&axes, [4095, 0]));
        axes[0].1 = AbsInfo::new(16384, 0, 32767, 0, 0, 0);
        axes[1].1 = axes[0].1;
        assert!(absolute_position_matches(&axes, [2048, 2048]));
        axes[0].1 = AbsInfo::new(-100, -100, 100, 0, 0, 0);
        axes[1].1 = AbsInfo::new(500, 200, 500, 0, 0, 0);
        assert!(absolute_position_matches(&axes, [0, 4095]));
    }

    #[test]
    fn keyboard_transitions_preserve_press_release_and_ignore_repeat_and_other_events() {
        let events = [
            InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 1),
            InputEvent::new(
                EventType::SYNCHRONIZATION.0,
                SynchronizationCode::SYN_REPORT.0,
                0,
            ),
            InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 2),
            InputEvent::new(EventType::RELATIVE.0, RelativeAxisCode::REL_X.0, 1),
            InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 0),
        ];
        assert_eq!(
            events
                .into_iter()
                .filter_map(key_transition)
                .collect::<Vec<_>>(),
            [(KeyCode::KEY_A, 1), (KeyCode::KEY_A, 0)]
        );
    }

    #[test]
    fn polling_handles_idle_ready_expired_and_disconnected_fds() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let mut descriptors = [PollFd::new(reader.as_fd(), PollFlags::POLLIN)];
        assert!(
            wait_readable(&mut descriptors, Instant::now() + Duration::from_millis(2))
                .unwrap()
                .is_empty()
        );
        writer.write_all(&[1]).unwrap();
        assert!(
            wait_readable(&mut descriptors, Instant::now())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            wait_readable(&mut descriptors, Instant::now() + Duration::from_secs(1)).unwrap(),
            [0]
        );
        // A pending readable byte must not hide the peer's disconnection.
        drop(writer);
        expect_disconnected(&mut descriptors);
    }

    /// Requires a disconnection report while the readable byte stays unread.
    ///
    /// A concurrent `Command` spawn forks a child that transiently inherits open
    /// descriptors: close-on-exec only takes effect at exec. While that child
    /// holds the peer descriptor the kernel does not report `POLLHUP`, so a
    /// single poll may observe plain readiness. Retry within one deadline
    /// rather than attributing that transient state to `wait_readable`.
    fn expect_disconnected(descriptors: &mut [PollFd<'_>]) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match wait_readable(descriptors, deadline) {
                Err(_) => return,
                Ok(ready) => {
                    assert!(
                        Instant::now() < deadline,
                        "Disconnection was not reported before the deadline"
                    );
                    assert!(
                        !ready.is_empty(),
                        "Poll reported readiness without a readable descriptor"
                    );
                    std::thread::yield_now();
                }
            }
        }
    }

    #[test]
    fn event_batches_preserve_raw_events_and_reject_loss_eof_and_overflow() {
        let down = InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 1);
        let up = InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 0);
        let mut observations = Vec::new();
        append_events(&mut observations, 2, [down, up].into_iter()).unwrap();
        assert_eq!(
            observations
                .iter()
                .map(|event| (event.node, event.event.code(), event.event.value()))
                .collect::<Vec<_>>(),
            [(2, KeyCode::KEY_A.0, 1), (2, KeyCode::KEY_A.0, 0)]
        );
        let dropped = InputEvent::new(
            EventType::SYNCHRONIZATION.0,
            SynchronizationCode::SYN_DROPPED.0,
            0,
        );
        assert!(
            append_events(&mut observations, 2, [dropped].into_iter())
                .unwrap_err()
                .contains("SYN_DROPPED")
        );
        assert!(
            append_events(&mut observations, 2, std::iter::empty())
                .unwrap_err()
                .contains("EOF")
        );
        assert!(
            append_events(
                &mut observations,
                2,
                std::iter::repeat_n(down, MAX_OBSERVED_EVENTS)
            )
            .is_err()
        );
        assert_eq!(observations.len(), MAX_OBSERVED_EVENTS);
    }

    #[test]
    fn event_node_names_require_a_numeric_suffix() {
        for name in ["/dev/input/event0", "/dev/input/event999"] {
            assert!(is_event_node(Path::new(name)));
        }
        for name in ["/dev/input/mouse0", "event", "event-1", "event1junk"] {
            assert!(!is_event_node(Path::new(name)));
        }
    }

    #[test]
    fn capabilities_can_provide_separate_or_combined_roles() {
        let keyboard: AttributeSet<_> = [
            KeyCode::KEY_A,
            KeyCode::KEY_Z,
            KeyCode::KEY_ENTER,
            KeyCode::KEY_LEFTSHIFT,
            KeyCode::KEY_RIGHTSHIFT,
        ]
        .into_iter()
        .collect();
        let buttons: AttributeSet<_> = [KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE]
            .into_iter()
            .collect();
        let relative: AttributeSet<_> = [
            RelativeAxisCode::REL_X,
            RelativeAxisCode::REL_Y,
            RelativeAxisCode::REL_WHEEL,
        ]
        .into_iter()
        .collect();
        let absolute = [
            (AbsoluteAxisCode::ABS_X, AbsInfo::new(0, 0, 32767, 0, 0, 0)),
            (AbsoluteAxisCode::ABS_Y, AbsInfo::new(0, -100, 100, 0, 0, 0)),
        ];
        assert_eq!(classify(Some(&keyboard), None, &[]), [InputRole::Keyboard]);
        assert_eq!(
            classify(Some(&buttons), Some(&relative), &[]),
            [InputRole::RelativeMouse]
        );
        let wheel: AttributeSet<_> = [RelativeAxisCode::REL_WHEEL].into_iter().collect();
        assert_eq!(
            classify(Some(&buttons), Some(&wheel), &absolute),
            [InputRole::AbsoluteMouse]
        );
        let combined: AttributeSet<_> = keyboard.iter().chain(buttons.iter()).collect();
        let roles = classify(Some(&combined), Some(&relative), &absolute);
        assert!(missing_roles(&roles).is_empty());
        assert_eq!(
            missing_roles(&[InputRole::Keyboard]),
            [InputRole::AbsoluteMouse, InputRole::RelativeMouse]
        );
        assert_eq!(missing_roles(&[]), REQUIRED_ROLES);
    }

    #[test]
    fn consumer_keys_stylus_and_invalid_axis_ranges_are_not_basic_mice() {
        let consumer: AttributeSet<_> = [KeyCode::KEY_VOLUMEUP, KeyCode::KEY_POWER]
            .into_iter()
            .collect();
        let stylus: AttributeSet<_> = [KeyCode::BTN_TOUCH, KeyCode::BTN_TOOL_PEN]
            .into_iter()
            .collect();
        let buttons: AttributeSet<_> = [KeyCode::BTN_LEFT, KeyCode::BTN_RIGHT, KeyCode::BTN_MIDDLE]
            .into_iter()
            .collect();
        let wheel: AttributeSet<_> = [RelativeAxisCode::REL_WHEEL].into_iter().collect();
        let mut axes = [
            (AbsoluteAxisCode::ABS_X, AbsInfo::new(0, 0, 32767, 0, 0, 0)),
            (AbsoluteAxisCode::ABS_Y, AbsInfo::new(0, 0, 32767, 0, 0, 0)),
        ];
        assert!(classify(Some(&consumer), None, &[]).is_empty());
        assert!(classify(Some(&stylus), Some(&wheel), &axes).is_empty());
        assert!(classify(Some(&buttons), Some(&wheel), &axes[..1]).is_empty());
        for (minimum, maximum) in [(100, 100), (200, 100)] {
            axes[1].1 = AbsInfo::new(0, minimum, maximum, 0, 0, 0);
            assert!(classify(Some(&buttons), Some(&wheel), &axes).is_empty());
        }
        assert!(classify(Some(&buttons), None, &axes).is_empty());
    }
}
