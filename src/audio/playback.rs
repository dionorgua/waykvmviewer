//! Independent audio playback owner.
//!
//! The worker owns the GStreamer pipeline. The application only sees a small
//! status snapshot and requests shutdown; the worker is reaped on a helper
//! thread so the control/UI thread never waits for the NULL transition.

use gstreamer::{self as gst, prelude::*};
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};

use super::Wakeup;

const LOG_TARGET: &str = "waykvmviewer::audio";
const TEARDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const STATE_STARTING: u8 = 0;
const STATE_PLAYING: u8 = 1;
const STATE_FAILED: u8 = 2;
const STATE_STOPPED: u8 = 3;
const NO_BUFFER: u64 = u64::MAX;
/// A long gap alone may be transient, but repeated gaps indicate the playback
/// graph entered a starved state that only rebuilding the pipeline clears.
const BAD_GAP_NANOS: u64 = 750_000_000;
const BAD_GAP_WINDOW_NANOS: u64 = 5_000_000_000;

fn resumes_buffer_run(gap_nanos: Option<u64>) -> bool {
    gap_nanos.is_none_or(|gap| gap >= BAD_GAP_NANOS)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioPlaybackState {
    Starting,
    Playing,
    Failed,
    Stopped,
}

impl AudioPlaybackState {
    fn encode(self) -> u8 {
        match self {
            Self::Starting => STATE_STARTING,
            Self::Playing => STATE_PLAYING,
            Self::Failed => STATE_FAILED,
            Self::Stopped => STATE_STOPPED,
        }
    }

    fn decode(value: u8) -> Self {
        match value {
            STATE_PLAYING => Self::Playing,
            STATE_FAILED => Self::Failed,
            STATE_STOPPED => Self::Stopped,
            _ => Self::Starting,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioPlaybackStatus {
    pub state: AudioPlaybackState,
    pub healthy_since_at: Option<Instant>,
    pub last_buffer_at: Option<Instant>,
    pub failure: Option<Arc<str>>,
}

impl Default for AudioPlaybackStatus {
    fn default() -> Self {
        Self {
            state: AudioPlaybackState::Starting,
            healthy_since_at: None,
            last_buffer_at: None,
            failure: None,
        }
    }
}

/// Live playback state shared with the streaming thread. The hot path (every
/// buffer and every control-loop pass) only touches atomics; the failure text
/// is behind a mutex and read only when playback has actually failed.
struct SharedStatus {
    base: Instant,
    state: AtomicU8,
    healthy_since_nanos: AtomicU64,
    last_buffer_nanos: AtomicU64,
    first_bad_gap_nanos: AtomicU64,
    failure: Mutex<Option<Arc<str>>>,
    stopping: AtomicBool,
    finished: AtomicBool,
    abandoned: AtomicBool,
}

impl SharedStatus {
    fn new() -> Self {
        Self {
            base: Instant::now(),
            state: AtomicU8::new(STATE_STARTING),
            healthy_since_nanos: AtomicU64::new(NO_BUFFER),
            last_buffer_nanos: AtomicU64::new(NO_BUFFER),
            first_bad_gap_nanos: AtomicU64::new(NO_BUFFER),
            failure: Mutex::new(None),
            stopping: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            abandoned: AtomicBool::new(false),
        }
    }

    /// A new buffer run starts at the first buffer and at every buffer that
    /// resumes delivery after at least the yellow deadline.
    fn healthy_buffer(&self, elapsed: u64, starting: bool, resuming: bool) {
        if starting || resuming {
            self.healthy_since_nanos.store(elapsed, Ordering::Relaxed);
        }
    }

    fn gap_needs_recovery(&self, elapsed_nanos: u64, gap_nanos: u64) -> bool {
        if gap_nanos < BAD_GAP_NANOS {
            return false;
        }
        let first = self.first_bad_gap_nanos.load(Ordering::Relaxed);
        if first != NO_BUFFER && elapsed_nanos.saturating_sub(first) <= BAD_GAP_WINDOW_NANOS {
            return true;
        }
        self.first_bad_gap_nanos
            .store(elapsed_nanos, Ordering::Relaxed);
        false
    }
}

/// Completion state for one playback instance. `finished` means the worker
/// left NULL; `abandoned` means the teardown timed out and cleanup is
/// uncertain. A replacement may start only after `finished`.
#[derive(Clone)]
pub struct AudioPlaybackCompletion(Arc<SharedStatus>);

impl AudioPlaybackCompletion {
    pub(crate) fn new() -> Self {
        Self(Arc::new(SharedStatus::new()))
    }

    pub(crate) fn finished(&self) -> bool {
        self.0.finished.load(Ordering::Acquire)
    }

    pub(crate) fn abandoned(&self) -> bool {
        self.0.abandoned.load(Ordering::Acquire)
    }

    pub(crate) fn mark_finished(&self) {
        self.0.finished.store(true, Ordering::Release);
    }

    pub(crate) fn mark_abandoned(&self) {
        self.0.abandoned.store(true, Ordering::Release);
    }
}

pub struct AudioPlayback {
    wakeup: Wakeup,
    completion: AudioPlaybackCompletion,
    shutdown: Sender<()>,
    finished: Option<Receiver<()>>,
    worker: Option<JoinHandle<()>>,
}

impl AudioPlayback {
    /// Start playback for one resolved PipeWire source node.
    pub fn start(node_name: String) -> io::Result<Self> {
        let wakeup = Wakeup::new();
        let completion = AudioPlaybackCompletion::new();
        let worker_wakeup = wakeup.clone();
        let (shutdown, shutdown_rx) = bounded(1);
        let (finished, finished_rx) = bounded(1);
        let worker_shared = Arc::clone(&completion.0);
        let worker = thread::Builder::new()
            .name("audio-playback".into())
            .spawn(move || {
                run(
                    node_name,
                    worker_shared,
                    worker_wakeup,
                    shutdown_rx,
                    finished,
                )
            })?;
        Ok(Self {
            wakeup,
            completion,
            shutdown,
            finished: Some(finished_rx),
            worker: Some(worker),
        })
    }

    /// Completion handle for this playback instance. The control loop defers a
    /// replacement until the worker has actually left NULL.
    pub(crate) fn completion(&self) -> AudioPlaybackCompletion {
        self.completion.clone()
    }

    pub fn set_wakeup_callback(&self, wakeup: impl Fn() + Send + Sync + 'static) {
        self.wakeup.set(wakeup);
    }

    pub fn current_status(&self) -> AudioPlaybackStatus {
        let shared = &self.completion.0;
        let state = AudioPlaybackState::decode(shared.state.load(Ordering::Acquire));
        let healthy = shared.healthy_since_nanos.load(Ordering::Relaxed);
        let healthy_since_at =
            (healthy != NO_BUFFER).then(|| shared.base + Duration::from_nanos(healthy));
        let last = shared.last_buffer_nanos.load(Ordering::Relaxed);
        let last_buffer_at = (last != NO_BUFFER).then(|| shared.base + Duration::from_nanos(last));
        let failure = if state == AudioPlaybackState::Failed {
            shared
                .failure
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        } else {
            None
        };
        AudioPlaybackStatus {
            state,
            healthy_since_at,
            last_buffer_at,
            failure,
        }
    }

    pub fn request_shutdown(&self) {
        self.completion.0.stopping.store(true, Ordering::Relaxed);
        let _ = self.shutdown.try_send(());
    }
}

impl Drop for AudioPlayback {
    fn drop(&mut self) {
        self.request_shutdown();
        let (Some(worker), Some(finished)) = (self.worker.take(), self.finished.take()) else {
            return;
        };
        if worker.is_finished() {
            // The worker already left NULL; joining is immediate.
            self.completion.mark_finished();
            if worker.join().is_err() {
                log::error!(target: LOG_TARGET, "Audio playback worker panicked");
            }
            return;
        }
        // The worker owns the pipeline and its NULL transition, which can take
        // tens of milliseconds (or stall on a bad sink). Never join on the
        // control/UI thread: hand the join to a short-lived helper and bound
        // how long it waits before detaching the worker.
        let completion = self.completion.clone();
        let wakeup = self.wakeup.clone();
        let helper = thread::Builder::new()
            .name("audio-playback-join".into())
            .spawn(move || match finished.recv_timeout(TEARDOWN_TIMEOUT) {
                Ok(()) => {
                    if worker.join().is_err() {
                        log::error!(target: LOG_TARGET, "Audio playback worker panicked");
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    // No completion signal (for example, an aborted worker).
                    completion.mark_finished();
                    wakeup.wake();
                    if worker.join().is_err() {
                        log::error!(target: LOG_TARGET, "Audio playback worker panicked");
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    log::warn!(
                        target: LOG_TARGET,
                        "Audio playback worker did not stop within {TEARDOWN_TIMEOUT:?}; detaching"
                    );
                    completion.mark_abandoned();
                    wakeup.wake();
                    // Dropping `worker` detaches the thread.
                }
            });
        if let Err(error) = helper {
            log::warn!(
                target: LOG_TARGET,
                "Cannot start audio playback teardown thread: {error}"
            );
            // Without the helper there is no bounded wait. Release the control
            // loop rather than leaving audio permanently stopped.
            self.completion.mark_abandoned();
            self.wakeup.wake();
        }
    }
}

/// Signals the teardown helper and the control loop when the worker exits,
/// including early returns and panics.
struct FinishedGuard {
    finished: Sender<()>,
    completion: AudioPlaybackCompletion,
    wakeup: Wakeup,
}

impl Drop for FinishedGuard {
    fn drop(&mut self) {
        self.completion.mark_finished();
        let _ = self.finished.try_send(());
        self.wakeup.wake();
    }
}

fn run(
    node_name: String,
    shared: Arc<SharedStatus>,
    wakeup: Wakeup,
    shutdown: Receiver<()>,
    finished: Sender<()>,
) {
    let _finished = FinishedGuard {
        finished,
        completion: AudioPlaybackCompletion(Arc::clone(&shared)),
        wakeup: wakeup.clone(),
    };
    if let Err(error) = gst::init() {
        fail(
            &shared,
            &wakeup,
            format!("Cannot initialize GStreamer: {error}"),
        );
        return;
    }
    let pipeline = match build_pipeline(&node_name) {
        Ok(pipeline) => pipeline,
        Err(error) => {
            fail(&shared, &wakeup, error);
            return;
        }
    };
    let bus = match pipeline.bus() {
        Some(bus) => bus,
        None => {
            fail(&shared, &wakeup, "Audio pipeline has no bus".into());
            return;
        }
    };
    let bus_shared = Arc::clone(&shared);
    let bus_wakeup = wakeup.clone();
    bus.set_sync_handler(move |_, message| {
        if bus_shared.stopping.load(Ordering::Relaxed) {
            return gst::BusSyncReply::Drop;
        }
        match message.view() {
            gst::MessageView::Error(error) => {
                let origin = message
                    .src()
                    .map(|source| source.name().to_string())
                    .unwrap_or_else(|| "audio".into());
                fail(
                    &bus_shared,
                    &bus_wakeup,
                    format!("{origin}: {} ({:?})", error.error(), error.debug()),
                );
            }
            gst::MessageView::Eos(_) => {
                fail(
                    &bus_shared,
                    &bus_wakeup,
                    "Unexpected end of audio stream".into(),
                );
            }
            _ => {}
        }
        gst::BusSyncReply::Drop
    });

    let Some(sink) = pipeline.by_name("audio-sink") else {
        fail(&shared, &wakeup, "Audio pipeline has no sink".into());
        return;
    };
    let Some(sink_pad) = sink.static_pad("sink") else {
        fail(&shared, &wakeup, "Audio sink has no sink pad".into());
        return;
    };
    let probe_shared = Arc::clone(&shared);
    let probe_wakeup = wakeup.clone();
    if sink_pad
        .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            if probe_shared.stopping.load(Ordering::Relaxed)
                || probe_shared.state.load(Ordering::Relaxed) == STATE_FAILED
            {
                return gst::PadProbeReturn::Drop;
            }
            let elapsed = Instant::now().duration_since(probe_shared.base).as_nanos() as u64;
            let previous = probe_shared
                .last_buffer_nanos
                .swap(elapsed, Ordering::Relaxed);
            let gap_nanos = (previous != NO_BUFFER).then(|| elapsed.saturating_sub(previous));
            let gap = gap_nanos.map(Duration::from_nanos);
            let resuming = resumes_buffer_run(gap_nanos);
            if let Some(gap) = gap
                && gap >= Duration::from_millis(100)
            {
                log::debug!(target: LOG_TARGET, "Audio buffer gap: {gap:?}");
            }
            if let Some(gap_nanos) = gap_nanos
                && probe_shared.gap_needs_recovery(elapsed, gap_nanos)
            {
                fail(
                    &probe_shared,
                    &probe_wakeup,
                    format!("Audio playback stalled repeatedly (last gap {gap:?})"),
                );
                return gst::PadProbeReturn::Drop;
            }
            // Store the healthy origin before the state transition so a status
            // read cannot observe Playing with no healthy origin yet.
            let starting = probe_shared.state.load(Ordering::Relaxed) == STATE_STARTING;
            probe_shared.healthy_buffer(elapsed, starting, resuming);
            let first_buffer = probe_shared
                .state
                .compare_exchange(
                    STATE_STARTING,
                    STATE_PLAYING,
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok();
            if first_buffer {
                log::info!(target: LOG_TARGET, "Audio playback is receiving buffers");
            }
            if first_buffer || resuming {
                probe_wakeup.wake();
            }
            gst::PadProbeReturn::Ok
        })
        .is_none()
    {
        fail(&shared, &wakeup, "Cannot install audio buffer probe".into());
        return;
    }

    if let Err(error) = pipeline.set_state(gst::State::Playing) {
        fail(
            &shared,
            &wakeup,
            format!("Cannot start audio pipeline: {error}"),
        );
        // GStreamer may leave elements partially initialized; run the explicit
        // NULL transition before reporting worker completion.
        stop_pipeline(&pipeline);
        return;
    }
    log::info!(target: LOG_TARGET, "Audio playback started: {node_name}");

    let _ = shutdown.recv();
    stop_pipeline(&pipeline);
    set_state(&shared, AudioPlaybackState::Stopped);
}

fn build_pipeline(node_name: &str) -> Result<gst::Pipeline, String> {
    // The queue decouples the PipeWire source and sink threads. Without it, a
    // brief stall in one thread makes the sink underrun in whole graph quanta,
    // which is audible as regular crackle. The queue only fills under
    // backpressure, so it does not add latency in the normal case.
    //
    // `sync=false` lets the PipeWire graph pace playback; sink clock sync
    // produced periodic consumption stalls on PipeWire 1.4.2. `use-bufferpool`
    // activates the sink buffer pool during allocation, avoiding a startup
    // deadlock in `pipewiresink` on libgstpipewire 1.6.12. See
    // docs/DEPENDENCY_CLEANUP.md before removing either workaround.
    let pipeline = gst::parse::launch(
        "pipewiresrc name=audio-source \
         min-buffers=4 max-buffers=8 blocksize=1024 \
         ! audio/x-raw,format=S16LE,rate=48000,channels=2 \
         ! queue max-size-time=250000000 max-size-buffers=0 max-size-bytes=0 \
         ! audioconvert ! audioresample \
         ! pipewiresink name=audio-sink sync=false use-bufferpool=true",
    )
    .map_err(|error| format!("Cannot create audio pipeline: {error}"))?
    .downcast::<gst::Pipeline>()
    .map_err(|_| "Audio pipeline is not a pipeline".to_owned())?;
    let source = pipeline
        .by_name("audio-source")
        .ok_or_else(|| "Audio pipeline has no source".to_owned())?;
    if source.find_property("on-disconnect").is_some() {
        source.set_property_from_str("on-disconnect", "error");
    } else {
        log::warn!(
            target: LOG_TARGET,
            "pipewiresrc does not expose on-disconnect; PipeWire GStreamer plugin 1.6 or newer is required. Continuing with source-presence and buffer-timeout recovery"
        );
    }
    source.set_property("target-object", node_name);
    // `target-object` is a preference. If the node disappears between
    // resolution and connection, the session manager would otherwise fall back
    // to the default source and report healthy buffers for the wrong device.
    // `node.dont-fallback` turns that into a stream error instead.
    let stream_properties = gst::Structure::builder("props")
        .field("node.dont-fallback", "true")
        .field("node.dont-reconnect", "true")
        .build();
    source.set_property("stream-properties", stream_properties);
    Ok(pipeline)
}

fn stop_pipeline(pipeline: &gst::Pipeline) {
    if let Err(error) = pipeline.set_state(gst::State::Null) {
        log::warn!(target: LOG_TARGET, "Audio pipeline did not stop cleanly: {error}");
    }
}

fn fail(shared: &Arc<SharedStatus>, wakeup: &Wakeup, message: String) {
    let failure: Arc<str> = Arc::from(message);
    *shared
        .failure
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::clone(&failure));
    shared.state.store(STATE_FAILED, Ordering::Release);
    log::warn!(target: LOG_TARGET, "{failure}");
    wakeup.wake();
}

fn set_state(shared: &Arc<SharedStatus>, state: AudioPlaybackState) {
    let target = state.encode();
    loop {
        let current = shared.state.load(Ordering::Relaxed);
        if current == STATE_FAILED || current == target {
            return;
        }
        if shared
            .state
            .compare_exchange_weak(current, target, Ordering::Release, Ordering::Relaxed)
            .is_ok()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AudioPlaybackCompletion, AudioPlaybackState, BAD_GAP_NANOS, BAD_GAP_WINDOW_NANOS,
        FinishedGuard, SharedStatus, resumes_buffer_run,
    };
    use crate::audio::Wakeup;
    use crossbeam_channel::bounded;
    use std::sync::atomic::Ordering;

    #[test]
    fn playback_state_codec_round_trips() {
        for state in [
            AudioPlaybackState::Starting,
            AudioPlaybackState::Playing,
            AudioPlaybackState::Failed,
            AudioPlaybackState::Stopped,
        ] {
            assert_eq!(AudioPlaybackState::decode(state.encode()), state);
        }
    }

    #[test]
    fn resuming_a_buffer_run_restarts_the_healthy_window() {
        let shared = SharedStatus::new();
        shared.healthy_buffer(0, true, false);
        assert_eq!(shared.healthy_since_nanos.load(Ordering::Relaxed), 0);

        // A 4.5 s gap: the resuming buffer restarts the window.
        shared.healthy_buffer(4_500_000_000, false, true);
        assert_eq!(
            shared.healthy_since_nanos.load(Ordering::Relaxed),
            4_500_000_000
        );

        // Continuous buffers after it do not move the origin.
        shared.healthy_buffer(4_600_000_000, false, false);
        assert_eq!(
            shared.healthy_since_nanos.load(Ordering::Relaxed),
            4_500_000_000
        );
    }

    #[test]
    fn a_bad_gap_restarts_the_healthy_buffer_window() {
        assert!(resumes_buffer_run(None));
        assert!(!resumes_buffer_run(Some(BAD_GAP_NANOS - 1)));
        assert!(resumes_buffer_run(Some(BAD_GAP_NANOS)));
    }

    #[test]
    fn repeated_bad_gaps_within_the_window_trigger_recovery() {
        let shared = SharedStatus::new();
        assert!(!shared.gap_needs_recovery(1_000_000_000, BAD_GAP_NANOS - 1));
        assert!(!shared.gap_needs_recovery(2_000_000_000, BAD_GAP_NANOS));
        assert!(!shared.gap_needs_recovery(2_100_000_000, BAD_GAP_NANOS - 1));
        assert!(shared.gap_needs_recovery(3_000_000_000, BAD_GAP_NANOS));
    }

    #[test]
    fn isolated_bad_gaps_outside_the_window_do_not_trigger_recovery() {
        let shared = SharedStatus::new();
        assert!(!shared.gap_needs_recovery(1_000_000_000, BAD_GAP_NANOS));
        assert!(
            !shared.gap_needs_recovery(1_000_000_000 + BAD_GAP_WINDOW_NANOS + 1, BAD_GAP_NANOS)
        );
        assert!(shared.gap_needs_recovery(2_000_000_000 + BAD_GAP_WINDOW_NANOS + 1, BAD_GAP_NANOS));
    }

    #[test]
    fn finished_guard_signals_on_drop() {
        let (finished, ready) = bounded(1);
        let completion = AudioPlaybackCompletion::new();
        drop(FinishedGuard {
            finished,
            completion: completion.clone(),
            wakeup: Wakeup::new(),
        });
        assert!(ready.try_recv().is_ok());
        assert!(completion.finished());
    }
}
