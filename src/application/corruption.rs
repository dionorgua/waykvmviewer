//! Recovery policy for excessive corruption, separate from frame monitoring.

use crate::hardware::{SignalState, VideoMetadataState, VideoMetadataStatus};
use std::time::{Duration, Instant};
use wayland_video::{FrameState, PlaybackState, PlaybackStatus};

/// Allow the source to settle after HDMI absence without counting the earlier
/// no-signal buffers against it. A good frame cancels this grace period.
const SIGNAL_RETURN_GRACE: Duration = Duration::from_secs(3);

#[derive(Default)]
enum State {
    #[default]
    Monitoring,
    NoSignal,
    Settling(Instant),
    RestartPending,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Action {
    None,
    WaitUntil(Instant),
    Stop,
    Restart,
}

#[derive(Default)]
pub(super) struct Recovery {
    state: State,
}

impl Recovery {
    pub(super) fn update(
        &mut self,
        now: Instant,
        playback: Option<&PlaybackStatus>,
        metadata: &VideoMetadataStatus,
    ) -> Action {
        let Some(playback) = playback else {
            self.state = State::Monitoring;
            return Action::None;
        };
        let no_signal = metadata.state == VideoMetadataState::Ready
            && metadata
                .latest
                .is_some_and(|latest| latest.signal == SignalState::Absent);
        if matches!(self.state, State::RestartPending) {
            if playback.state == PlaybackState::Stopped {
                if playback.failure.is_some() {
                    // Transport failures use discovery; failed cleanup must not
                    // open a replacement. Neither is a corruption-only restart.
                    self.state = State::Monitoring;
                } else if !no_signal {
                    self.state = State::Monitoring;
                    return Action::Restart;
                }
            }
            return Action::None;
        }
        if playback.failure.is_some() {
            self.state = State::Monitoring;
            return Action::None;
        }
        if no_signal {
            self.state = State::NoSignal;
            return Action::None;
        }
        if playback.state != PlaybackState::Playing {
            return Action::None;
        }
        if matches!(self.state, State::NoSignal) {
            self.state = State::Settling(now + SIGNAL_RETURN_GRACE);
        }
        if playback.frames == FrameState::Recent {
            self.state = State::Monitoring;
        }
        if playback.frames != FrameState::Corrupted {
            return Action::None;
        }
        if let State::Settling(deadline) = self.state
            && now < deadline
        {
            return Action::WaitUntil(deadline);
        }
        self.state = State::RestartPending;
        Action::Stop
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

    #[test]
    fn no_signal_does_not_stop_capture_even_after_prolonged_corruption() {
        let now = Instant::now();
        let mut recovery = Recovery::default();
        let playback = playback(PlaybackState::Playing, FrameState::Corrupted);
        let metadata = metadata(SignalState::Absent);
        for elapsed in [0, 3, 30, 300] {
            assert_eq!(
                recovery.update(
                    now + Duration::from_secs(elapsed),
                    Some(&playback),
                    &metadata
                ),
                Action::None
            );
        }
    }

    #[test]
    fn missing_frames_or_inactive_playback_alone_do_not_request_a_restart() {
        let now = Instant::now();
        let metadata = metadata(SignalState::Present);
        let mut recovery = Recovery::default();
        assert_eq!(recovery.update(now, None, &metadata), Action::None);
        for state in [
            PlaybackState::Starting,
            PlaybackState::WaitingForFirstFrame,
            PlaybackState::Stopping,
            PlaybackState::Stopped,
        ] {
            let playback = playback(state, FrameState::Corrupted);
            assert_eq!(
                recovery.update(now, Some(&playback), &metadata),
                Action::None
            );
        }
        for frames in [
            FrameState::Awaiting,
            FrameState::Recent,
            FrameState::Stalled,
        ] {
            let playback = playback(PlaybackState::Playing, frames);
            assert_eq!(
                recovery.update(now, Some(&playback), &metadata),
                Action::None
            );
        }
    }

    #[test]
    fn corruption_requests_stop_once_and_restarts_only_after_successful_cleanup() {
        let now = Instant::now();
        let mut recovery = Recovery::default();
        let mut playback = playback(PlaybackState::Playing, FrameState::Corrupted);
        let metadata = metadata(SignalState::Present);
        assert_eq!(
            recovery.update(now, Some(&playback), &metadata),
            Action::Stop
        );
        assert_eq!(
            recovery.update(now, Some(&playback), &metadata),
            Action::None
        );
        playback.state = PlaybackState::Stopping;
        assert_eq!(
            recovery.update(now, Some(&playback), &metadata),
            Action::None
        );
        playback.state = PlaybackState::Stopped;
        assert_eq!(
            recovery.update(now, Some(&playback), &metadata),
            Action::Restart
        );
        assert_eq!(
            recovery.update(now, Some(&playback), &metadata),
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
        assert_eq!(recovery.update(now, Some(&playback), &absent), Action::None);
        let returned = now + Duration::from_secs(10);
        let deadline = returned + SIGNAL_RETURN_GRACE;
        for elapsed in [
            Duration::ZERO,
            Duration::from_secs(1),
            SIGNAL_RETURN_GRACE - Duration::from_nanos(1),
        ] {
            assert_eq!(
                recovery.update(returned + elapsed, Some(&playback), &present),
                Action::WaitUntil(deadline)
            );
        }
        playback.frames = FrameState::Recent;
        assert_eq!(
            recovery.update(deadline, Some(&playback), &present),
            Action::None
        );
        // A new excessive run after a good frame is no longer startup corruption.
        playback.frames = FrameState::Corrupted;
        assert_eq!(
            recovery.update(deadline, Some(&playback), &present),
            Action::Stop
        );
    }

    #[test]
    fn persistent_corruption_recovers_when_signal_return_grace_expires() {
        let now = Instant::now();
        let mut recovery = Recovery::default();
        let playback = playback(PlaybackState::Playing, FrameState::Corrupted);
        recovery.update(now, Some(&playback), &metadata(SignalState::Absent));
        assert_eq!(
            recovery.update(now, Some(&playback), &metadata(SignalState::Present)),
            Action::WaitUntil(now + SIGNAL_RETURN_GRACE)
        );
        assert_eq!(
            recovery.update(
                now + SIGNAL_RETURN_GRACE,
                Some(&playback),
                &metadata(SignalState::Present)
            ),
            Action::Stop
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
            assert_eq!(
                Recovery::default().update(now, Some(&playback), &metadata),
                Action::Stop
            );
            let mut recovery = Recovery::default();
            recovery.update(now, Some(&playback), &self::metadata(SignalState::Absent));
            assert_eq!(
                recovery.update(now, Some(&playback), &metadata),
                Action::WaitUntil(now + SIGNAL_RETURN_GRACE)
            );
            assert_eq!(
                recovery.update(now + SIGNAL_RETURN_GRACE, Some(&playback), &metadata),
                Action::Stop
            );
        }
    }

    #[test]
    fn real_failures_during_stop_do_not_trigger_a_corruption_restart() {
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
                recovery.update(now, Some(&playback), &metadata),
                Action::Stop
            );
            playback.state = PlaybackState::Stopped;
            playback.failure = Some(failure);
            assert_eq!(
                recovery.update(now, Some(&playback), &metadata),
                Action::None
            );
        }
    }

    #[test]
    fn signal_loss_during_teardown_defers_restart_until_it_returns() {
        let now = Instant::now();
        let mut recovery = Recovery::default();
        let mut playback = playback(PlaybackState::Playing, FrameState::Corrupted);
        assert_eq!(
            recovery.update(now, Some(&playback), &metadata(SignalState::Present)),
            Action::Stop
        );
        playback.state = PlaybackState::Stopped;
        assert_eq!(
            recovery.update(now, Some(&playback), &metadata(SignalState::Absent)),
            Action::None
        );
        assert_eq!(
            recovery.update(now, Some(&playback), &metadata(SignalState::Present)),
            Action::Restart
        );
    }
}
