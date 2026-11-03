//! Same-PC HID loopback latency benchmark (`benchmark hid`).

use crate::measurement::{jitter_delay, print_summary};
use ashpd::desktop::{
    Session,
    remote_desktop::{DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions},
};
use evdev::{
    AttributeSetRef, EventType, InputEvent, KeyCode, SynchronizationCode, raw_stream::RawDevice,
};
use gstreamer::glib;
use nix::{
    errno::Errno,
    fcntl::{FcntlArg, OFlag, fcntl},
    poll::{PollFd, PollFlags, PollTimeout, poll},
};
use std::{
    collections::BTreeSet,
    future::Future,
    io,
    os::fd::{AsFd, AsRawFd},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use waykvmviewer::{
    device::{Device, Subsystem, UsbId},
    discovery::discover,
    hardware::{
        Ch9329HidTransport,
        ch9329_session::DEFAULT_TRANSACTION_TIMEOUT,
        hid_connection::HidConnection,
        hid_transport::{HidTransport, KeyboardReport},
    },
    hid_key::HidKey,
};

const MAX_BATCH_EVENTS: usize = 256;
const WORKER_POLL_INTERVAL: Duration = Duration::from_millis(50);
const QUIET_WINDOW: Duration = Duration::from_millis(100);
const KEY_HOLD: Duration = Duration::from_millis(20);
const TRANSITION_TIMEOUT: Duration = Duration::from_secs(1);
const FOCUS_TIMEOUT: Duration = Duration::from_secs(60);
const PORTAL_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidBackend {
    Direct,
    Portal,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HidOptions {
    pub backend: HidBackend,
    pub host: Option<PathBuf>,
    pub targets: Vec<PathBuf>,
    pub trials: usize,
}

pub fn run(options: HidOptions) -> io::Result<()> {
    let mut target = TargetStream::start(&options.targets)?;
    let mut sender = match options.backend {
        HidBackend::Direct => Sender::Direct(DirectSender::open(options.host.as_deref())?),
        HidBackend::Portal => Sender::Portal(PortalSender::open()?),
    };

    match options.backend {
        HidBackend::Direct => {
            sender.reset()?;
            target.drain_until_quiet(QUIET_WINDOW, TRANSITION_TIMEOUT)?;
        }
        HidBackend::Portal => {
            eprintln!(
                "Portal ready. Focus the KVM client window and press Space to start (60-second timeout)..."
            );
            target.wait_key_tap(KeyCode::KEY_SPACE, FOCUS_TIMEOUT)?;
            target.drain_until_quiet(QUIET_WINDOW, TRANSITION_TIMEOUT)?;
            eprintln!("Starting {} trials...", options.trials);
        }
    }

    let mut attempted = 0;
    let mut timeouts = 0;
    let mut samples = Vec::with_capacity(options.trials);

    let outcome = (|| -> io::Result<&'static str> {
        for attempt in 0..options.trials {
            target.wait_quiet(jitter_delay(attempt))?;

            let press_sent_at = Instant::now();
            sender.set_key_a(true)?;
            let Some(press_latency) = target.wait_key(press_sent_at, 1)? else {
                attempted += 1;
                timeouts += 1;
                sender.reset()?;
                if options.backend == HidBackend::Portal {
                    println!(
                        "trial={attempted} timeout phase=press; stopping so portal keys are not sent to an unfocused window"
                    );
                    return Ok("press_timeout");
                }
                println!("trial={attempted} timeout phase=press");
                target.drain_until_quiet(QUIET_WINDOW, TRANSITION_TIMEOUT)?;
                continue;
            };

            target.wait_quiet(KEY_HOLD)?;

            let release_sent_at = Instant::now();
            sender.set_key_a(false)?;
            let Some(release_latency) = target.wait_key(release_sent_at, 0)? else {
                attempted += 1;
                timeouts += 1;
                println!(
                    "trial={attempted} timeout phase=release; stopping because target did not confirm key release"
                );
                return Ok("release_timeout");
            };

            attempted += 1;
            samples.push(press_latency);
            println!(
                "trial={attempted} latency_ms={:.3} release_ms={:.3}",
                press_latency.as_secs_f64() * 1000.0,
                release_latency.as_secs_f64() * 1000.0
            );
        }
        Ok("complete")
    })();

    match outcome {
        Ok(status) => {
            print_summary(status, options.trials, attempted, timeouts, &samples);
            Ok(())
        }
        Err(error) => {
            print_summary("interrupted", options.trials, attempted, timeouts, &samples);
            Err(error)
        }
    }
}

enum Sender {
    Direct(DirectSender),
    Portal(PortalSender),
}

impl Sender {
    fn set_key_a(&mut self, pressed: bool) -> io::Result<()> {
        match self {
            Self::Direct(sender) => sender.set_key_a(pressed),
            Self::Portal(sender) => sender.set_key_a(pressed),
        }
    }

    fn reset(&mut self) -> io::Result<()> {
        match self {
            Self::Direct(sender) => sender.set_key_a(false),
            Self::Portal(sender) => sender.reset(),
        }
    }
}

struct DirectSender {
    transport: Ch9329HidTransport,
    key_down: bool,
}

impl DirectSender {
    fn open(explicit_host: Option<&Path>) -> io::Result<Self> {
        let device = match explicit_host {
            Some(path) => Device {
                subsystem: Subsystem::Tty,
                devnode: path.to_path_buf(),
                usb_id: UsbId {
                    vendor_id: 0,
                    product_id: 0,
                },
                usb_syspath: PathBuf::new(),
                usb_link_speed_kbps: None,
            },
            None => {
                let devices = discover()?;
                select_discovered_host(&devices)?
            }
        };
        let mut transport =
            Ch9329HidTransport::new(DEFAULT_TRANSACTION_TIMEOUT).map_err(io::Error::other)?;
        transport.open(&device).map_err(|error| {
            io::Error::other(format!(
                "Cannot open host {}: {error}",
                device.devnode.display()
            ))
        })?;
        eprintln!("Host: {} (direct CH9329)", device.devnode.display());
        Ok(Self {
            transport,
            key_down: false,
        })
    }

    fn set_key_a(&mut self, pressed: bool) -> io::Result<()> {
        if pressed {
            self.key_down = true;
        }
        let report = keyboard_report(pressed);
        self.transport
            .send_keyboard(&report)
            .map_err(|error| io::Error::other(error.to_string()))?;
        if !pressed {
            self.key_down = false;
        }
        Ok(())
    }
}

impl Drop for DirectSender {
    fn drop(&mut self) {
        if self.key_down {
            let _ = self.transport.send_keyboard(&keyboard_report(false));
        }
    }
}

fn keyboard_report(pressed: bool) -> KeyboardReport {
    KeyboardReport {
        modifiers: 0,
        keys: [pressed.then_some(HidKey::A), None, None, None, None, None],
    }
}

struct PortalSender {
    context: glib::MainContext,
    proxy: RemoteDesktop,
    session: Session<RemoteDesktop>,
    key_down: bool,
}

impl PortalSender {
    fn open() -> io::Result<Self> {
        let context = glib::MainContext::new();
        let proxy = block_with_timeout(
            &context,
            PORTAL_TIMEOUT,
            "Timed out connecting to RemoteDesktop portal",
            RemoteDesktop::new(),
        )?;
        let available = block_with_timeout(
            &context,
            PORTAL_TIMEOUT,
            "Timed out querying RemoteDesktop device types",
            proxy.available_device_types(),
        )?;
        if !available.contains(DeviceType::Keyboard) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "This desktop's RemoteDesktop portal does not support keyboard emulation",
            ));
        }
        let session = block_with_timeout(
            &context,
            PORTAL_TIMEOUT,
            "Timed out creating RemoteDesktop session",
            proxy.create_session(Default::default()),
        )?;
        eprintln!(
            "Approve RemoteDesktop keyboard access in the portal dialog (120-second timeout)..."
        );
        let setup = block_with_timeout(
            &context,
            PORTAL_TIMEOUT,
            "RemoteDesktop portal dialog did not complete within 120 seconds",
            async {
                proxy
                    .select_devices(
                        &session,
                        SelectDevicesOptions::default()
                            .set_devices(Some(DeviceType::Keyboard.into())),
                    )
                    .await?
                    .response()?;
                let selected = proxy
                    .start(&session, None, Default::default())
                    .await?
                    .response()?;
                Ok(selected.devices())
            },
        );
        match setup {
            Ok(devices) if devices.contains(DeviceType::Keyboard) => Ok(Self {
                context,
                proxy,
                session,
                key_down: false,
            }),
            Ok(_) => {
                close_portal_session(&context, &session);
                Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "RemoteDesktop session did not grant keyboard access",
                ))
            }
            Err(error) => {
                close_portal_session(&context, &session);
                Err(error)
            }
        }
    }

    fn set_key_a(&mut self, pressed: bool) -> io::Result<()> {
        if pressed {
            self.key_down = true;
        }
        let state = if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        block_with_timeout(
            &self.context,
            TRANSITION_TIMEOUT,
            "Timed out sending key event through RemoteDesktop portal",
            self.proxy.notify_keyboard_keycode(
                &self.session,
                i32::from(KeyCode::KEY_A.0),
                state,
                Default::default(),
            ),
        )?;
        if !pressed {
            self.key_down = false;
        }
        Ok(())
    }

    fn reset(&mut self) -> io::Result<()> {
        if self.key_down {
            self.set_key_a(false)?;
        }
        Ok(())
    }
}

impl Drop for PortalSender {
    fn drop(&mut self) {
        if self.key_down {
            let _ = self.set_key_a(false);
        }
        close_portal_session(&self.context, &self.session);
    }
}

fn block_with_timeout<T>(
    context: &glib::MainContext,
    timeout: Duration,
    timeout_message: &str,
    future: impl Future<Output = ashpd::Result<T>>,
) -> io::Result<T> {
    match context.block_on(glib::future_with_timeout(timeout, future)) {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(error)) => Err(io::Error::other(error.to_string())),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::TimedOut,
            timeout_message.to_owned(),
        )),
    }
}

fn close_portal_session(context: &glib::MainContext, session: &Session<RemoteDesktop>) {
    match context.block_on(glib::future_with_timeout(
        Duration::from_secs(2),
        session.close(),
    )) {
        Ok(Ok(())) => {}
        Ok(Err(error)) => log::debug!("RemoteDesktop session close: {error}"),
        Err(error) => log::warn!("Timed out closing RemoteDesktop session: {error}"),
    }
}

#[derive(Clone, Copy)]
struct TargetEvent {
    arrived_at: Instant,
    event: InputEvent,
}

struct TargetStream {
    events: Receiver<TargetEvent>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<io::Result<()>>>,
}

impl TargetStream {
    fn start(explicit_targets: &[PathBuf]) -> io::Result<Self> {
        let mut target = TargetHid::open(explicit_targets)?;
        eprintln!("Target: {}", target.describe_nodes());
        let (sender, events) = mpsc::sync_channel(MAX_BATCH_EVENTS);
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker = thread::Builder::new()
            .name("benchmark-hid-target".into())
            .spawn(move || {
                while !worker_stop.load(Ordering::Relaxed) {
                    let deadline = Instant::now() + WORKER_POLL_INTERVAL;
                    for observed in target.read_batch(deadline)? {
                        if sender.try_send(observed).is_err() {
                            return Err(io::Error::other(
                                "Target event queue overflowed; results are incomplete",
                            ));
                        }
                    }
                }
                Ok(())
            })?;
        Ok(Self {
            events,
            stop,
            worker: Some(worker),
        })
    }

    fn recv_until(&mut self, deadline: Instant) -> io::Result<Option<TargetEvent>> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        match self.events.recv_timeout(remaining) {
            Ok(event) => Ok(Some(event)),
            Err(RecvTimeoutError::Timeout) => Ok(None),
            Err(RecvTimeoutError::Disconnected) => {
                self.join()?;
                Err(io::Error::other("Target event reader stopped unexpectedly"))
            }
        }
    }

    fn drain_until_quiet(&mut self, quiet: Duration, max_wait: Duration) -> io::Result<()> {
        let deadline = Instant::now() + max_wait;
        loop {
            let now = Instant::now();
            if now >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "Target input did not become quiet before starting trial",
                ));
            }
            let quiet_deadline = (now + quiet).min(deadline);
            if self.recv_until(quiet_deadline)?.is_none() && Instant::now() < deadline {
                return Ok(());
            }
        }
    }

    fn wait_key_tap(&mut self, expected: KeyCode, timeout: Duration) -> io::Result<()> {
        let deadline = Instant::now() + timeout;
        let mut saw_press = false;
        while let Some(observed) = self.recv_until(deadline)? {
            match key_transition(observed.event) {
                Some((key, 1)) if key == expected => saw_press = true,
                Some((key, 0)) if key == expected && saw_press => return Ok(()),
                _ => {}
            }
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Timed out waiting for Space on target; ensure the KVM client window is focused and forwarding input",
        ))
    }

    fn wait_quiet(&mut self, duration: Duration) -> io::Result<()> {
        let deadline = Instant::now() + duration;
        while let Some(observed) = self.recv_until(deadline)? {
            if let Some(transition) = key_transition(observed.event) {
                return Err(io::Error::other(format!(
                    "Unexpected target key transition {transition:?} between stimuli"
                )));
            }
        }
        Ok(())
    }

    fn wait_key(&mut self, sent_at: Instant, expected_value: i32) -> io::Result<Option<Duration>> {
        let deadline = sent_at + TRANSITION_TIMEOUT;
        while let Some(observed) = self.recv_until(deadline)? {
            if observed.arrived_at < sent_at {
                continue;
            }
            let Some((key, value)) = key_transition(observed.event) else {
                continue;
            };
            if key == KeyCode::KEY_A && value == expected_value {
                return Ok(Some(observed.arrived_at.duration_since(sent_at)));
            }
            return Err(io::Error::other(format!(
                "Unexpected target key transition ({key:?}, {value}) while waiting for ({:?}, {expected_value})",
                KeyCode::KEY_A
            )));
        }
        Ok(None)
    }

    fn join(&mut self) -> io::Result<()> {
        match self.worker.take() {
            Some(worker) => worker
                .join()
                .map_err(|_| io::Error::other("Target event worker panicked"))?,
            None => Ok(()),
        }
    }
}

impl Drop for TargetStream {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Err(error) = self.join() {
            log::warn!("Target event shutdown failed: {error}");
        }
    }
}

struct TargetNode {
    path: PathBuf,
    device: RawDevice,
}

struct TargetHid {
    nodes: Vec<TargetNode>,
}

impl TargetHid {
    fn open(explicit_targets: &[PathBuf]) -> io::Result<Self> {
        let mut nodes = if explicit_targets.is_empty() {
            let devices = discover()?;
            let paths = select_discovered_event_nodes(&devices)?;
            let mut nodes = Vec::new();
            for path in paths {
                let device = open_device(&path)?;
                if is_keyboard_or_mouse(device.supported_keys()) {
                    nodes.push(TargetNode { path, device });
                } else {
                    log::debug!("Skipping non-keyboard/mouse target node {}", path.display());
                }
            }
            if nodes.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    "Discovered KVM-Go TARGET has no keyboard or mouse event nodes",
                ));
            }
            nodes
        } else {
            let mut seen = BTreeSet::new();
            let mut nodes = Vec::with_capacity(explicit_targets.len());
            for path in explicit_targets {
                if seen.insert(path.clone()) {
                    let device = open_device(path)?;
                    nodes.push(TargetNode {
                        path: path.clone(),
                        device,
                    });
                }
            }
            nodes
        };

        for node in &mut nodes {
            set_nonblocking(&node.device, &node.path)?;
            node.device.grab().map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!(
                        "Cannot grab {}: {error}; check permissions and close other grabbing clients",
                        node.path.display()
                    ),
                )
            })?;
        }
        Ok(Self { nodes })
    }

    fn describe_nodes(&self) -> String {
        self.nodes
            .iter()
            .map(|node| match node.device.name() {
                Some(name) => format!("{} ({name:?})", node.path.display()),
                None => node.path.display().to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn read_batch(&mut self, deadline: Instant) -> io::Result<Vec<TargetEvent>> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(Vec::new());
            }
            let timeout = PollTimeout::try_from(remaining.max(Duration::from_millis(1)))
                .unwrap_or(PollTimeout::MAX);

            let (arrived_at, ready) = {
                let mut descriptors: Vec<_> = self
                    .nodes
                    .iter()
                    .map(|node| PollFd::new(node.device.as_fd(), PollFlags::POLLIN))
                    .collect();
                match poll(&mut descriptors, timeout) {
                    Ok(0) | Err(Errno::EINTR) => continue,
                    Err(error) => {
                        return Err(io::Error::other(format!(
                            "Poll target event nodes: {error}"
                        )));
                    }
                    Ok(_) => {}
                }
                // Stamp arrival immediately on poll wakeup before reading or decoding.
                let arrived_at = Instant::now();
                let mut ready = Vec::new();
                for (index, descriptor) in descriptors.iter().enumerate() {
                    let flags = descriptor.revents().ok_or_else(|| {
                        io::Error::other(format!(
                            "Invalid poll flags for {}",
                            self.nodes[index].path.display()
                        ))
                    })?;
                    if flags
                        .intersects(PollFlags::POLLHUP | PollFlags::POLLERR | PollFlags::POLLNVAL)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!(
                                "Target {} disconnected ({flags:?})",
                                self.nodes[index].path.display()
                            ),
                        ));
                    }
                    if flags.contains(PollFlags::POLLIN) {
                        ready.push(index);
                    }
                }
                (arrived_at, ready)
            };

            let mut batch = Vec::new();
            for index in ready {
                let node = &mut self.nodes[index];
                match node.device.fetch_events() {
                    Ok(events) => append_events(&mut batch, arrived_at, &node.path, events)?,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                        ) => {}
                    Err(error) => {
                        return Err(io::Error::new(
                            error.kind(),
                            format!("Read {}: {error}", node.path.display()),
                        ));
                    }
                }
            }
            if !batch.is_empty() {
                return Ok(batch);
            }
        }
    }
}

fn open_device(path: &Path) -> io::Result<RawDevice> {
    RawDevice::open(path).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Cannot open {}: {error}", path.display()),
        )
    })
}

fn set_nonblocking(device: &RawDevice, path: &Path) -> io::Result<()> {
    let fd = device.as_raw_fd();
    let flags = fcntl(fd, FcntlArg::F_GETFL).map_err(|error| {
        io::Error::other(format!("Read fd flags for {}: {error}", path.display()))
    })?;
    fcntl(
        fd,
        FcntlArg::F_SETFL(OFlag::from_bits_retain(flags) | OFlag::O_NONBLOCK),
    )
    .map_err(|error| io::Error::other(format!("Set O_NONBLOCK on {}: {error}", path.display())))?;
    Ok(())
}

fn append_events(
    batch: &mut Vec<TargetEvent>,
    arrived_at: Instant,
    path: &Path,
    events: impl Iterator<Item = InputEvent>,
) -> io::Result<()> {
    let mut saw_any = false;
    for event in events {
        saw_any = true;
        if event.event_type() == EventType::SYNCHRONIZATION
            && event.code() == SynchronizationCode::SYN_DROPPED.0
        {
            return Err(io::Error::other(format!(
                "Target {} dropped kernel events (SYN_DROPPED)",
                path.display()
            )));
        }
        if batch.len() >= MAX_BATCH_EVENTS {
            return Err(io::Error::other(format!(
                "Target event batch exceeded {MAX_BATCH_EVENTS} events"
            )));
        }
        log::debug!("Observed {} {:?}", path.display(), event);
        batch.push(TargetEvent { arrived_at, event });
    }
    if !saw_any {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            format!("EOF while reading {}", path.display()),
        ));
    }
    Ok(())
}

fn key_transition(event: InputEvent) -> Option<(KeyCode, i32)> {
    if event.event_type() == EventType::KEY && event.value() != 2 {
        Some((KeyCode(event.code()), event.value()))
    } else {
        None
    }
}

fn select_discovered_host(devices: &[Device]) -> io::Result<Device> {
    let candidates = Ch9329HidTransport::find(devices);
    match candidates.as_slice() {
        [] => Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No KVM-Go HOST serial device found; connect HOST USB or pass --host /dev/tty...",
        )),
        [device] => Ok((*device).clone()),
        many => {
            let paths: Vec<_> = many.iter().map(|device| &device.devnode).collect();
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Multiple KVM-Go HOST serial devices found ({paths:?}); pass --host explicitly"
                ),
            ))
        }
    }
}

fn select_discovered_event_nodes(devices: &[Device]) -> io::Result<Vec<PathBuf>> {
    let mut syspaths = BTreeSet::new();
    let mut paths = BTreeSet::new();
    for endpoint in Ch9329HidTransport::find_target_inputs(devices) {
        syspaths.insert(endpoint.usb_syspath.as_path());
        if is_event_node(&endpoint.devnode) {
            paths.insert(endpoint.devnode.clone());
        }
    }
    if syspaths.len() > 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Multiple KVM-Go TARGET USB devices found ({syspaths:?}); pass --target explicitly"
            ),
        ));
    }
    if paths.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No KVM-Go TARGET event nodes found; connect TARGET USB or pass --target /dev/input/eventX",
        ));
    }
    Ok(paths.into_iter().collect())
}

fn is_event_node(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix("event"))
        .is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        })
}

fn is_keyboard_or_mouse(keys: Option<&AttributeSetRef<KeyCode>>) -> bool {
    keys.is_some_and(|keys| keys.contains(KeyCode::KEY_A) || keys.contains(KeyCode::BTN_LEFT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use evdev::AttributeSet;

    fn endpoint(
        subsystem: Subsystem,
        devnode: &str,
        vendor_id: u16,
        product_id: u16,
        usb_syspath: &str,
    ) -> Device {
        Device {
            subsystem,
            devnode: devnode.into(),
            usb_id: UsbId {
                vendor_id,
                product_id,
            },
            usb_syspath: usb_syspath.into(),
            usb_link_speed_kbps: None,
        }
    }

    #[test]
    fn discovered_selection_validates_host_and_target_candidates() {
        assert_eq!(
            select_discovered_host(&[]).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let host0 = endpoint(Subsystem::Tty, "/dev/ttyACM0", 0x1a86, 0xfe0c, "/sys/1-1");
        let host1 = endpoint(Subsystem::Tty, "/dev/ttyACM1", 0x1a86, 0xfe0c, "/sys/1-2");
        assert_eq!(
            select_discovered_host(std::slice::from_ref(&host0)).unwrap(),
            host0
        );
        assert_eq!(
            select_discovered_host(&[host0, host1]).unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        assert_eq!(
            select_discovered_event_nodes(&[]).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        let targets = [
            endpoint(
                Subsystem::Input,
                "/dev/input/mouse0",
                0x1a86,
                0xfe00,
                "/sys/2-1",
            ),
            endpoint(
                Subsystem::Input,
                "/dev/input/event12",
                0x1a86,
                0xfe00,
                "/sys/2-1",
            ),
            endpoint(
                Subsystem::Input,
                "/dev/input/event3",
                0x1a86,
                0xfe00,
                "/sys/2-1",
            ),
        ];
        assert_eq!(
            select_discovered_event_nodes(&targets).unwrap(),
            vec![
                PathBuf::from("/dev/input/event12"),
                PathBuf::from("/dev/input/event3"),
            ]
        );
        let ambiguous = [
            endpoint(
                Subsystem::Input,
                "/dev/input/event3",
                0x1a86,
                0xfe00,
                "/sys/2-1",
            ),
            endpoint(
                Subsystem::Input,
                "/dev/input/event4",
                0x1a86,
                0xfe00,
                "/sys/2-2",
            ),
        ];
        assert_eq!(
            select_discovered_event_nodes(&ambiguous)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn filters_key_transitions_capabilities_and_batch_errors() {
        assert_eq!(
            key_transition(InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 1)),
            Some((KeyCode::KEY_A, 1))
        );
        assert_eq!(
            key_transition(InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 2)),
            None
        );
        assert_eq!(
            key_transition(InputEvent::new(EventType::MISC.0, 4, 0x70004)),
            None
        );

        let mut keys = AttributeSet::<KeyCode>::new();
        assert!(!is_keyboard_or_mouse(None));
        assert!(!is_keyboard_or_mouse(Some(&keys)));
        keys.insert(KeyCode::KEY_A);
        assert!(is_keyboard_or_mouse(Some(&keys)));

        let now = Instant::now();
        let path = Path::new("/dev/input/event0");
        let mut batch = Vec::new();
        assert_eq!(
            append_events(&mut batch, now, path, std::iter::empty())
                .unwrap_err()
                .kind(),
            io::ErrorKind::UnexpectedEof
        );

        let dropped = [InputEvent::new(
            EventType::SYNCHRONIZATION.0,
            SynchronizationCode::SYN_DROPPED.0,
            0,
        )];
        assert!(append_events(&mut batch, now, path, dropped.into_iter()).is_err());

        let normal =
            (0..=MAX_BATCH_EVENTS).map(|_| InputEvent::new(EventType::KEY.0, KeyCode::KEY_A.0, 1));
        let mut overflow_batch = Vec::new();
        assert!(append_events(&mut overflow_batch, now, path, normal).is_err());
    }

    #[test]
    fn waits_for_focus_key_tap_and_handles_portal_timeouts() {
        let (sender, events) = mpsc::sync_channel(16);
        let mut stream = TargetStream {
            events,
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
        };
        let now = Instant::now();
        for (key, value) in [
            (KeyCode::KEY_SPACE, 0),
            (KeyCode::BTN_LEFT, 1),
            (KeyCode::BTN_LEFT, 0),
            (KeyCode::KEY_SPACE, 1),
            (KeyCode::KEY_SPACE, 0),
        ] {
            sender
                .send(TargetEvent {
                    arrived_at: now,
                    event: InputEvent::new(EventType::KEY.0, key.0, value),
                })
                .unwrap();
        }
        stream
            .wait_key_tap(KeyCode::KEY_SPACE, Duration::from_secs(1))
            .unwrap();
        assert_eq!(
            stream
                .wait_key_tap(KeyCode::KEY_SPACE, Duration::from_millis(5))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );

        let context = glib::MainContext::new();
        assert_eq!(
            block_with_timeout(&context, Duration::from_secs(1), "timeout", async {
                Ok(42)
            })
            .unwrap(),
            42
        );
        assert_eq!(
            block_with_timeout(
                &context,
                Duration::from_millis(5),
                "timed out",
                std::future::pending::<ashpd::Result<()>>(),
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::TimedOut
        );
    }
}
