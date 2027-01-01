//! Application audio selection, recovery policy, and playback ownership.

use super::{describe_device, ui_bridge::ApplicationSide, ui_status};
use crate::{
    audio::{
        AudioMatcher, AudioPlayback, AudioPlaybackCompletion, AudioPlaybackState,
        AudioPlaybackStatus, AudioSource, AudioSourceManager, ResolvedAudio,
    },
    device::{Device, UsbId},
    selection::{AudioDeviceSpec, AudioSpec},
};
use std::{
    io,
    time::{Duration, Instant},
};

#[derive(Default)]
struct ManualReset {
    pending: bool,
    failure: Option<String>,
}

impl ManualReset {
    fn begin(&mut self) {
        self.pending = true;
        self.failure = None;
    }

    fn cancel(&mut self) {
        self.pending = false;
    }

    fn take_failure(&mut self) -> Option<String> {
        self.failure.take()
    }

    fn fail(&mut self, message: impl Into<String>) {
        let message = message.into();
        log::warn!("{message}");
        self.failure = Some(message);
        self.pending = false;
    }

    fn observe(
        &mut self,
        teardown_abandoned: bool,
        source_present: bool,
        status: Option<&AudioPlaybackStatus>,
        no_buffers_timeout: bool,
    ) {
        if !self.pending {
            return;
        }
        if !source_present {
            self.fail("Audio reset failed: source unavailable");
            return;
        }
        if teardown_abandoned {
            self.fail("Audio reset failed: teardown timed out");
            return;
        }
        if let Some(status) = status {
            if let Some(failure) = &status.failure {
                self.fail(format!("Audio reset failed: {failure}"));
                return;
            }
            if status.last_buffer_at.is_some() {
                self.pending = false;
                return;
            }
        }
        if no_buffers_timeout {
            self.fail("Audio reset failed: no audio buffers received");
        }
    }
}

pub(super) struct Control {
    manager: AudioSourceManager,
    runtime: Runtime,
    output: Output,
    manual_reset: ManualReset,
}

impl Control {
    pub(super) fn start(resolved: Option<ResolvedAudio>) -> io::Result<Option<Self>> {
        let Some(resolved) = resolved else {
            log::info!("Selected audio: none");
            return Ok(None);
        };
        let manager = AudioSourceManager::spawn()?;
        let snapshot = manager.wait_for_update().ok_or_else(|| {
            io::Error::other("PipeWire audio source manager stopped before its first snapshot")
        })?;
        log::info!("Selected audio: {}", audio_source_label(&resolved.source));
        let mut runtime = Runtime::new(resolved);
        // Refresh the locator using the frozen matcher. A source that disappeared
        // after discovery remains selected and can return during this session.
        runtime.reconcile(&snapshot.sources);
        let playback = runtime
            .source_present
            .then(|| AudioPlayback::start(runtime.source.node_name.clone()))
            .transpose()?;
        runtime.generation = snapshot.generation;
        runtime.connection_generation = snapshot.connection_generation;
        Ok(Some(Self {
            manager,
            runtime,
            output: Output::new(playback),
            manual_reset: ManualReset::default(),
        }))
    }

    pub(super) fn attach(&mut self, control: &ApplicationSide) {
        self.output.attach_wakeup(control);
        self.manager.set_wakeup_callback(control.wakeup());
        self.reconcile(Instant::now());
    }

    fn reconcile(&mut self, now: Instant) {
        if self.manager.generation() == self.runtime.generation {
            return;
        }
        let snapshot = self.manager.current();
        self.runtime.generation = snapshot.generation;
        if self
            .runtime
            .note_connection(snapshot.connection_generation, now)
        {
            log::info!("Audio inventory connection restored");
        }
        if self.runtime.reconcile(&snapshot.sources) {
            self.runtime.reset_recovery();
            self.runtime.started_at = now;
            self.output.stop();
        }
    }

    pub(super) fn update(
        &mut self,
        control: &ApplicationSide,
        now: Instant,
    ) -> io::Result<(ui_status::AudioStatus, Option<Instant>)> {
        self.reconcile(now);
        let active = self.runtime.active();
        // One status read per normal pass; only an action changes the output
        // and needs a fresh read.
        let mut status = if active { self.output.status() } else { None };
        let mut pending = self.output.teardown_pending();
        self.manual_reset.observe(
            self.output.teardown_abandoned(),
            self.runtime.source_present,
            status.as_ref(),
            false,
        );
        if active {
            let action = self.runtime.plan(status.as_ref(), pending, now);
            match action {
                Action::None => {}
                Action::Stop => {
                    self.manual_reset.observe(
                        false,
                        self.runtime.source_present,
                        status.as_ref(),
                        status.is_some() && self.runtime.retry_at.is_some(),
                    );
                    self.output.stop();
                }
                Action::Start { retry } => {
                    self.output.start(control, &self.runtime.source.node_name)?;
                    if retry {
                        log::info!(
                            "Restarted audio playback after failure (attempt {})",
                            self.runtime.recovery_attempts
                        );
                    } else {
                        log::info!(
                            "Starting audio playback for {}",
                            self.runtime.source.node_name
                        );
                    }
                }
            }
            if action != Action::None {
                status = self.output.status();
                pending = self.output.teardown_pending();
            }
        }
        let (mut state, deadline) = self.runtime.led_status(status.as_ref(), now);
        if self.output.teardown_abandoned() {
            state = ui_status::AudioStatus::Unavailable;
        }
        Ok((
            state,
            merge_audio_deadline(deadline, self.runtime.retry_at, pending),
        ))
    }

    pub(super) fn toggle_pause(&mut self) -> bool {
        let paused = self.runtime.toggle_pause();
        if paused {
            self.manual_reset.cancel();
            self.output.stop();
        }
        paused
    }

    /// Stop the current pipeline and start a fresh one with a clean retry
    /// budget. Resetting also clears a prior pause because the user explicitly
    /// asked for playback to restart.
    pub(super) fn reset(&mut self) {
        self.runtime.reset_playback(Instant::now());
        self.manual_reset.begin();
        self.output.stop();
    }

    pub(super) fn take_reset_failure(&mut self) -> Option<String> {
        self.manual_reset.take_failure()
    }

    pub(super) fn source(&self) -> &AudioSource {
        &self.runtime.source
    }

    pub(super) fn source_present(&self) -> bool {
        self.runtime.source_present
    }

    pub(super) fn paused(&self) -> bool {
        self.runtime.paused
    }

    pub(super) fn request_shutdown(&self) {
        self.manager.request_shutdown();
        self.output.request_shutdown();
    }
}

pub(super) fn sources_for_captures(
    captures: &[UsbId],
    sources: &[AudioSource],
) -> Vec<AudioSource> {
    let matchers = captures
        .iter()
        .map(|id| AudioMatcher::Usb(*id))
        .collect::<Vec<_>>();
    sources
        .iter()
        .filter(|source| matchers.iter().any(|matcher| matcher.matches(source)))
        .cloned()
        .collect()
}

pub(super) fn matching_sources(
    spec: &AudioSpec,
    capture: Option<&Device>,
    sources: &[AudioSource],
) -> Vec<AudioSource> {
    let matcher = match spec {
        AudioSpec::None => return Vec::new(),
        AudioSpec::Auto | AudioSpec::AutoOrNone => {
            let Some(id) = capture.and_then(Device::usb_id) else {
                return Vec::new();
            };
            AudioMatcher::Usb(id)
        }
        AudioSpec::Device(AudioDeviceSpec::Node(name)) => AudioMatcher::Node(name.clone()),
        AudioSpec::Device(AudioDeviceSpec::UsbId(id)) => AudioMatcher::Usb(*id),
    };
    matcher
        .find(sources)
        .into_iter()
        .cloned()
        .collect::<Vec<_>>()
}

pub(super) fn resolve(
    spec: &AudioSpec,
    capture: Option<&Device>,
    sources: &[AudioSource],
) -> io::Result<Option<ResolvedAudio>> {
    let (matcher, optional) = match spec {
        AudioSpec::None => return Ok(None),
        AudioSpec::Auto | AudioSpec::AutoOrNone => {
            let optional = matches!(spec, AudioSpec::AutoOrNone);
            let Some(id) = capture.and_then(Device::usb_id) else {
                return if optional {
                    Ok(None)
                } else {
                    Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        "No video capture is available for audio auto",
                    ))
                };
            };
            (AudioMatcher::Usb(id), optional)
        }
        AudioSpec::Device(AudioDeviceSpec::Node(name)) => (AudioMatcher::Node(name.clone()), false),
        AudioSpec::Device(AudioDeviceSpec::UsbId(id)) => (AudioMatcher::Usb(*id), false),
    };
    match matcher.find(sources).as_slice() {
        [] if optional => Ok(None),
        [] => {
            let context = if matches!(spec, AudioSpec::Auto) {
                capture
                    .map(|device| format!(" for video capture {}", describe_device(device)))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("Audio source {matcher} was not found{context}"),
            ))
        }
        [source] => Ok(Some(ResolvedAudio {
            matcher,
            source: (*source).clone(),
        })),
        matched => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "Ambiguous audio source {matcher}: {}",
                matched
                    .iter()
                    .map(|source| source.selector())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}

fn audio_source_label(source: &AudioSource) -> String {
    let description = source.description.as_deref().unwrap_or(&source.node_name);
    format!("{} ({description})", source.selector())
}

const AUDIO_RETRY_DELAY: Duration = Duration::from_secs(1);
const AUDIO_MAX_RETRIES: u32 = 3;
/// A single buffer must not reset the retry budget. The current pipeline has to
/// deliver buffers for this long, measured from the start of the current buffer
/// run (the first buffer or the last resumption).
const AUDIO_HEALTHY_WINDOW: Duration = Duration::from_secs(2);

struct Runtime {
    matcher: AudioMatcher,
    source: AudioSource,
    generation: u64,
    connection_generation: u64,
    started_at: Instant,
    source_present: bool,
    recovery_attempts: u32,
    retry_at: Option<Instant>,
    paused: bool,
}

impl Runtime {
    fn new(resolved: ResolvedAudio) -> Self {
        Self {
            matcher: resolved.matcher,
            source: resolved.source,
            generation: 0,
            connection_generation: 0,
            started_at: Instant::now(),
            source_present: true,
            recovery_attempts: 0,
            retry_at: None,
            paused: false,
        }
    }

    fn reset_recovery(&mut self) {
        self.recovery_attempts = 0;
        self.retry_at = None;
    }

    /// A successful inventory reconnection can deliver an identical source
    /// list, so the source-return flags do not fire. Reset the retry budget
    /// explicitly; playback may have exhausted it during the outage.
    fn note_connection(&mut self, generation: u64, now: Instant) -> bool {
        if generation == self.connection_generation {
            return false;
        }
        self.connection_generation = generation;
        self.reset_recovery();
        self.started_at = now;
        true
    }

    /// Flips the user pause intent and returns the new state. Recovery is
    /// reset on resume so a paused stream starts with a clean retry budget,
    /// and the waiting clock restarts when playback is intended again.
    fn toggle_pause(&mut self) -> bool {
        self.paused = !self.paused;
        if self.paused {
            self.retry_at = None;
        } else {
            self.reset_recovery();
            self.started_at = Instant::now();
        }
        self.paused
    }

    fn reset_playback(&mut self, now: Instant) {
        self.paused = false;
        self.reset_recovery();
        self.started_at = now;
    }

    fn led_status(
        &self,
        playback: Option<&AudioPlaybackStatus>,
        now: Instant,
    ) -> (ui_status::AudioStatus, Option<Instant>) {
        if !self.source_present {
            return (ui_status::AudioStatus::Unavailable, None);
        }
        if self.paused {
            return (ui_status::AudioStatus::Paused, None);
        }
        let (health, deadline) = self.health(playback, now);
        let state = match health {
            Health::Flowing => ui_status::AudioStatus::Playing,
            Health::Waiting => ui_status::AudioStatus::Waiting,
            Health::Unavailable => ui_status::AudioStatus::Unavailable,
        };
        (state, deadline)
    }

    fn health(
        &self,
        playback: Option<&AudioPlaybackStatus>,
        now: Instant,
    ) -> (Health, Option<Instant>) {
        let Some(playback) = playback else {
            return if self.recovery_attempts > 0 || self.retry_at.is_some() {
                (Health::Unavailable, self.retry_at)
            } else {
                (
                    Health::Waiting,
                    Some(self.started_at + Duration::from_secs(5)),
                )
            };
        };
        if playback.failure.is_some()
            || matches!(
                playback.state,
                AudioPlaybackState::Failed | AudioPlaybackState::Stopped
            )
        {
            return (Health::Unavailable, None);
        }
        let last = playback.last_buffer_at.unwrap_or(self.started_at);
        let yellow_at = last + Duration::from_secs(1);
        let red_at = last + Duration::from_secs(5);
        if playback.last_buffer_at.is_some() && now < yellow_at {
            (Health::Flowing, Some(yellow_at))
        } else if now < red_at {
            (Health::Waiting, Some(red_at))
        } else {
            (Health::Unavailable, None)
        }
    }

    fn active(&self) -> bool {
        self.source_present && !self.paused
    }

    fn plan(
        &mut self,
        status: Option<&AudioPlaybackStatus>,
        teardown_pending: bool,
        now: Instant,
    ) -> Action {
        let health = self.health(status, now).0;
        if health == Health::Flowing
            && status
                .and_then(|status| status.healthy_since_at)
                .is_some_and(|first| now.saturating_duration_since(first) >= AUDIO_HEALTHY_WINDOW)
        {
            self.reset_recovery();
        } else if health == Health::Unavailable && status.is_some() && self.retry_at.is_none() {
            if self.recovery_attempts >= AUDIO_MAX_RETRIES {
                log::warn!("Audio playback recovery attempts exhausted");
            } else {
                self.recovery_attempts += 1;
                self.retry_at = Some(now + AUDIO_RETRY_DELAY);
                log::warn!(
                    "Audio playback failed; retry {}/{} in {:?}",
                    self.recovery_attempts,
                    AUDIO_MAX_RETRIES,
                    AUDIO_RETRY_DELAY
                );
            }
            return Action::Stop;
        }
        if status.is_some() || teardown_pending {
            return Action::None;
        }
        let retry = match self.retry_at {
            Some(deadline) if now < deadline => return Action::None,
            Some(_) => true,
            None if self.recovery_attempts >= AUDIO_MAX_RETRIES => return Action::None,
            None => false,
        };
        self.retry_at = None;
        self.started_at = now;
        Action::Start { retry }
    }

    /// Returns whether source loss, return, or a rename requires playback reconciliation.
    fn reconcile(&mut self, sources: &[AudioSource]) -> bool {
        let matched = self.matcher.find(sources);
        let was_present = self.source_present;
        match matched.as_slice() {
            [source] => {
                let renamed = self.source.node_name != source.node_name;
                if renamed {
                    log::info!(
                        "Audio source node changed: {} -> {}",
                        self.source.node_name,
                        source.node_name
                    );
                }
                self.source = (*source).clone();
                self.source_present = true;
                if !was_present {
                    log::info!("Audio source returned: {}", self.matcher);
                }
                renamed || !was_present
            }
            _ => {
                // Ambiguity may retain an already selected node, but cannot select a new one.
                self.source_present = matched
                    .iter()
                    .any(|source| source.node_name == self.source.node_name);
                if self.source_present == was_present {
                    return false;
                }
                if self.source_present {
                    log::info!(
                        "Audio source remains present but the selection is ambiguous: {}",
                        self.matcher
                    );
                } else if matched.is_empty() {
                    log::warn!("Audio source lost: {}", self.matcher);
                } else {
                    log::warn!(
                        "Audio source missing and the selection is ambiguous: {}",
                        self.matcher
                    );
                }
                true
            }
        }
    }
}

/// Playback instance plus the handoff to its teardown helper. A replacement
/// may start only after the previous worker actually finished; a timed-out
/// teardown stays pending until the worker really exits.
enum Output {
    Idle,
    Running(AudioPlayback),
    Stopping(AudioPlaybackCompletion),
}

impl Output {
    fn new(playback: Option<AudioPlayback>) -> Self {
        playback.map_or(Self::Idle, Self::Running)
    }

    fn attach_wakeup(&self, control: &ApplicationSide) {
        if let Self::Running(playback) = self {
            playback.set_wakeup_callback(control.wakeup());
        }
    }

    fn start(&mut self, control: &ApplicationSide, node_name: &str) -> io::Result<()> {
        debug_assert!(matches!(self, Self::Idle));
        let playback = AudioPlayback::start(node_name.to_owned())?;
        playback.set_wakeup_callback(control.wakeup());
        *self = Self::Running(playback);
        Ok(())
    }

    fn stop(&mut self) {
        if let Self::Running(playback) = self {
            let completion = playback.completion();
            // Replacing Running drops playback without blocking on its NULL transition.
            *self = Self::Stopping(completion);
        }
    }

    fn teardown_pending(&mut self) -> bool {
        if matches!(self, Self::Stopping(completion) if completion.finished()) {
            *self = Self::Idle;
        }
        matches!(self, Self::Stopping(_))
    }

    fn teardown_abandoned(&self) -> bool {
        matches!(self, Self::Stopping(completion) if completion.abandoned())
    }

    fn status(&self) -> Option<AudioPlaybackStatus> {
        match self {
            Self::Running(playback) => Some(playback.current_status()),
            _ => None,
        }
    }

    fn request_shutdown(&self) {
        if let Self::Running(playback) = self {
            playback.request_shutdown();
        }
    }
}

/// Recovery decision for one control-loop pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    None,
    Stop,
    Start { retry: bool },
}

/// Deadline for the control loop's next audio check. While a teardown is
/// pending, the worker's completion flag wakes the loop, so no timer is needed.
fn merge_audio_deadline(
    led: Option<Instant>,
    retry_at: Option<Instant>,
    teardown_pending: bool,
) -> Option<Instant> {
    if teardown_pending {
        return None;
    }
    match retry_at {
        Some(retry_at) => Some(led.map_or(retry_at, |deadline| deadline.min(retry_at))),
        None => led,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Health {
    Flowing,
    Waiting,
    Unavailable,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{audio::AudioDevice, device::UsbId};

    fn capture_device() -> Device {
        Device {
            subsystem: crate::device::Subsystem::Video4Linux,
            devnode: "/dev/video0".into(),
            usb: Some(crate::device::UsbIdentity {
                id: UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                },
                syspath: "/sys/example".into(),
                link_speed_kbps: None,
            }),
            name: None,
        }
    }

    fn audio_source(node_name: &str) -> AudioSource {
        AudioSource {
            node_name: node_name.into(),
            description: Some("Example Audio".into()),
            channels: Some(2),
            is_monitor: false,
            is_virtual: false,
            device: Some(AudioDevice {
                vendor_id: Some("0x345f".into()),
                product_id: Some("0x2132".into()),
                serial: None,
                bus: Some("usb".into()),
                bus_path: None,
            }),
        }
    }

    fn audio_playback_status(
        state: AudioPlaybackState,
        last_buffer_at: Option<Instant>,
    ) -> AudioPlaybackStatus {
        AudioPlaybackStatus {
            state,
            healthy_since_at: last_buffer_at,
            last_buffer_at,
            failure: None,
        }
    }

    #[test]
    fn audio_led_combines_source_and_buffer_timers() {
        let matcher = AudioMatcher::Usb(UsbId {
            vendor_id: 0x345f,
            product_id: 0x2132,
        });
        let mut runtime = Runtime::new(ResolvedAudio {
            matcher,
            source: audio_source("node-a"),
        });
        let now = Instant::now();
        runtime.started_at = now;

        assert_eq!(
            runtime
                .led_status(
                    Some(&audio_playback_status(AudioPlaybackState::Starting, None)),
                    now
                )
                .0,
            ui_status::AudioStatus::Waiting
        );
        assert_eq!(
            runtime.led_status(None, now).0,
            ui_status::AudioStatus::Waiting
        );
        assert_eq!(
            runtime
                .led_status(
                    Some(&audio_playback_status(
                        AudioPlaybackState::Playing,
                        Some(now)
                    )),
                    now + Duration::from_millis(500),
                )
                .0,
            ui_status::AudioStatus::Playing
        );
        assert_eq!(
            runtime
                .led_status(
                    Some(&audio_playback_status(
                        AudioPlaybackState::Playing,
                        Some(now)
                    )),
                    now + Duration::from_secs(2),
                )
                .0,
            ui_status::AudioStatus::Waiting
        );
        assert_eq!(
            runtime
                .led_status(
                    Some(&audio_playback_status(
                        AudioPlaybackState::Playing,
                        Some(now)
                    )),
                    now + Duration::from_secs(6),
                )
                .0,
            ui_status::AudioStatus::Unavailable
        );

        runtime.paused = true;
        assert_eq!(
            runtime
                .led_status(
                    Some(&audio_playback_status(
                        AudioPlaybackState::Playing,
                        Some(now)
                    )),
                    now,
                )
                .0,
            ui_status::AudioStatus::Paused
        );
        assert_eq!(
            runtime.led_status(None, now).0,
            ui_status::AudioStatus::Paused
        );

        runtime.source_present = false;
        assert_eq!(
            runtime.led_status(None, now).0,
            ui_status::AudioStatus::Unavailable
        );
        assert_eq!(
            runtime
                .led_status(
                    Some(&audio_playback_status(
                        AudioPlaybackState::Playing,
                        Some(now)
                    )),
                    now,
                )
                .0,
            ui_status::AudioStatus::Unavailable
        );
    }

    #[test]
    fn audio_pause_toggles_intent_and_resets_recovery_on_resume() {
        let mut runtime = Runtime::new(ResolvedAudio {
            matcher: AudioMatcher::Node("node-a".into()),
            source: audio_source("node-a"),
        });
        runtime.recovery_attempts = 2;
        runtime.retry_at = Some(Instant::now());

        assert!(runtime.toggle_pause());
        assert!(runtime.paused);
        assert!(runtime.retry_at.is_none());
        assert_eq!(runtime.recovery_attempts, 2);

        runtime.started_at = Instant::now() - Duration::from_secs(60);
        assert!(!runtime.toggle_pause());
        assert!(!runtime.paused);
        assert_eq!(runtime.recovery_attempts, 0);
        assert!(runtime.retry_at.is_none());
        assert!(runtime.started_at > Instant::now() - Duration::from_secs(1));
        let (state, deadline) = runtime.led_status(None, Instant::now());
        assert_eq!(state, ui_status::AudioStatus::Waiting);
        assert!(deadline.is_some_and(|deadline| deadline > Instant::now()));
    }

    #[test]
    fn audio_deadline_is_suppressed_while_teardown_is_pending() {
        let now = Instant::now();
        let past = now - Duration::from_secs(5);
        assert_eq!(merge_audio_deadline(Some(past), None, true), None);
        assert_eq!(merge_audio_deadline(Some(now), Some(now), true), None);
        assert_eq!(
            merge_audio_deadline(
                Some(now + Duration::from_secs(5)),
                Some(now + Duration::from_secs(1)),
                false,
            ),
            Some(now + Duration::from_secs(1))
        );
        assert_eq!(
            merge_audio_deadline(None, Some(now + Duration::from_secs(1)), false),
            Some(now + Duration::from_secs(1))
        );
        assert_eq!(
            merge_audio_deadline(Some(now + Duration::from_secs(5)), None, false),
            Some(now + Duration::from_secs(5))
        );
    }

    #[test]
    fn a_single_buffer_does_not_reset_the_retry_budget() {
        let now = Instant::now();
        let mut runtime = Runtime::new(ResolvedAudio {
            matcher: AudioMatcher::Node("node-a".into()),
            source: audio_source("node-a"),
        });
        runtime.started_at = now;
        runtime.recovery_attempts = 2;

        let single = audio_playback_status(AudioPlaybackState::Playing, Some(now));
        // Inside the one-second Playing window, but not the sustained window.
        assert_eq!(
            runtime.plan(Some(&single), false, now + Duration::from_millis(500)),
            Action::None
        );
        assert_eq!(runtime.recovery_attempts, 2);

        // By the time the healthy window elapses, the single buffer is stale,
        // so the LED is no longer Playing and the budget is untouched.
        assert_eq!(
            runtime.plan(Some(&single), false, now + AUDIO_HEALTHY_WINDOW),
            Action::None
        );
        assert_eq!(runtime.recovery_attempts, 2);

        let mut sustained = audio_playback_status(
            AudioPlaybackState::Playing,
            Some(now + AUDIO_HEALTHY_WINDOW),
        );
        sustained.healthy_since_at = Some(now);
        assert_eq!(
            runtime.plan(Some(&sustained), false, now + AUDIO_HEALTHY_WINDOW),
            Action::None
        );
        assert_eq!(runtime.recovery_attempts, 0);
    }

    #[test]
    fn manual_reset_tracks_buffer_success_and_reports_async_failures() {
        let now = Instant::now();
        let mut reset = ManualReset::default();
        reset.begin();
        let playing = audio_playback_status(AudioPlaybackState::Playing, Some(now));
        reset.observe(false, true, Some(&playing), false);
        assert!(!reset.pending);
        assert!(reset.take_failure().is_none());

        reset.begin();
        reset.observe(false, false, None, false);
        assert_eq!(
            reset.take_failure().as_deref(),
            Some("Audio reset failed: source unavailable")
        );

        reset.begin();
        reset.observe(true, true, None, false);
        assert_eq!(
            reset.take_failure().as_deref(),
            Some("Audio reset failed: teardown timed out")
        );

        reset.begin();
        let mut failed = audio_playback_status(AudioPlaybackState::Failed, None);
        failed.failure = Some("sink error".into());
        reset.observe(false, true, Some(&failed), false);
        assert_eq!(
            reset.take_failure().as_deref(),
            Some("Audio reset failed: sink error")
        );

        reset.begin();
        let starting = audio_playback_status(AudioPlaybackState::Starting, None);
        reset.observe(false, true, Some(&starting), true);
        assert_eq!(
            reset.take_failure().as_deref(),
            Some("Audio reset failed: no audio buffers received")
        );
    }

    #[test]
    fn manual_reset_clears_pause_and_restarts_with_a_fresh_budget() {
        let now = Instant::now();
        let mut runtime = Runtime::new(ResolvedAudio {
            matcher: AudioMatcher::Node("node-a".into()),
            source: audio_source("node-a"),
        });
        runtime.started_at = now;
        runtime.paused = true;
        runtime.recovery_attempts = AUDIO_MAX_RETRIES;
        runtime.retry_at = Some(now + AUDIO_RETRY_DELAY);

        runtime.reset_playback(now);

        assert!(!runtime.paused);
        assert_eq!(runtime.recovery_attempts, 0);
        assert_eq!(runtime.retry_at, None);
        assert_eq!(runtime.started_at, now);
        assert_eq!(
            runtime.plan(None, false, now),
            Action::Start { retry: false }
        );
    }

    #[test]
    fn the_last_scheduled_retry_survives_a_slow_teardown() {
        let now = Instant::now();
        let mut runtime = Runtime::new(ResolvedAudio {
            matcher: AudioMatcher::Node("node-a".into()),
            source: audio_source("node-a"),
        });
        runtime.started_at = now;
        runtime.recovery_attempts = AUDIO_MAX_RETRIES;
        runtime.retry_at = Some(now);

        // The retry is due, but the old worker is still tearing down. Keep the
        // scheduled retry instead of consuming it without starting anything.
        assert_eq!(runtime.plan(None, true, now), Action::None);
        assert_eq!(runtime.retry_at, Some(now));

        // A later pass after the teardown finishes still performs it.
        assert_eq!(
            runtime.plan(None, false, now),
            Action::Start { retry: true }
        );
        assert!(runtime.retry_at.is_none());
    }

    #[test]
    fn connection_return_resets_exhausted_recovery() {
        let now = Instant::now();
        let mut runtime = Runtime::new(ResolvedAudio {
            matcher: AudioMatcher::Node("node-a".into()),
            source: audio_source("node-a"),
        });
        runtime.connection_generation = 1;
        runtime.recovery_attempts = AUDIO_MAX_RETRIES;
        runtime.started_at = now;

        assert!(runtime.note_connection(2, now + Duration::from_secs(1)));
        assert_eq!(runtime.recovery_attempts, 0);
        assert!(runtime.retry_at.is_none());

        // An identical returning source now has a clean budget and starts.
        assert_eq!(
            runtime.plan(None, false, now + Duration::from_secs(1)),
            Action::Start { retry: false }
        );

        // The same connection generation does not reset again.
        assert!(!runtime.note_connection(2, now + Duration::from_secs(1)));
    }

    #[test]
    fn audio_plan_stops_starts_and_defers_while_tearing_down() {
        let now = Instant::now();
        let mut runtime = Runtime::new(ResolvedAudio {
            matcher: AudioMatcher::Node("node-a".into()),
            source: audio_source("node-a"),
        });
        runtime.started_at = now;

        let playing = audio_playback_status(AudioPlaybackState::Playing, Some(now));
        assert_eq!(runtime.plan(Some(&playing), false, now), Action::None);
        assert_eq!(runtime.recovery_attempts, 0);

        let stalled = audio_playback_status(
            AudioPlaybackState::Playing,
            Some(now - Duration::from_secs(6)),
        );
        assert_eq!(runtime.plan(Some(&stalled), false, now), Action::Stop);
        assert_eq!(runtime.recovery_attempts, 1);
        let retry_at = runtime.retry_at.expect("retry scheduled");

        // Still tearing down: no start even after the retry deadline passes.
        assert_eq!(runtime.plan(None, true, retry_at), Action::None);
        // Teardown done: the scheduled retry starts.
        assert_eq!(
            runtime.plan(None, false, retry_at),
            Action::Start { retry: true }
        );

        // An expired retry on a clear teardown is reported as a restart.
        runtime.retry_at = Some(retry_at);
        assert_eq!(
            runtime.plan(None, false, retry_at),
            Action::Start { retry: true }
        );

        // With no retry scheduled, an idle source start is not a retry.
        runtime.retry_at = None;
        runtime.recovery_attempts = 0;
        assert_eq!(
            runtime.plan(None, false, retry_at),
            Action::Start { retry: false }
        );

        // The retry budget caps the cycle: the last failure only stops.
        let mut exhausted = Runtime::new(ResolvedAudio {
            matcher: AudioMatcher::Node("node-b".into()),
            source: audio_source("node-b"),
        });
        exhausted.recovery_attempts = AUDIO_MAX_RETRIES;
        exhausted.started_at = now;
        assert_eq!(exhausted.plan(Some(&stalled), false, now), Action::Stop);
        assert!(exhausted.retry_at.is_none());
    }

    #[test]
    fn audio_output_gate_clears_once_teardown_finishes() {
        let mut output = Output::new(None);
        assert!(!output.teardown_pending());
        let completion = AudioPlaybackCompletion::new();
        output = Output::Stopping(completion.clone());
        assert!(output.teardown_pending());
        assert!(!output.teardown_abandoned());

        // A timed-out teardown keeps the gate closed.
        completion.mark_abandoned();
        assert!(output.teardown_pending());
        assert!(output.teardown_abandoned());

        // Actual completion reopens it.
        completion.mark_finished();
        assert!(!output.teardown_pending());
    }

    #[test]
    fn audio_reconciliation_tracks_usb_identity_across_node_renames() {
        let matcher = AudioMatcher::Usb(UsbId {
            vendor_id: 0x345f,
            product_id: 0x2132,
        });
        let mut runtime = Runtime::new(ResolvedAudio {
            matcher: matcher.clone(),
            source: audio_source("node-a"),
        });

        let changed = runtime.reconcile(&[audio_source("node-a")]);
        assert!(!changed);
        assert_eq!(runtime.source.node_name, "node-a");
        assert!(runtime.source_present);

        let changed = runtime.reconcile(&[audio_source("node-b")]);
        assert!(changed);
        assert_eq!(runtime.source.node_name, "node-b");
        assert!(runtime.source_present);

        let changed = runtime.reconcile(&[]);
        assert!(changed);
        assert!(!runtime.source_present);

        let changed = runtime.reconcile(&[audio_source("node-b")]);
        assert!(changed);
        assert!(runtime.source_present);
        assert_eq!(runtime.source.node_name, "node-b");
    }

    #[test]
    fn audio_recovery_ignores_a_different_capture_type() {
        let resolved = resolve(
            &AudioSpec::Auto,
            Some(&capture_device()),
            &[audio_source("initial")],
        )
        .unwrap()
        .unwrap();
        let mut runtime = Runtime::new(resolved);
        assert!(runtime.reconcile(&[]));
        let mut different = audio_source("different");
        let usb = different.device.as_mut().unwrap();
        usb.vendor_id = Some("534d".into());
        usb.product_id = Some("2109".into());
        assert!(!runtime.reconcile(&[different]));
        assert!(!runtime.source_present);
        assert!(runtime.reconcile(&[audio_source("returned")]));
        assert!(runtime.source_present);
        assert_eq!(runtime.source.node_name, "returned");
    }

    #[test]
    fn audio_auto_pairs_with_capture_usb_identity_and_ignores_monitors() {
        let capture = capture_device();
        let source = audio_source("alsa_input.example");
        let mut monitor = audio_source("alsa_output.example.monitor");
        monitor.is_monitor = true;

        let selection = AudioSpec::Auto;
        let resolved = resolve(
            &selection,
            Some(&capture),
            &[monitor.clone(), source.clone()],
        )
        .unwrap()
        .unwrap();
        assert_eq!(resolved.source.node_name, "alsa_input.example");

        let error = resolve(&selection, Some(&capture), &[monitor]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);

        let non_usb = Device {
            usb: None,
            ..capture_device()
        };
        let error = resolve(&selection, Some(&non_usb), &[]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);

        let optional = AudioSpec::AutoOrNone;
        assert!(resolve(&optional, Some(&non_usb), &[]).unwrap().is_none());
    }

    #[test]
    fn audio_auto_rejects_ambiguous_usb_sources() {
        let capture = capture_device();
        let sources = [audio_source("alsa_input.a"), audio_source("alsa_input.b")];
        let selection = AudioSpec::Auto;
        let error = resolve(&selection, Some(&capture), &sources).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn explicit_selectors_work_without_video_or_usb_pairing() {
        let usb = audio_source("usb-source");
        let mut non_usb = audio_source("pci-source");
        non_usb.device = None;
        let mut monitor = non_usb.clone();
        monitor.node_name = "monitor-source".into();
        monitor.is_monitor = true;
        monitor.is_virtual = true;
        let sources = [usb, non_usb, monitor];
        for (spec, name) in [
            (
                AudioDeviceSpec::UsbId(UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                }),
                "usb-source",
            ),
            (AudioDeviceSpec::Node("usb-source".into()), "usb-source"),
            (AudioDeviceSpec::Node("pci-source".into()), "pci-source"),
            (
                AudioDeviceSpec::Node("monitor-source".into()),
                "monitor-source",
            ),
        ] {
            let resolved = resolve(&AudioSpec::Device(spec), None, &sources)
                .unwrap()
                .unwrap();
            assert_eq!(resolved.source.node_name, name);
        }
        let error = resolve(
            &AudioSpec::Device(AudioDeviceSpec::Node("missing".into())),
            None,
            &sources,
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn node_recovery_requires_the_exact_name_even_without_usb_identity() {
        let mut source = audio_source("pci-source");
        source.device = None;
        let mut runtime = Runtime::new(ResolvedAudio {
            matcher: AudioMatcher::Node(source.node_name.clone()),
            source: source.clone(),
        });
        runtime.toggle_pause();
        let now = Instant::now();
        assert!(runtime.reconcile(&[]));
        let mut renamed = source.clone();
        renamed.node_name = "other-pci-source".into();
        assert!(!runtime.reconcile(&[renamed]));
        assert!(!runtime.source_present);
        assert!(runtime.reconcile(&[source]));
        assert_eq!(
            runtime.led_status(None, now),
            (ui_status::AudioStatus::Paused, None)
        );
    }
}
