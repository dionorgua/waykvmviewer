//! Recovery policy for stalled playback and excessive corruption.

use crate::hardware::{SignalState, VideoMetadataState, VideoMetadataStatus};
use std::time::{Duration, Instant};
use wayland_video::{FrameState, PlaybackState, PlaybackStatus};

/// Allow the source to settle after HDMI absence without counting the earlier
/// no-signal buffers against it. A good frame cancels this grace period.
const SIGNAL_RETURN_GRACE: Duration = Duration::from_secs(3);
/// Require a sustained stall before treating it as a recoverable playback fault.
pub(super) const STALL_GRACE: Duration = Duration::from_secs(5);
/// Let the capture device settle between stopping and re-opening it.
const RESTART_SETTLE: Duration = Duration::from_secs(1);
/// Wake while waiting for capture rediscovery before a stall restart.
const REDISCOVERY_POLL: Duration = Duration::from_millis(100);
/// Sustained good frames cancel the restart budget for the next episode.
const HEALTHY_RESET: Duration = Duration::from_secs(30);
/// Maximum automatic stop/start attempts in one failure episode.
const MAX_RESTARTS: u8 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Reason {
    Corruption,
    Stall,
}

#[derive(Clone, Copy, Default)]
enum State {
    #[default]
    Monitoring,
    NoSignal,
    Settling(Instant),
    Stopping(Reason),
    RestartPending {
        reason: Reason,
        not_before: Instant,
    },
    /// The restart budget was exhausted. Playback is deliberately left running.
    Paused,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    None,
    WaitUntil(Instant),
    Stop(Reason),
    Restart(Reason),
}

pub(super) struct Recovery {
    state: State,
    attempts_left: u8,
    stalled_since: Option<Instant>,
    healthy_since: Option<Instant>,
}

impl Default for Recovery {
    fn default() -> Self {
        Self {
            state: State::Monitoring,
            attempts_left: MAX_RESTARTS,
            stalled_since: None,
            healthy_since: None,
        }
    }
}

impl Recovery {
    pub(super) fn update(
        &mut self,
        now: Instant,
        playback: Option<&PlaybackStatus>,
        metadata: &VideoMetadataStatus,
        restart_ready: bool,
        target_down_until: Option<Instant>,
    ) -> Action {
        let Some(playback) = playback else {
            // Starting a replacement clears the published status briefly.
            // Preserve the attempt budget across that gap.
            self.stalled_since = None;
            self.healthy_since = None;
            return Action::None;
        };
        let no_signal = metadata.state == VideoMetadataState::Ready
            && metadata
                .latest
                .is_some_and(|latest| latest.signal == SignalState::Absent);
        if playback.failure.is_some() {
            // Connection recovery owns this episode. Failed cleanup must not
            // open a replacement.
            self.abort();
            return Action::None;
        }

        self.track_health(now, playback);

        match self.state {
            State::Stopping(reason) => {
                if playback.state != PlaybackState::Stopped {
                    return Action::None;
                }
                self.state = State::RestartPending {
                    reason,
                    not_before: now + RESTART_SETTLE,
                };
                return Action::WaitUntil(now + RESTART_SETTLE);
            }
            State::RestartPending { reason, not_before } => {
                if playback.state != PlaybackState::Stopped {
                    return Action::None;
                }
                // Corruption restart waits for a confirmed signal to return.
                // A stall restart completes its attempt so playback is left
                // running even if the source disappears during teardown.
                if reason == Reason::Corruption && no_signal {
                    return Action::None;
                }
                if now < not_before {
                    return Action::WaitUntil(not_before);
                }
                if reason == Reason::Stall && !restart_ready {
                    return Action::WaitUntil(now + REDISCOVERY_POLL);
                }
                self.state = State::Monitoring;
                self.stalled_since = None;
                self.healthy_since = None;
                return Action::Restart(reason);
            }
            State::Paused => {
                if no_signal {
                    self.state = State::NoSignal;
                    self.stalled_since = None;
                }
                return Action::None;
            }
            _ => {}
        }

        if no_signal {
            if !matches!(self.state, State::NoSignal) {
                self.state = State::NoSignal;
                self.stalled_since = None;
                self.healthy_since = None;
            }
            return Action::None;
        }
        if matches!(self.state, State::NoSignal) {
            self.state = State::Settling(now + SIGNAL_RETURN_GRACE);
            self.attempts_left = MAX_RESTARTS;
            self.stalled_since = None;
        }
        if playback.frames == FrameState::Recent {
            self.state = State::Monitoring;
            self.stalled_since = None;
            return Action::None;
        }

        let corruption =
            playback.state == PlaybackState::Playing && playback.frames == FrameState::Corrupted;
        let stalled = matches!(
            playback.state,
            PlaybackState::WaitingForFirstFrame | PlaybackState::Playing
        ) && playback.frames == FrameState::Stalled;
        if !corruption && !stalled {
            self.stalled_since = None;
            return Action::None;
        }
        if let State::Settling(deadline) = self.state
            && now < deadline
        {
            return Action::WaitUntil(deadline);
        }
        if stalled {
            let since = *self.stalled_since.get_or_insert(now);
            let deadline = target_down_until.map_or(since + STALL_GRACE, |until| {
                (since + STALL_GRACE).max(until)
            });
            if now < deadline {
                return Action::WaitUntil(deadline);
            }
        }
        self.trigger(if stalled {
            Reason::Stall
        } else {
            Reason::Corruption
        })
    }

    /// Abandon the current episode and return to connection recovery.
    pub(super) fn abort(&mut self) {
        self.state = State::Monitoring;
        self.attempts_left = MAX_RESTARTS;
        self.stalled_since = None;
        self.healthy_since = None;
    }

    /// A capture identity or link change starts a fresh recovery budget.
    pub(super) fn rearmed(&mut self) {
        self.attempts_left = MAX_RESTARTS;
        self.stalled_since = None;
        if matches!(self.state, State::Paused) {
            self.state = State::Monitoring;
        }
    }

    fn trigger(&mut self, reason: Reason) -> Action {
        self.stalled_since = None;
        if self.attempts_left == 0 {
            self.state = State::Paused;
            log::info!(
                "Playback recovery paused after repeated {reason:?} restarts; leaving playback running"
            );
            return Action::None;
        }
        self.attempts_left -= 1;
        self.state = State::Stopping(reason);
        Action::Stop(reason)
    }

    fn track_health(&mut self, now: Instant, playback: &PlaybackStatus) {
        if !matches!(
            playback.state,
            PlaybackState::WaitingForFirstFrame | PlaybackState::Playing
        ) || playback.frames != FrameState::Recent
            || !matches!(self.state, State::Monitoring | State::Paused)
        {
            self.healthy_since = None;
            return;
        }
        let since = *self.healthy_since.get_or_insert(now);
        if now.saturating_duration_since(since) >= HEALTHY_RESET {
            self.attempts_left = MAX_RESTARTS;
            self.healthy_since = Some(now);
            if matches!(self.state, State::Paused) {
                self.state = State::Monitoring;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardware::VideoMetadata;
    use wayland_video::PlaybackFailure;

    fn playback(state: PlaybackState, frames: FrameState) -> PlaybackStatus {
        PlaybackStatus {
            state,
            frames,
            fps_hundredths: None,
            capture_dimensions: Some((1920, 1080)),
            capture_format: None,
            capture_frame_rate: None,
            path: None,
            hardware: None,
            attempt_failures: Vec::new(),
            failure: None,
        }
    }

    fn metadata(signal: SignalState) -> VideoMetadataStatus {
        VideoMetadataStatus {
            state: VideoMetadataState::Ready,
            latest: Some(VideoMetadata {
                signal,
                width: 0,
                height: 0,
                fps: 0.0,
                pixel_clock_mhz: 0.0,
                last_updated: Instant::now(),
            }),
        }
    }

    fn update(
        recovery: &mut Recovery,
        now: Instant,
        playback: &PlaybackStatus,
        metadata: &VideoMetadataStatus,
    ) -> Action {
        recovery.update(now, Some(playback), metadata, true, None)
    }

    #[test]
    fn no_signal_does_not_stop_capture_even_after_prolonged_failure() {
        let now = Instant::now();
        let metadata = metadata(SignalState::Absent);
        for frames in [FrameState::Corrupted, FrameState::Stalled] {
            let mut recovery = Recovery::default();
            let playback = playback(PlaybackState::Playing, frames);
            for elapsed in [0, 3, 30, 300] {
                assert_eq!(
                    update(
                        &mut recovery,
                        now + Duration::from_secs(elapsed),
                        &playback,
                        &metadata
                    ),
                    Action::None
                );
            }
        }
    }

    #[test]
    fn inactive_or_awaiting_playback_does_not_request_a_restart() {
        let now = Instant::now();
        let metadata = metadata(SignalState::Present);
        let mut recovery = Recovery::default();
        assert_eq!(
            recovery.update(now, None, &metadata, true, None),
            Action::None
        );
        for state in [
            PlaybackState::Starting,
            PlaybackState::Stopping,
            PlaybackState::Stopped,
        ] {
            for frames in [FrameState::Corrupted, FrameState::Stalled] {
                let playback = playback(state, frames);
                assert_eq!(
                    update(&mut recovery, now, &playback, &metadata),
                    Action::None
                );
            }
        }
        assert_eq!(
            update(
                &mut recovery,
                now,
                &playback(PlaybackState::WaitingForFirstFrame, FrameState::Corrupted),
                &metadata
            ),
            Action::None
        );
        assert_eq!(
            update(
                &mut recovery,
                now,
                &playback(PlaybackState::Playing, FrameState::Awaiting),
                &metadata
            ),
            Action::None
        );
    }

    #[test]
    fn corruption_requests_stop_once_and_restarts_after_settlement() {
        let now = Instant::now();
        let mut recovery = Recovery::default();
        let mut playback = playback(PlaybackState::Playing, FrameState::Corrupted);
        let metadata = metadata(SignalState::Present);
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::Stop(Reason::Corruption)
        );
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::None
        );
        playback.state = PlaybackState::Stopping;
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::None
        );
        playback.state = PlaybackState::Stopped;
        let ready = now + RESTART_SETTLE;
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::WaitUntil(ready)
        );
        assert_eq!(
            update(&mut recovery, ready, &playback, &metadata),
            Action::Restart(Reason::Corruption)
        );
        assert_eq!(
            update(&mut recovery, ready, &playback, &metadata),
            Action::None
        );
    }

    #[test]
    fn signal_return_has_one_fixed_grace_deadline_and_a_good_frame_cancels_it() {
        let now = Instant::now();
        let mut recovery = Recovery::default();
        let mut playback = playback(PlaybackState::Playing, FrameState::Corrupted);
        let absent = metadata(SignalState::Absent);
        let present = metadata(SignalState::Present);
        assert_eq!(update(&mut recovery, now, &playback, &absent), Action::None);
        let returned = now + Duration::from_secs(10);
        let deadline = returned + SIGNAL_RETURN_GRACE;
        for elapsed in [
            Duration::ZERO,
            Duration::from_secs(1),
            SIGNAL_RETURN_GRACE - Duration::from_nanos(1),
        ] {
            assert_eq!(
                update(&mut recovery, returned + elapsed, &playback, &present),
                Action::WaitUntil(deadline)
            );
        }
        playback.frames = FrameState::Recent;
        assert_eq!(
            update(&mut recovery, deadline, &playback, &present),
            Action::None
        );
        // A new excessive run after a good frame is no longer startup corruption.
        playback.frames = FrameState::Corrupted;
        assert_eq!(
            update(&mut recovery, deadline, &playback, &present),
            Action::Stop(Reason::Corruption)
        );
    }

    #[test]
    fn persistent_corruption_recovers_when_signal_return_grace_expires() {
        let now = Instant::now();
        let mut recovery = Recovery::default();
        let playback = playback(PlaybackState::Playing, FrameState::Corrupted);
        update(
            &mut recovery,
            now,
            &playback,
            &metadata(SignalState::Absent),
        );
        assert_eq!(
            update(
                &mut recovery,
                now,
                &playback,
                &metadata(SignalState::Present)
            ),
            Action::WaitUntil(now + SIGNAL_RETURN_GRACE)
        );
        assert_eq!(
            update(
                &mut recovery,
                now + SIGNAL_RETURN_GRACE,
                &playback,
                &metadata(SignalState::Present)
            ),
            Action::Stop(Reason::Corruption)
        );
    }

    #[test]
    fn missing_or_disconnected_metadata_and_unsupported_signal_do_not_disable_recovery() {
        let now = Instant::now();
        let playback = playback(PlaybackState::Playing, FrameState::Corrupted);
        let mut cases = vec![
            VideoMetadataStatus::default(),
            metadata(SignalState::Unsupported),
        ];
        for state in [
            VideoMetadataState::Closed,
            VideoMetadataState::Opening,
            VideoMetadataState::Failed,
            VideoMetadataState::Stopped,
        ] {
            let mut retained_absence = metadata(SignalState::Absent);
            retained_absence.state = state;
            cases.push(retained_absence);
        }
        for metadata in cases {
            let mut recovery = Recovery::default();
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::Stop(Reason::Corruption)
            );
            let mut recovery = Recovery::default();
            update(
                &mut recovery,
                now,
                &playback,
                &self::metadata(SignalState::Absent),
            );
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::WaitUntil(now + SIGNAL_RETURN_GRACE)
            );
            assert_eq!(
                update(
                    &mut recovery,
                    now + SIGNAL_RETURN_GRACE,
                    &playback,
                    &metadata
                ),
                Action::Stop(Reason::Corruption)
            );
        }
    }

    #[test]
    fn real_failures_during_stop_abort_the_episode() {
        let now = Instant::now();
        let metadata = metadata(SignalState::Present);
        for failure in [
            PlaybackFailure::CleanupFailed("cleanup failed".into()),
            PlaybackFailure::Disconnected("removed".into()),
            PlaybackFailure::Other("media error".into()),
        ] {
            let mut recovery = Recovery::default();
            let mut playback = playback(PlaybackState::Playing, FrameState::Corrupted);
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::Stop(Reason::Corruption)
            );
            playback.state = PlaybackState::Stopped;
            playback.failure = Some(failure);
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::None
            );
            // The failure handed control to connection recovery; a later
            // active stall starts a fresh stall episode.
            playback.failure = None;
            playback.state = PlaybackState::Playing;
            playback.frames = FrameState::Stalled;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::WaitUntil(now + STALL_GRACE)
            );
        }
    }

    #[test]
    fn signal_loss_during_corruption_teardown_defers_restart_until_it_returns() {
        let now = Instant::now();
        let mut recovery = Recovery::default();
        let mut playback = playback(PlaybackState::Playing, FrameState::Corrupted);
        assert_eq!(
            update(
                &mut recovery,
                now,
                &playback,
                &metadata(SignalState::Present)
            ),
            Action::Stop(Reason::Corruption)
        );
        playback.state = PlaybackState::Stopped;
        let ready = now + RESTART_SETTLE;
        assert_eq!(
            update(
                &mut recovery,
                now,
                &playback,
                &metadata(SignalState::Absent)
            ),
            Action::WaitUntil(ready)
        );
        assert_eq!(
            update(
                &mut recovery,
                ready,
                &playback,
                &metadata(SignalState::Absent)
            ),
            Action::None
        );
        assert_eq!(
            update(
                &mut recovery,
                ready,
                &playback,
                &metadata(SignalState::Present)
            ),
            Action::Restart(Reason::Corruption)
        );
    }

    #[test]
    fn stall_requires_a_sustained_grace_period_in_active_states() {
        let now = Instant::now();
        let metadata = metadata(SignalState::Present);
        for state in [PlaybackState::WaitingForFirstFrame, PlaybackState::Playing] {
            let mut recovery = Recovery::default();
            let playback = playback(state, FrameState::Stalled);
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::WaitUntil(now + STALL_GRACE)
            );
            assert_eq!(
                update(
                    &mut recovery,
                    now + STALL_GRACE - Duration::from_nanos(1),
                    &playback,
                    &metadata
                ),
                Action::WaitUntil(now + STALL_GRACE)
            );
            assert_eq!(
                update(&mut recovery, now + STALL_GRACE, &playback, &metadata),
                Action::Stop(Reason::Stall)
            );
        }
    }

    #[test]
    fn target_down_edge_extends_the_stall_deadline() {
        let now = Instant::now();
        let metadata = metadata(SignalState::Present);
        let mut recovery = Recovery::default();
        let playback = playback(PlaybackState::Playing, FrameState::Stalled);
        let target_down_until = now + Duration::from_secs(15);
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::WaitUntil(now + STALL_GRACE)
        );
        assert_eq!(
            recovery.update(
                now + STALL_GRACE,
                Some(&playback),
                &metadata,
                true,
                Some(target_down_until)
            ),
            Action::WaitUntil(target_down_until)
        );
        assert_eq!(
            recovery.update(
                target_down_until - Duration::from_nanos(1),
                Some(&playback),
                &metadata,
                true,
                Some(target_down_until)
            ),
            Action::WaitUntil(target_down_until)
        );
        assert_eq!(
            recovery.update(
                target_down_until,
                Some(&playback),
                &metadata,
                true,
                Some(target_down_until)
            ),
            Action::Stop(Reason::Stall)
        );
    }

    #[test]
    fn an_old_target_down_deadline_does_not_extend_stall_recovery() {
        let now = Instant::now();
        let metadata = metadata(SignalState::Present);
        let mut recovery = Recovery::default();
        let playback = playback(PlaybackState::Playing, FrameState::Stalled);
        let old = now + Duration::from_secs(1);
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::WaitUntil(now + STALL_GRACE)
        );
        assert_eq!(
            recovery.update(
                now + STALL_GRACE,
                Some(&playback),
                &metadata,
                true,
                Some(old)
            ),
            Action::Stop(Reason::Stall)
        );
    }

    #[test]
    fn no_signal_during_the_target_down_allowance_skips_the_restart() {
        let now = Instant::now();
        let present = metadata(SignalState::Present);
        let absent = metadata(SignalState::Absent);
        let mut recovery = Recovery::default();
        let playback = playback(PlaybackState::Playing, FrameState::Stalled);
        let target_down_until = now + Duration::from_secs(15);
        update(&mut recovery, now, &playback, &present);
        assert_eq!(
            recovery.update(
                now + STALL_GRACE,
                Some(&playback),
                &absent,
                true,
                Some(target_down_until)
            ),
            Action::None
        );
        assert_eq!(
            recovery.update(
                target_down_until,
                Some(&playback),
                &absent,
                true,
                Some(target_down_until)
            ),
            Action::None
        );
    }

    #[test]
    fn stall_without_usable_metadata_is_recoverable() {
        let now = Instant::now();
        let playback = playback(PlaybackState::Playing, FrameState::Stalled);
        let mut cases = vec![
            VideoMetadataStatus::default(),
            metadata(SignalState::Unsupported),
        ];
        for state in [
            VideoMetadataState::Closed,
            VideoMetadataState::Opening,
            VideoMetadataState::Failed,
            VideoMetadataState::Stopped,
        ] {
            let mut metadata = metadata(SignalState::Absent);
            metadata.state = state;
            cases.push(metadata);
        }
        for metadata in cases {
            let mut recovery = Recovery::default();
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::WaitUntil(now + STALL_GRACE)
            );
            assert_eq!(
                update(&mut recovery, now + STALL_GRACE, &playback, &metadata),
                Action::Stop(Reason::Stall)
            );
        }
    }

    #[test]
    fn stall_restart_waits_for_settlement_and_rediscovery() {
        let now = Instant::now();
        let mut recovery = Recovery::default();
        let mut playback = playback(PlaybackState::Playing, FrameState::Stalled);
        let metadata = metadata(SignalState::Present);
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::WaitUntil(now + STALL_GRACE)
        );
        assert_eq!(
            update(&mut recovery, now + STALL_GRACE, &playback, &metadata),
            Action::Stop(Reason::Stall)
        );
        playback.state = PlaybackState::Stopped;
        let ready = now + STALL_GRACE + RESTART_SETTLE;
        assert_eq!(
            update(&mut recovery, now + STALL_GRACE, &playback, &metadata),
            Action::WaitUntil(ready)
        );
        assert_eq!(
            recovery.update(ready, Some(&playback), &metadata, false, None),
            Action::WaitUntil(ready + REDISCOVERY_POLL)
        );
        assert_eq!(
            recovery.update(ready, Some(&playback), &metadata, true, None),
            Action::Restart(Reason::Stall)
        );
    }

    #[test]
    fn stall_restart_completes_even_when_signal_disappears_during_teardown() {
        let now = Instant::now();
        let mut recovery = Recovery::default();
        let mut playback = playback(PlaybackState::Playing, FrameState::Stalled);
        assert_eq!(
            update(
                &mut recovery,
                now,
                &playback,
                &metadata(SignalState::Present)
            ),
            Action::WaitUntil(now + STALL_GRACE)
        );
        assert_eq!(
            update(
                &mut recovery,
                now + STALL_GRACE,
                &playback,
                &metadata(SignalState::Present)
            ),
            Action::Stop(Reason::Stall)
        );
        playback.state = PlaybackState::Stopped;
        let ready = now + STALL_GRACE + RESTART_SETTLE;
        update(
            &mut recovery,
            now + STALL_GRACE,
            &playback,
            &metadata(SignalState::Absent),
        );
        assert_eq!(
            update(
                &mut recovery,
                ready,
                &playback,
                &metadata(SignalState::Absent)
            ),
            Action::Restart(Reason::Stall)
        );
    }

    #[test]
    fn stall_attempts_are_bounded_and_leave_playback_running() {
        let mut now = Instant::now();
        let metadata = metadata(SignalState::Present);
        let mut recovery = Recovery::default();
        let mut playback = playback(PlaybackState::Playing, FrameState::Stalled);
        for _ in 0..MAX_RESTARTS {
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::WaitUntil(now + STALL_GRACE)
            );
            now += STALL_GRACE;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::Stop(Reason::Stall)
            );
            playback.state = PlaybackState::Stopped;
            let ready = now + RESTART_SETTLE;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::WaitUntil(ready)
            );
            now = ready;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::Restart(Reason::Stall)
            );
            // Starting playback clears the published status briefly.
            assert_eq!(
                recovery.update(now, None, &metadata, true, None),
                Action::None
            );
            playback.state = PlaybackState::Playing;
            playback.frames = FrameState::Stalled;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::WaitUntil(now + STALL_GRACE)
            );
        }
        now += STALL_GRACE;
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::None
        );
        assert_eq!(playback.state, PlaybackState::Playing);
    }

    #[test]
    fn good_frames_rearm_the_restart_budget() {
        let mut now = Instant::now();
        let metadata = metadata(SignalState::Present);
        let mut recovery = Recovery::default();
        let mut playback = playback(PlaybackState::Playing, FrameState::Stalled);
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::WaitUntil(now + STALL_GRACE)
        );
        for _ in 0..MAX_RESTARTS {
            now += STALL_GRACE;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::Stop(Reason::Stall)
            );
            playback.state = PlaybackState::Stopped;
            let ready = now + RESTART_SETTLE;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::WaitUntil(ready)
            );
            now = ready;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::Restart(Reason::Stall)
            );
            playback.state = PlaybackState::Playing;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::WaitUntil(now + STALL_GRACE)
            );
        }
        now += STALL_GRACE;
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::None
        );

        playback.frames = FrameState::Recent;
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::None
        );
        now += HEALTHY_RESET;
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::None
        );

        playback.frames = FrameState::Stalled;
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::WaitUntil(now + STALL_GRACE)
        );
    }

    #[test]
    fn rearmed_starts_a_fresh_episode_after_the_budget_is_paused() {
        let mut now = Instant::now();
        let metadata = metadata(SignalState::Present);
        let mut recovery = Recovery::default();
        let mut playback = playback(PlaybackState::Playing, FrameState::Stalled);
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::WaitUntil(now + STALL_GRACE)
        );
        for _ in 0..=MAX_RESTARTS {
            now += STALL_GRACE;
            let action = update(&mut recovery, now, &playback, &metadata);
            if action == Action::None {
                break;
            }
            assert_eq!(action, Action::Stop(Reason::Stall));
            playback.state = PlaybackState::Stopped;
            let ready = now + RESTART_SETTLE;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::WaitUntil(ready)
            );
            now = ready;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::Restart(Reason::Stall)
            );
            playback.state = PlaybackState::Playing;
            assert_eq!(
                update(&mut recovery, now, &playback, &metadata),
                Action::WaitUntil(now + STALL_GRACE)
            );
        }
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::None
        );

        recovery.rearmed();
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::WaitUntil(now + STALL_GRACE)
        );
        now += STALL_GRACE;
        assert_eq!(
            update(&mut recovery, now, &playback, &metadata),
            Action::Stop(Reason::Stall)
        );
    }
}
