//! Presentation of live video status alongside the remaining preview fields.

use super::{
    preview,
    text::{Span, Tone},
};
use crate::hardware::{SignalState, VideoMetadata, VideoMetadataState, VideoMetadataStatus};
use wayland_video::{FrameState, PlaybackState, PlaybackStatus};

pub(super) fn lines(
    playback: Option<&PlaybackStatus>,
    metadata: &VideoMetadataStatus,
) -> [Vec<Span>; 3] {
    preview::status(
        &source_mode(metadata.latest.as_ref()),
        &clock(metadata.latest.as_ref()),
        video_tone(playback, metadata),
    )
}

pub(super) fn video_tone(
    playback: Option<&PlaybackStatus>,
    metadata: &VideoMetadataStatus,
) -> Tone {
    let Some(playback) = playback else {
        return Tone::Unavailable;
    };
    if playback.state != PlaybackState::Playing
        || playback.failure.is_some()
        || metadata.state != VideoMetadataState::Ready
    {
        return Tone::Unavailable;
    }
    match metadata.latest.map(|latest| latest.signal) {
        Some(SignalState::Present) if playback.frames == FrameState::Recent => Tone::Good,
        Some(SignalState::Present | SignalState::Absent) => Tone::Attention,
        Some(SignalState::Unsupported) => Tone::Unsupported,
        None => Tone::Unavailable,
    }
}

pub(super) fn no_signal(playback: Option<&PlaybackStatus>, metadata: &VideoMetadataStatus) -> bool {
    let Some(playback) = playback else {
        return true;
    };
    if playback.state != PlaybackState::Playing
        || playback.failure.is_some()
        || playback.frames != FrameState::Recent
    {
        return true;
    }
    // Missing/unsupported metadata does not obscure a working video stream.
    metadata.state == VideoMetadataState::Ready
        && metadata
            .latest
            .is_some_and(|reading| reading.signal == SignalState::Absent)
}

fn source_mode(metadata: Option<&VideoMetadata>) -> String {
    let Some(metadata) = metadata else {
        return "Unknown signal".into();
    };
    if metadata.signal == SignalState::Absent {
        return "No signal".into();
    }
    let dimensions = if metadata.width != 0 && metadata.height != 0 {
        format!("{}x{}", metadata.width, metadata.height)
    } else {
        "----x----".into()
    };
    format!("{dimensions} {}", rate(metadata.fps))
}

fn rate(value: f32) -> String {
    if value.is_finite() && value > 0.0 {
        format!("{value:.2}")
    } else {
        "--.--".into()
    }
}

fn clock(metadata: Option<&VideoMetadata>) -> String {
    format!(
        "{} MHz",
        rate(metadata.map_or(0.0, |metadata| metadata.pixel_clock_mhz))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn metadata() -> VideoMetadata {
        VideoMetadata {
            signal: SignalState::Present,
            width: 3840,
            height: 2160,
            fps: 120.0,
            pixel_clock_mhz: 594.0,
            last_updated: Instant::now(),
        }
    }

    fn ready_metadata() -> VideoMetadataStatus {
        VideoMetadataStatus {
            state: VideoMetadataState::Ready,
            latest: Some(metadata()),
        }
    }

    fn playing() -> PlaybackStatus {
        PlaybackStatus {
            state: PlaybackState::Playing,
            frames: FrameState::Recent,
            capture_dimensions: Some((1920, 1080)),
            failure: None,
        }
    }

    #[test]
    fn no_signal_overlay_tracks_absence_stall_failure_and_recovery() {
        let mut metadata = ready_metadata();
        let mut playback = playing();
        assert!(no_signal(None, &metadata));
        assert!(!no_signal(Some(&playback), &metadata));
        metadata.latest.as_mut().unwrap().signal = SignalState::Absent;
        assert!(no_signal(Some(&playback), &metadata));
        metadata.latest.as_mut().unwrap().signal = SignalState::Present;
        assert!(!no_signal(Some(&playback), &metadata));
        for frames in [FrameState::Awaiting, FrameState::Stalled] {
            playback.frames = frames;
            assert!(no_signal(Some(&playback), &metadata));
        }
        playback.frames = FrameState::Recent;
        assert!(!no_signal(Some(&playback), &metadata));
        for state in [
            PlaybackState::Starting,
            PlaybackState::Stopping,
            PlaybackState::Stopped,
        ] {
            playback.state = state;
            assert!(no_signal(Some(&playback), &metadata));
        }
        playback = playing();
        playback.failure = Some(wayland_video::PlaybackFailure::Disconnected(
            "removed".into(),
        ));
        assert!(no_signal(Some(&playback), &metadata));
    }

    #[test]
    fn missing_or_unsupported_metadata_does_not_cover_a_working_stream() {
        let playback = playing();
        let absent = VideoMetadata {
            signal: SignalState::Absent,
            ..metadata()
        };
        let mut metadata = ready_metadata();
        metadata.latest.as_mut().unwrap().signal = SignalState::Unsupported;
        assert!(!no_signal(Some(&playback), &metadata));
        metadata.latest = None;
        assert!(!no_signal(Some(&playback), &metadata));
        metadata.latest = Some(absent);
        for state in [
            VideoMetadataState::Closed,
            VideoMetadataState::Opening,
            VideoMetadataState::Failed,
            VideoMetadataState::Stopped,
        ] {
            metadata.state = state;
            assert!(!no_signal(Some(&playback), &metadata));
        }
    }

    #[test]
    fn video_is_green_only_with_signal_and_recent_frames() {
        let mut metadata = ready_metadata();
        let mut playback = playing();
        assert!(video_tone(Some(&playback), &metadata) == Tone::Good);
        for frames in [FrameState::Awaiting, FrameState::Stalled] {
            playback.frames = frames;
            assert!(video_tone(Some(&playback), &metadata) == Tone::Attention);
        }
        metadata.latest.as_mut().unwrap().signal = SignalState::Absent;
        for frames in [
            FrameState::Recent,
            FrameState::Awaiting,
            FrameState::Stalled,
        ] {
            playback.frames = frames;
            assert!(video_tone(Some(&playback), &metadata) == Tone::Attention);
        }
    }

    #[test]
    fn disconnected_or_unknown_states_override_retained_signal_and_frames() {
        let ready = ready_metadata();
        let mut playback = playing();
        assert!(video_tone(None, &ready) == Tone::Unavailable);
        for state in [
            PlaybackState::Starting,
            PlaybackState::Stopping,
            PlaybackState::Stopped,
        ] {
            playback.state = state;
            assert!(video_tone(Some(&playback), &ready) == Tone::Unavailable);
        }
        playback = playing();
        playback.failure = Some(wayland_video::PlaybackFailure::Disconnected(
            "removed".into(),
        ));
        assert!(video_tone(Some(&playback), &ready) == Tone::Unavailable);
        playback = playing();
        for state in [
            VideoMetadataState::Closed,
            VideoMetadataState::Opening,
            VideoMetadataState::Failed,
            VideoMetadataState::Stopped,
        ] {
            let metadata = VideoMetadataStatus {
                state,
                ..ready.clone()
            };
            assert!(video_tone(Some(&playback), &metadata) == Tone::Unavailable);
        }
        let mut metadata = ready;
        metadata.latest.as_mut().unwrap().signal = SignalState::Unsupported;
        assert!(video_tone(Some(&playback), &metadata) == Tone::Unsupported);
        playback.failure = Some(wayland_video::PlaybackFailure::Disconnected(
            "removed".into(),
        ));
        assert!(video_tone(Some(&playback), &metadata) == Tone::Unavailable);
        playback = playing();
        metadata.latest = None;
        assert!(video_tone(Some(&playback), &metadata) == Tone::Unavailable);
    }

    #[test]
    fn formats_hardware_values_and_distinguishes_absent_from_unknown() {
        let present = metadata();
        assert_eq!(source_mode(Some(&present)), "3840x2160 120.00");
        assert_eq!(clock(Some(&present)), "594.00 MHz");
        assert_eq!(source_mode(None), "Unknown signal");
        assert_eq!(clock(None), "--.-- MHz");
        assert_eq!(
            source_mode(Some(&VideoMetadata {
                signal: SignalState::Absent,
                ..present
            })),
            "No signal"
        );
        assert_eq!(
            source_mode(Some(&VideoMetadata {
                signal: SignalState::Unsupported,
                ..present
            })),
            "3840x2160 120.00"
        );
    }

    #[test]
    fn unavailable_fields_are_independent_and_never_displayed_as_zero() {
        for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let reading = VideoMetadata {
                fps: invalid,
                ..metadata()
            };
            assert_eq!(source_mode(Some(&reading)), "3840x2160 --.--");
            assert_eq!(clock(Some(&reading)), "594.00 MHz");
        }
        let reading = VideoMetadata {
            width: 0,
            pixel_clock_mhz: 0.0,
            ..metadata()
        };
        assert_eq!(source_mode(Some(&reading)), "----x---- 120.00");
        assert_eq!(clock(Some(&reading)), "--.-- MHz");
    }

    #[test]
    fn retained_values_stay_visible_and_only_changed_text_requires_redrawing() {
        let mut status = VideoMetadataStatus {
            state: VideoMetadataState::Ready,
            latest: Some(metadata()),
        };
        let initial = lines(None, &status);
        assert!(initial[0].is_empty());
        status.latest.as_mut().unwrap().last_updated += Duration::from_secs(1);
        assert!(initial == lines(None, &status));
        status.state = VideoMetadataState::Failed;
        assert!(initial == lines(None, &status));
        assert_eq!(source_mode(status.latest.as_ref()), "3840x2160 120.00");
        status.state = VideoMetadataState::Ready;
        status.latest.as_mut().unwrap().signal = SignalState::Absent;
        assert!(initial != lines(None, &status));
    }

    #[test]
    fn indicator_changes_redraw_without_adding_a_notification_line() {
        let metadata = ready_metadata();
        let mut playback = playing();
        let green = lines(Some(&playback), &metadata);
        playback.frames = FrameState::Stalled;
        let yellow = lines(Some(&playback), &metadata);
        assert!(green != yellow);
        assert!(green[0].is_empty() && yellow[0].is_empty());
        assert!(green[2] == yellow[2]);
        let disconnected = VideoMetadataStatus {
            state: VideoMetadataState::Failed,
            ..metadata
        };
        assert!(yellow != lines(Some(&playback), &disconnected));
    }
}
