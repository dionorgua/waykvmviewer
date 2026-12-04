//! PipeWire audio-source discovery, matching, and inventory management.
//!
//! Supports a one-shot inventory, startup resolution, and an event-driven
//! source manager. Playback lives in the `playback` module; runtime
//! reconciliation is owned by application control.

mod playback;

pub use playback::{
    AudioPlayback, AudioPlaybackCompletion, AudioPlaybackState, AudioPlaybackStatus,
};

use crate::device::UsbId;
use crossbeam_channel::{Receiver, Sender, bounded, select};
use pipewire::{self as pw, types::ObjectType};
use pw::spa::utils::dict::DictRef;
use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet},
    fmt, io,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// One PipeWire `Audio/Source` node and the device it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSource {
    pub node_name: String,
    pub description: Option<String>,
    pub channels: Option<u32>,
    pub is_monitor: bool,
    pub is_virtual: bool,
    pub device: Option<AudioDevice>,
}

impl AudioSource {
    /// Selector printed by `--audio list` and accepted as `--audio node:<name>`.
    pub fn selector(&self) -> String {
        format!("node:{}", self.node_name)
    }

    pub fn usb_id(&self) -> Option<UsbId> {
        self.device.as_ref()?.usb_id()
    }
}

/// Stable identity used to resolve an audio source again after reconnects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioMatcher {
    /// USB device identity. The current node name is refreshed separately.
    Usb(UsbId),
    /// Exact PipeWire source node name.
    Node(String),
}

impl AudioMatcher {
    pub fn matches(&self, source: &AudioSource) -> bool {
        match self {
            // Monitor/virtual nodes belong to the same USB device but are not
            // capture endpoints. They stay explicit-only via `node:`.
            Self::Usb(id) => {
                !source.is_monitor && !source.is_virtual && source.usb_id() == Some(*id)
            }
            Self::Node(name) => source.node_name == *name,
        }
    }

    pub fn find<'a>(&self, sources: &'a [AudioSource]) -> Vec<&'a AudioSource> {
        sources
            .iter()
            .filter(|source| self.matches(source))
            .collect()
    }
}

impl fmt::Display for AudioMatcher {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usb(id) => write!(formatter, "0x{:04x}:0x{:04x}", id.vendor_id, id.product_id),
            Self::Node(name) => write!(formatter, "node:{name}"),
        }
    }
}

/// A matched source together with the stable matcher that produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAudio {
    pub matcher: AudioMatcher,
    pub source: AudioSource,
}

/// Properties of the PipeWire device owning an audio source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDevice {
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
    pub serial: Option<String>,
    pub bus: Option<String>,
    pub bus_path: Option<String>,
}

impl AudioDevice {
    fn from_properties(props: &DictRef) -> Self {
        Self {
            vendor_id: property(props, "device.vendor.id").map(str::to_owned),
            product_id: property(props, "device.product.id").map(str::to_owned),
            serial: property(props, "device.serial").map(str::to_owned),
            bus: property(props, "device.bus").map(str::to_owned),
            bus_path: property(props, "device.bus-path").map(str::to_owned),
        }
    }

    pub fn usb_id(&self) -> Option<UsbId> {
        if !self
            .bus
            .as_deref()
            .is_some_and(|bus| bus.eq_ignore_ascii_case("usb"))
        {
            return None;
        }
        Some(UsbId {
            vendor_id: parse_usb_id(self.vendor_id.as_deref()?)?,
            product_id: parse_usb_id(self.product_id.as_deref()?)?,
        })
    }
}

fn parse_usb_id(value: &str) -> Option<u16> {
    let value = value.trim();
    let value = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    u16::from_str_radix(value, 16).ok()
}

#[derive(Debug, Default)]
struct Inventory {
    nodes: HashMap<u32, SourceRecord>,
    devices: HashMap<u32, AudioDevice>,
    device_versions: HashMap<u32, u32>,
}

#[derive(Debug)]
struct SourceRecord {
    node_name: String,
    description: Option<String>,
    channels: Option<u32>,
    device_id: Option<u32>,
    is_monitor: bool,
    is_virtual: bool,
}

/// Query all PipeWire audio sources once and exit.
pub fn list_sources() -> io::Result<String> {
    let sources = discover_sources()?;
    Ok(format_sources(&sources))
}

/// A coalesced snapshot of the current audio inventory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioSourceSnapshot {
    pub generation: u64,
    /// Bumped by the registry watcher after each successful connection.
    pub connection_generation: u64,
    pub sources: Vec<AudioSource>,
}

/// One wakeup slot shared by a worker and the control loop.
type WakeupCallback = Arc<dyn Fn() + Send + Sync>;
type WakeupSlot = Arc<Mutex<Option<WakeupCallback>>>;

#[derive(Clone, Default)]
pub(super) struct Wakeup {
    callback: WakeupSlot,
}

impl Wakeup {
    pub(super) fn new() -> Self {
        Self::default()
    }

    /// Install a callback and invoke it once, outside the lock.
    pub(super) fn set(&self, callback: impl Fn() + Send + Sync + 'static) {
        let callback: WakeupCallback = Arc::new(callback);
        *self
            .callback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&callback));
        callback();
    }

    /// Wake the control loop without holding the callback lock.
    pub(super) fn wake(&self) {
        let callback = self
            .callback
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(callback) = callback {
            callback();
        }
    }
}

/// Long-lived audio inventory owner. The worker publishes a fresh snapshot on
/// registry updates; the UI can inspect `current()` and wait for `updates`.
pub struct AudioSourceManager {
    shared: Arc<Mutex<AudioSourceSnapshot>>,
    generation: Arc<AtomicU64>,
    updates: Receiver<()>,
    wakeup: Wakeup,
    shutdown: Sender<()>,
    watcher_stopping: Arc<AtomicBool>,
    watcher_shutdown: pw::channel::Sender<()>,
    owner: Option<JoinHandle<()>>,
    watcher: Option<JoinHandle<()>>,
}

impl AudioSourceManager {
    pub fn spawn() -> io::Result<Self> {
        let shared = Arc::new(Mutex::new(AudioSourceSnapshot::default()));
        let (events, event_rx) = bounded(1);
        let (ready, ready_rx) = bounded(1);
        let (watcher_shutdown, watcher_shutdown_rx) = pw::channel::channel::<()>();
        let watcher_stopping = Arc::new(AtomicBool::new(false));
        let connection_generation = Arc::new(AtomicU64::new(0));
        let watcher = spawn_registry_watcher(
            events,
            ready,
            watcher_shutdown_rx,
            Arc::clone(&watcher_stopping),
            Arc::clone(&connection_generation),
        )?;
        if ready_rx.recv().is_err() {
            let _ = watcher_shutdown.send(());
            let _ = watcher.join();
            return Err(io::Error::other("PipeWire audio inventory watcher failed"));
        }

        let (updates, update_rx) = bounded(1);
        let wakeup = Wakeup::new();
        let owner_wakeup = wakeup.clone();
        let generation = Arc::new(AtomicU64::new(0));
        let owner_generation = Arc::clone(&generation);
        let owner_connection_generation = Arc::clone(&connection_generation);
        let (shutdown, shutdown_rx) = bounded(1);
        let owner_shared = Arc::clone(&shared);
        let owner = match thread::Builder::new()
            .name("audio-source-manager".into())
            .spawn(move || {
                run_manager(
                    owner_shared,
                    owner_wakeup,
                    owner_generation,
                    owner_connection_generation,
                    event_rx,
                    updates,
                    shutdown_rx,
                )
            }) {
            Ok(owner) => owner,
            Err(error) => {
                let _ = watcher_shutdown.send(());
                let _ = watcher.join();
                return Err(error);
            }
        };

        Ok(Self {
            shared,
            generation,
            updates: update_rx,
            wakeup,
            shutdown,
            watcher_stopping,
            watcher_shutdown,
            owner: Some(owner),
            watcher: Some(watcher),
        })
    }

    pub fn current(&self) -> AudioSourceSnapshot {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Latest published generation. This is a publication signal, so callers
    /// do not take the snapshot lock just to compare it.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Wait for the next published snapshot. This is event-driven, not polling.
    pub fn wait_for_update(&self) -> Option<AudioSourceSnapshot> {
        self.updates.recv().ok()?;
        Some(self.current())
    }

    pub fn set_wakeup_callback(&self, wakeup: impl Fn() + Send + Sync + 'static) {
        self.wakeup.set(wakeup);
    }

    pub fn request_shutdown(&self) {
        self.watcher_stopping.store(true, Ordering::Release);
        let _ = self.shutdown.try_send(());
        let _ = self.watcher_shutdown.send(());
    }
}

impl Drop for AudioSourceManager {
    fn drop(&mut self) {
        self.request_shutdown();
        if let Some(owner) = self.owner.take()
            && owner.join().is_err()
        {
            log::error!("PipeWire audio inventory worker panicked");
        }
        if let Some(watcher) = self.watcher.take()
            && watcher.join().is_err()
        {
            log::error!("PipeWire audio inventory watcher panicked");
        }
    }
}

fn run_manager(
    shared: Arc<Mutex<AudioSourceSnapshot>>,
    wakeup: Wakeup,
    generation: Arc<AtomicU64>,
    connection_generation: Arc<AtomicU64>,
    events: Receiver<()>,
    updates: Sender<()>,
    shutdown: Receiver<()>,
) {
    publish_snapshot(
        &shared,
        &wakeup,
        &generation,
        &connection_generation,
        &updates,
    );
    loop {
        select! {
            recv(shutdown) -> _ => break,
            recv(events) -> event => {
                if event.is_err() {
                    break;
                }
                // Let a device-add burst settle before taking one fresh snapshot.
                while events.recv_timeout(Duration::from_millis(100)).is_ok() {}
                publish_snapshot(
                    &shared,
                    &wakeup,
                    &generation,
                    &connection_generation,
                    &updates,
                );
            }
        }
    }
}

fn publish_snapshot(
    shared: &Arc<Mutex<AudioSourceSnapshot>>,
    wakeup: &Wakeup,
    generation: &AtomicU64,
    connection_generation: &AtomicU64,
    updates: &Sender<()>,
) {
    let result = discover_sources();
    let connection = connection_generation.load(Ordering::Acquire);
    let mut state = shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let first = state.generation == 0;
    let reconnected = connection != state.connection_generation;
    let publish = match result {
        Ok(sources) => {
            if first || reconnected || sources != state.sources {
                state.sources = sources;
                state.connection_generation = connection;
                true
            } else {
                false
            }
        }
        Err(error) => {
            log::warn!("Audio inventory refresh failed: {error}");
            // Release startup even if the very first discovery failed. A
            // completed reconnection still has to reset playback recovery even
            // if this one-shot query failed; the next source event refreshes
            // the actual inventory.
            if reconnected {
                state.connection_generation = connection;
                true
            } else {
                first
            }
        }
    };
    if !publish {
        return;
    }
    let next = state.generation.wrapping_add(1);
    state.generation = next;
    drop(state);
    generation.store(next, Ordering::Release);
    let _ = updates.try_send(());
    wakeup.wake();
}

fn spawn_registry_watcher(
    wake: Sender<()>,
    ready: Sender<()>,
    shutdown: pw::channel::Receiver<()>,
    stopping: Arc<AtomicBool>,
    connection_generation: Arc<AtomicU64>,
) -> io::Result<JoinHandle<()>> {
    thread::Builder::new()
        .name("audio-source-watch".into())
        .spawn(move || {
            if let Err(error) =
                run_registry_watcher(wake, ready, shutdown, stopping, connection_generation)
            {
                log::error!("PipeWire audio inventory watcher stopped: {error}");
            }
        })
        .map_err(io::Error::other)
}

fn run_registry_watcher(
    wake: Sender<()>,
    ready: Sender<()>,
    shutdown: pw::channel::Receiver<()>,
    stopping: Arc<AtomicBool>,
    connection_generation: Arc<AtomicU64>,
) -> io::Result<()> {
    pw::init();
    let main_loop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|error| io::Error::other(format!("PipeWire main loop: {error}")))?;
    let stopping_for_shutdown = Arc::clone(&stopping);
    let main_loop_for_shutdown = main_loop.clone();
    let _shutdown_attached = shutdown.attach(main_loop.loop_(), move |_| {
        stopping_for_shutdown.store(true, Ordering::Release);
        main_loop_for_shutdown.quit();
    });

    let mut ready_sent = false;
    let mut backoff = RECONNECT_MIN;
    loop {
        if stopping.load(Ordering::Acquire) {
            return Ok(());
        }
        match run_watcher_session(
            &main_loop,
            wake.clone(),
            &ready,
            &stopping,
            &connection_generation,
            &mut ready_sent,
        ) {
            Ok(()) => return Ok(()),
            Err(error) => {
                if !ready_sent {
                    // Startup is still waiting for the first inventory; fail
                    // rather than block it.
                    return Err(error);
                }
                log::warn!("PipeWire audio inventory disconnected: {error}");
                // A fresh one-shot discovery may already succeed on a new
                // connection even before the watcher is re-established.
                let _ = wake.try_send(());
                if !sleep_while(&stopping, backoff) {
                    return Ok(());
                }
                backoff = (backoff * 2).min(RECONNECT_MAX);
            }
        }
    }
}

fn run_watcher_session(
    main_loop: &pw::main_loop::MainLoopRc,
    wake: Sender<()>,
    ready: &Sender<()>,
    stopping: &AtomicBool,
    connection_generation: &AtomicU64,
    ready_sent: &mut bool,
) -> io::Result<()> {
    let context = pw::context::ContextRc::new(main_loop, None)
        .map_err(|error| io::Error::other(format!("PipeWire context: {error}")))?;
    let core = context
        .connect_rc(None)
        .map_err(|error| io::Error::other(format!("PipeWire connect: {error}")))?;
    let registry = core
        .get_registry_rc()
        .map_err(|error| io::Error::other(format!("PipeWire registry: {error}")))?;

    let relevant = Rc::new(RefCell::new(HashSet::new()));
    let primed = Rc::new(Cell::new(false));
    let relevant_for_global = Rc::clone(&relevant);
    let relevant_for_remove = Rc::clone(&relevant);
    let primed_for_global = Rc::clone(&primed);
    let primed_for_remove = Rc::clone(&primed);
    let wake_for_global = wake.clone();
    let wake_for_remove = wake.clone();
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            let relevant = match global.type_ {
                ObjectType::Node => global
                    .props
                    .and_then(|props| property(props, "media.class"))
                    .is_some_and(|class| class.starts_with("Audio/Source")),
                // Audio devices are not distinguishable from their global
                // properties alone; a full re-query resolves them.
                ObjectType::Device => true,
                _ => false,
            };
            if relevant {
                relevant_for_global.borrow_mut().insert(global.id);
                if primed_for_global.get() {
                    let _ = wake_for_global.try_send(());
                }
            }
        })
        .global_remove(move |id| {
            if relevant_for_remove.borrow_mut().remove(&id) && primed_for_remove.get() {
                let _ = wake_for_remove.try_send(());
            }
        })
        .register();

    sync_once(&core, main_loop, stopping)?;
    if stopping.load(Ordering::Acquire) {
        return Ok(());
    }
    primed.set(true);
    connection_generation.fetch_add(1, Ordering::Release);
    if *ready_sent {
        // The manager's first snapshot may predate this reconnection.
        let _ = wake.try_send(());
    } else {
        let _ = ready.try_send(());
        *ready_sent = true;
    }

    // The persistent phase needs its own disconnect handler.
    let error = Rc::new(RefCell::new(None::<String>));
    let _error_listener = listen_for_errors(&core, main_loop, Rc::clone(&error));

    main_loop.run();
    if stopping.load(Ordering::Acquire) {
        return Ok(());
    }
    if let Some(error) = error.borrow_mut().take() {
        return Err(io::Error::other(error));
    }
    Err(io::Error::other(
        "PipeWire registry watcher loop ended unexpectedly",
    ))
}

fn sleep_while(stopping: &AtomicBool, duration: Duration) -> bool {
    let deadline = Instant::now() + duration;
    while !stopping.load(Ordering::Acquire) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        thread::sleep(remaining.min(Duration::from_millis(100)));
    }
    false
}

fn listen_for_errors(
    core: &pw::core::Core,
    main_loop: &pw::main_loop::MainLoopRc,
    error: Rc<RefCell<Option<String>>>,
) -> pw::core::Listener {
    let main_loop = main_loop.clone();
    core.add_listener_local()
        .error(move |id, _sequence, result, message| {
            *error.borrow_mut() = Some(format!("PipeWire error {result} (object {id}): {message}"));
            main_loop.quit();
        })
        .register()
}

/// Upper bound for one PipeWire registry/device sync.
const PIPEWIRE_TIMEOUT: Duration = Duration::from_secs(2);
const RECONNECT_MIN: Duration = Duration::from_secs(1);
const RECONNECT_MAX: Duration = Duration::from_secs(5);

/// Run one `core.sync(0)` roundtrip on `main_loop`, bounded in time and
/// aborted on a core error or requested shutdown.
fn sync_once(
    core: &pw::core::Core,
    main_loop: &pw::main_loop::MainLoopRc,
    stopping: &AtomicBool,
) -> io::Result<()> {
    let done = Rc::new(Cell::new(false));
    let pending = Rc::new(Cell::new(None));
    let error = Rc::new(RefCell::new(None::<String>));
    let timed_out = Rc::new(Cell::new(false));

    let done_for_core = Rc::clone(&done);
    let pending_for_core = Rc::clone(&pending);
    let loop_for_done = main_loop.clone();
    let _done_listener = core
        .add_listener_local()
        .done(move |id, sequence| {
            if id == pw::core::PW_ID_CORE && pending_for_core.get() == Some(sequence) {
                done_for_core.set(true);
                loop_for_done.quit();
            }
        })
        .register();

    let _error_listener = listen_for_errors(core, main_loop, Rc::clone(&error));

    let timed_out_for_timer = Rc::clone(&timed_out);
    let loop_for_timer = main_loop.clone();
    let timer = main_loop.loop_().add_timer(move |_| {
        timed_out_for_timer.set(true);
        loop_for_timer.quit();
    });
    timer
        .update_timer(Some(PIPEWIRE_TIMEOUT), None)
        .into_result()
        .map_err(|error| io::Error::other(format!("PipeWire timer: {error}")))?;

    pending.set(Some(core.sync(0).map_err(|error| {
        io::Error::other(format!("PipeWire sync: {error}"))
    })?));
    while !done.get()
        && !timed_out.get()
        && error.borrow().is_none()
        && !stopping.load(Ordering::Acquire)
    {
        main_loop.run();
    }
    let _ = timer.update_timer(None, None);

    if stopping.load(Ordering::Acquire) {
        return Ok(());
    }
    if let Some(error) = error.borrow_mut().take() {
        return Err(io::Error::other(error));
    }
    if done.get() {
        return Ok(());
    }
    if timed_out.get() {
        return Err(io::Error::other(format!(
            "PipeWire did not respond within {PIPEWIRE_TIMEOUT:?}"
        )));
    }
    Err(io::Error::other("PipeWire sync ended unexpectedly"))
}

/// Enumerate all current `Audio/Source` nodes and their device properties.
///
/// This performs one registry sync and does not install a persistent listener.
pub fn discover_sources() -> io::Result<Vec<AudioSource>> {
    pw::init();

    let main_loop = pw::main_loop::MainLoopRc::new(None)
        .map_err(|error| io::Error::other(format!("PipeWire main loop: {error}")))?;
    let context = pw::context::ContextRc::new(&main_loop, None)
        .map_err(|error| io::Error::other(format!("PipeWire context: {error}")))?;
    let core = context
        .connect_rc(None)
        .map_err(|error| io::Error::other(format!("PipeWire connect: {error}")))?;
    let registry = core
        .get_registry_rc()
        .map_err(|error| io::Error::other(format!("PipeWire registry: {error}")))?;

    let inventory = Rc::new(RefCell::new(Inventory::default()));
    let stopping = AtomicBool::new(false);

    let inventory_for_global = Rc::clone(&inventory);
    let inventory_for_remove = Rc::clone(&inventory);
    let _registry_listener = registry
        .add_listener_local()
        .global(move |global| {
            let Some(props) = global.props else {
                return;
            };
            let mut inventory = inventory_for_global.borrow_mut();
            match global.type_ {
                ObjectType::Node => {
                    let Some(media_class) = property(props, "media.class") else {
                        return;
                    };
                    if !media_class.starts_with("Audio/Source") {
                        return;
                    }
                    let Some(node_name) = property(props, "node.name") else {
                        return;
                    };
                    let description = property(props, "node.description")
                        .or_else(|| property(props, "node.nick"))
                        .map(str::to_owned);
                    let is_monitor = description
                        .as_deref()
                        .is_some_and(|text| text.starts_with("Monitor of "))
                        || node_name.starts_with("alsa_output.");
                    inventory.nodes.insert(
                        global.id,
                        SourceRecord {
                            node_name: node_name.to_owned(),
                            description,
                            channels: property(props, "audio.channels")
                                .and_then(|value| value.parse().ok()),
                            device_id: property(props, "device.id")
                                .and_then(|value| value.parse().ok()),
                            is_monitor,
                            is_virtual: media_class == "Audio/Source/Virtual",
                        },
                    );
                }
                ObjectType::Device => {
                    inventory.device_versions.insert(global.id, global.version);
                    inventory
                        .devices
                        .insert(global.id, AudioDevice::from_properties(props));
                }
                _ => {}
            }
        })
        .global_remove(move |id| {
            let mut inventory = inventory_for_remove.borrow_mut();
            inventory.nodes.remove(&id);
            inventory.devices.remove(&id);
            inventory.device_versions.remove(&id);
        })
        .register();

    sync_once(&core, &main_loop, &stopping)?;

    // Registry global properties for devices are only a small subset. Bind each
    // device and collect its full info properties in a second sync.
    let device_globals = inventory
        .borrow()
        .device_versions
        .iter()
        .map(|(&id, &version)| (id, version))
        .collect::<Vec<_>>();
    let mut device_proxies = Vec::new();
    for (id, version) in device_globals {
        let global = pw::registry::GlobalObject::<&DictRef> {
            id,
            permissions: pw::permissions::PermissionFlags::empty(),
            type_: ObjectType::Device,
            version,
            props: None,
        };
        let device = match registry.bind::<pw::device::Device, _>(&global) {
            Ok(device) => device,
            Err(error) => {
                log::debug!("Cannot bind PipeWire device {id}: {error}");
                continue;
            }
        };
        let inventory_for_info = Rc::clone(&inventory);
        let listener = device
            .add_listener_local()
            .info(move |info| {
                let Some(props) = info.props() else {
                    return;
                };
                let mut inventory = inventory_for_info.borrow_mut();
                inventory
                    .devices
                    .insert(info.id(), AudioDevice::from_properties(props));
            })
            .register();
        device_proxies.push((device, listener));
    }

    if !device_proxies.is_empty() {
        sync_once(&core, &main_loop, &stopping)?;
    }
    drop(device_proxies);

    let inventory = inventory.borrow();
    let mut sources = inventory
        .nodes
        .values()
        .map(|node| AudioSource {
            node_name: node.node_name.clone(),
            description: node.description.clone(),
            channels: node.channels,
            is_monitor: node.is_monitor,
            is_virtual: node.is_virtual,
            device: node
                .device_id
                .and_then(|id| inventory.devices.get(&id))
                .cloned(),
        })
        .collect::<Vec<_>>();
    sources.sort_by(|a, b| a.node_name.cmp(&b.node_name));
    Ok(sources)
}

fn property<'a>(props: &'a DictRef, key: &str) -> Option<&'a str> {
    props
        .iter()
        .find_map(|(name, value)| (name == key).then_some(value))
}

fn format_sources(sources: &[AudioSource]) -> String {
    let mut output = String::from("Audio sources (--audio):\n");
    if sources.is_empty() {
        output.push_str("  (none detected)\n");
        return output;
    }

    for source in sources {
        output.push_str("  ");
        output.push_str(&source.selector());
        output.push('\n');
        output.push_str("    ");
        output.push_str(source.description.as_deref().unwrap_or(&source.node_name));
        if let Some(channels) = source.channels {
            output.push_str(&format!(", {channels}ch"));
        }
        if source.is_monitor {
            output.push_str(" [monitor]");
        }
        if source.is_virtual {
            output.push_str(" [virtual]");
        }
        if let Some(device) = &source.device {
            output.push_str(&format_device(device));
        }
        output.push('\n');
    }
    output
}

fn format_device(device: &AudioDevice) -> String {
    let bus = device.bus.as_deref().unwrap_or("device");
    let mut text = String::from(" [");
    match (&device.vendor_id, &device.product_id) {
        (Some(vendor), Some(product)) if bus.eq_ignore_ascii_case("usb") => {
            text.push_str(&format!("USB {vendor}:{product}"));
        }
        (Some(vendor), Some(product)) => {
            text.push_str(&format!("{} {vendor}:{product}", bus.to_ascii_uppercase()));
        }
        _ => text.push_str(bus),
    }
    if let Some(serial) = &device.serial {
        text.push_str(&format!(", serial={serial}"));
    }
    if let Some(path) = &device.bus_path {
        text.push_str(&format!(", path={path}"));
    }
    text.push(']');
    text
}

#[cfg(test)]
mod tests {
    use super::{AudioDevice, AudioMatcher, AudioSource, format_sources, pw};
    use crate::device::UsbId;
    use std::time::{Duration, Instant};

    #[test]
    fn main_loop_can_run_again_after_quit() {
        pw::init();
        let main_loop = pw::main_loop::MainLoopRc::new(None).expect("main loop");
        for _ in 0..2 {
            let quit = main_loop.clone();
            let timer = main_loop.loop_().add_timer(move |_| quit.quit());
            timer
                .update_timer(Some(Duration::from_millis(10)), None)
                .into_result()
                .expect("arm timer");
            let started = Instant::now();
            main_loop.run();
            assert!(started.elapsed() < Duration::from_secs(1));
        }
    }

    fn source(name: &str, device: Option<AudioDevice>) -> AudioSource {
        AudioSource {
            node_name: name.into(),
            description: Some("Example Audio".into()),
            channels: Some(2),
            is_monitor: false,
            is_virtual: false,
            device,
        }
    }

    #[test]
    fn lists_selectors_and_device_identity() {
        let output = format_sources(&[source(
            "alsa_input.usb-example",
            Some(AudioDevice {
                vendor_id: Some("0x1234".into()),
                product_id: Some("0x5678".into()),
                serial: Some("example".into()),
                bus: Some("usb".into()),
                bus_path: Some("usb-0:1:1.2".into()),
            }),
        )]);
        assert!(output.contains("node:alsa_input.usb-example"));
        assert!(output.contains("USB 0x1234:0x5678"));
        assert!(output.contains("serial=example"));
        assert!(output.contains("2ch"));
    }

    #[test]
    fn empty_inventory_is_reported() {
        assert_eq!(
            format_sources(&[]),
            "Audio sources (--audio):\n  (none detected)\n"
        );
    }

    #[test]
    fn usb_identity_requires_a_usb_device() {
        let usb = AudioDevice {
            vendor_id: Some("0x345f".into()),
            product_id: Some("0x2132".into()),
            serial: None,
            bus: Some("usb".into()),
            bus_path: None,
        };
        assert_eq!(
            usb.usb_id(),
            Some(UsbId {
                vendor_id: 0x345f,
                product_id: 0x2132,
            })
        );

        let pci = AudioDevice {
            bus: Some("pci".into()),
            ..usb
        };
        assert_eq!(pci.usb_id(), None);
    }

    #[test]
    fn usb_matcher_survives_a_node_name_change() {
        let device = AudioDevice {
            vendor_id: Some("0x345f".into()),
            product_id: Some("0x2132".into()),
            serial: None,
            bus: Some("usb".into()),
            bus_path: None,
        };
        let matcher = AudioMatcher::Usb(UsbId {
            vendor_id: 0x345f,
            product_id: 0x2132,
        });
        let old = source("alsa_input.old", Some(device.clone()));
        let new = source("alsa_input.new", Some(device));
        assert!(matcher.matches(&old));
        assert!(matcher.matches(&new));
        assert_eq!(matcher.find(&[old, new]).len(), 2);
    }

    #[test]
    fn usb_matcher_excludes_monitor_and_virtual_sources() {
        let device = AudioDevice {
            vendor_id: Some("0x345f".into()),
            product_id: Some("0x2132".into()),
            serial: None,
            bus: Some("usb".into()),
            bus_path: None,
        };
        let matcher = AudioMatcher::Usb(UsbId {
            vendor_id: 0x345f,
            product_id: 0x2132,
        });
        let capture = source("alsa_input.usb-example", Some(device.clone()));
        let mut monitor = source("alsa_output.usb-example.monitor", Some(device));
        monitor.is_monitor = true;
        let mut virtual_source = source("Dummy", None);
        virtual_source.is_virtual = true;

        assert!(matcher.matches(&capture));
        assert!(!matcher.matches(&monitor));
        assert!(!matcher.matches(&virtual_source));
        assert_eq!(matcher.find(&[capture, monitor, virtual_source]).len(), 1);
    }

    #[test]
    fn node_matcher_is_exact() {
        let matcher = AudioMatcher::Node("alsa_input.old".into());
        assert!(matcher.matches(&source("alsa_input.old", None)));
        assert!(!matcher.matches(&source("alsa_input.new", None)));
    }
}
