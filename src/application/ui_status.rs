//! Application state for presentation, independent of rendering and transport.

use super::actions::ActionMenu;
use crate::hardware::hid_connection::KeyboardLeds;
use crate::hardware::{SignalState, VideoMetadataState, VideoMetadataStatus};
use crate::hid_key::HidKey;
use crate::video_geometry::{NormalizedRect, Viewport};
use std::{io, sync::Arc};
use wayland_video::{FrameState, PlaybackFailure, PlaybackState, PlaybackStatus};

/// Currently implemented status fields. Other indicators remain placeholders
/// until their device/input state is connected to application control.
#[derive(Clone, Debug, PartialEq)]
pub struct UiStatus {
    pub video: VideoStatus,
    pub host: HostStatus,
    pub target: TargetStatus,
    /// UVC capture USB link, independent of playback readiness.
    pub usb: UsbStatus,
    /// Latest recovery scan found exactly one capture endpoint.
    pub capture_present: bool,
    pub scaler: Option<ScalerStatus>,
    pub audio: Option<AudioStatus>,
    pub video_problem: Option<VideoProblem>,
    pub source: SourceStatus,
    /// Measured good-buffer rate at the capture sink, in hundredths of FPS.
    pub capture_fps_hundredths: Option<u32>,
    pub keyboard: KeyboardStatus,
    pub keyboard_leds: KeyboardLedsStatus,
    pub mouse: MouseStatus,
    pub menu: Option<Arc<ActionMenu>>,
    pub input_mode: InputModeStatus,
    pub input_suspended: bool,
    pub jiggler_enabled: bool,
    pub show_local_mouse_cursor: bool,
    pub show_abs_mouse_area: bool,
    /// Zoom controls are visible and pointer input pans/zooms the view.
    pub zoom_controls: bool,
    /// Presentation-only magnified view; capture and screenshots stay full frame.
    pub viewport: Viewport,
    pub region_selection: Option<RegionSelectionStatus>,
    pub osd: OsdStatus,
}

impl Default for UiStatus {
    fn default() -> Self {
        Self {
            video: VideoStatus::Unavailable,
            host: HostStatus::Unsupported,
            target: TargetStatus::Unsupported,
            usb: UsbStatus::Unsupported,
            capture_present: false,
            scaler: None,
            audio: None,
            video_problem: Some(VideoProblem::CaptureUnavailable),
            source: SourceStatus::Unavailable,
            capture_fps_hundredths: None,
            keyboard: KeyboardStatus::Unsupported,
            keyboard_leds: KeyboardLedsStatus::Unsupported,
            mouse: MouseStatus::Unsupported,
            menu: None,
            input_mode: InputModeStatus::Unavailable(InputMode::Absolute),
            input_suspended: false,
            jiggler_enabled: false,
            show_local_mouse_cursor: false,
            show_abs_mouse_area: false,
            zoom_controls: false,
            viewport: Viewport::fit(),
            region_selection: None,
            osd: OsdStatus::default(),
        }
    }
}

/// Active keyboard focus within a region selection overlay.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionFocus {
    TopLeft,
    BottomRight,
    Move,
}

/// Mouse-resizable corner or edge handle on a region selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionHandle {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

/// Active region selection presentation state for the UI overlay.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RegionSelectionStatus {
    /// RGB accent color (`0xRRGGBB`).
    pub accent: u32,
    pub rect: Option<NormalizedRect>,
    /// Highlighted handle/corner while a selector dialog is active.
    pub focus: Option<SelectionFocus>,
    /// Corner or edge under the mouse pointer, or being dragged.
    pub pointer_handle: Option<SelectionHandle>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsdStatus {
    pub visible: bool,
    pub show_details: bool,
    pub message: Option<String>,
}

impl Default for OsdStatus {
    fn default() -> Self {
        Self {
            visible: true,
            show_details: false,
            message: None,
        }
    }
}

/// Selected mode; native capture/forwarding readiness is tracked separately.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InputMode {
    #[default]
    Absolute,
    Relative,
}

/// Selected mode with forwarding/capture availability resolved by control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputModeStatus {
    Unavailable(InputMode),
    Available(InputMode),
}

impl InputMode {
    pub(super) fn toggle(&mut self) {
        *self = match self {
            Self::Absolute => Self::Relative,
            Self::Relative => Self::Absolute,
        };
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MouseStatus {
    #[default]
    Unsupported,
    Unavailable,
    /// Last submitted absolute position in source pixels, not TARGET feedback.
    Absolute {
        x: u32,
        y: u32,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum KeyboardStatus {
    #[default]
    Unsupported,
    Unfocused,
    Focused(Vec<HidKey>),
}

/// Availability is resolved by application control, not the frontend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum KeyboardLedsStatus {
    #[default]
    Unsupported,
    Unavailable,
    Available(KeyboardLeds),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum VideoStatus {
    Receiving,
    NoSignal,
    WaitingForFrames,
    #[default]
    Unavailable,
    Unknown,
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum HostStatus {
    Connected,
    Muted,
    Unavailable,
    #[default]
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TargetStatus {
    /// Controller-reported enumeration, not proof of live presence or delivery.
    ReportedPresent,
    Unavailable,
    #[default]
    Unsupported,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioStatus {
    /// No source or playback failure.
    Unavailable,
    /// Source present but buffers are not arriving yet.
    Waiting,
    /// Source present and buffers are arriving.
    Playing,
    /// Source present and the user has paused playback.
    Paused,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbGeneration {
    Usb2,
    Usb3,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UsbStatus {
    #[default]
    Unsupported,
    Unavailable,
    Unknown,
    BelowPreferred(UsbGeneration),
    Sufficient(UsbGeneration),
}

impl UsbStatus {
    pub(super) fn from_speed(speed_kbps: Option<u32>, preferred_kbps: u32) -> Self {
        let Some(speed) = speed_kbps.filter(|speed| *speed > 0) else {
            return Self::Unknown;
        };
        // Link generation is independent of a backend's preferred bandwidth.
        let generation = if speed >= 5_000_000 {
            UsbGeneration::Usb3
        } else {
            UsbGeneration::Usb2
        };
        if speed < preferred_kbps {
            Self::BelowPreferred(generation)
        } else {
            Self::Sufficient(generation)
        }
    }
}

/// Independent of the indicator: missing metadata must not cover working video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoProblem {
    NoSignal,
    /// Playback is active but no recent frames are arriving.
    NoFrames,
    ScalerOutputMissing,
    CaptureUnavailable,
    /// A capture endpoint is present but no advertised mode matches the rules.
    NoMatchingMode,
    /// A mode was selected but playback failed to start or exhaust its paths.
    PlaybackFailed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScalerConnection {
    Connecting,
    Ready,
    Degraded,
    Disconnected,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScalerStatus {
    pub connection: ScalerConnection,
    pub model: String,
    pub input: Option<String>,
}

impl ScalerStatus {
    /// Shared appearance key for rendering and OSD visibility. Opening and
    /// disconnected states both show red SCALER without a retained input.
    pub(crate) fn indicator(&self) -> (ScalerConnection, Option<&str>) {
        match self.connection {
            ScalerConnection::Connecting | ScalerConnection::Disconnected => {
                (ScalerConnection::Disconnected, None)
            }
            connection => {
                let input = self.input.as_deref().map(|input| match input {
                    // Compact label for the shared RGB/component connector.
                    "RGB/R-Y,Y,B-Y" => "RGB",
                    input => input.strip_prefix("Input ").unwrap_or(input),
                });
                (connection, input)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Default)]
pub enum SourceStatus {
    #[default]
    Unavailable,
    NoSignal,
    Available {
        /// Zero denotes unavailable dimensions; width and height are a pair.
        width: u16,
        height: u16,
        /// Zero denotes an unavailable rate or clock.
        fps: f32,
        pixel_clock_mhz: f32,
    },
}

impl UiStatus {
    /// Derive presentation state from cached facts, without I/O. Backend state
    /// and sample timestamps stay outside the snapshot sent to a frontend.
    pub fn from_video(playback: Option<&PlaybackStatus>, metadata: &VideoMetadataStatus) -> Self {
        Self {
            video: video_status(playback, metadata),
            host: HostStatus::Unsupported,
            target: TargetStatus::Unsupported,
            usb: UsbStatus::Unsupported,
            capture_present: false,
            scaler: None,
            audio: None,
            video_problem: video_problem(playback, metadata),
            source: source_status(playback, metadata),
            capture_fps_hundredths: playback
                .filter(|playback| playback_available(playback))
                .and_then(|playback| playback.fps_hundredths),
            keyboard: KeyboardStatus::Unsupported,
            keyboard_leds: KeyboardLedsStatus::Unsupported,
            mouse: MouseStatus::Unsupported,
            menu: None,
            input_mode: InputModeStatus::Unavailable(InputMode::Absolute),
            input_suspended: false,
            jiggler_enabled: false,
            show_local_mouse_cursor: false,
            show_abs_mouse_area: false,
            zoom_controls: false,
            viewport: Viewport::fit(),
            region_selection: None,
            osd: OsdStatus::default(),
        }
    }

    /// Refine the generic capture-unavailable overlay using the latest recovery
    /// scan and selected capture mode. `capture_present` must already be current.
    pub(super) fn resolve_capture_problem(&mut self, playback: Option<&PlaybackStatus>) {
        if self.video_problem != Some(VideoProblem::CaptureUnavailable) || !self.capture_present {
            return;
        }
        let Some(failure) = playback.and_then(|playback| playback.failure.as_ref()) else {
            return;
        };
        let selected_mode = playback.is_some_and(|playback| playback.capture_dimensions.is_some());
        if selected_mode && matches!(failure, PlaybackFailure::Startup { .. }) {
            self.video_problem = Some(VideoProblem::PlaybackFailed);
        } else if matches!(
            failure,
            PlaybackFailure::Startup {
                kind: io::ErrorKind::Unsupported,
                ..
            }
        ) {
            self.video_problem = Some(VideoProblem::NoMatchingMode);
        }
    }
}

pub(super) fn playback_available(playback: &PlaybackStatus) -> bool {
    matches!(
        playback.state,
        PlaybackState::WaitingForFirstFrame | PlaybackState::Playing
    ) && playback.failure.is_none()
}

fn video_status(playback: Option<&PlaybackStatus>, metadata: &VideoMetadataStatus) -> VideoStatus {
    let Some(playback) = playback else {
        return VideoStatus::Unavailable;
    };
    if !playback_available(playback) {
        return VideoStatus::Unavailable;
    }
    if metadata.state != VideoMetadataState::Ready {
        return if playback.frames == FrameState::Recent {
            VideoStatus::Receiving
        } else {
            VideoStatus::WaitingForFrames
        };
    }
    match metadata.latest.map(|latest| latest.signal) {
        Some(SignalState::Present) if playback.frames == FrameState::Recent => {
            VideoStatus::Receiving
        }
        Some(SignalState::Present) => VideoStatus::WaitingForFrames,
        Some(SignalState::Absent) => VideoStatus::NoSignal,
        Some(SignalState::Unsupported) => VideoStatus::Unsupported,
        None => VideoStatus::Unknown,
    }
}

fn video_problem(
    playback: Option<&PlaybackStatus>,
    metadata: &VideoMetadataStatus,
) -> Option<VideoProblem> {
    let Some(playback) = playback else {
        return Some(VideoProblem::CaptureUnavailable);
    };
    if !playback_available(playback) {
        return Some(VideoProblem::CaptureUnavailable);
    }
    if metadata.state == VideoMetadataState::Ready
        && metadata
            .latest
            .is_some_and(|reading| reading.signal == SignalState::Absent)
    {
        return Some(VideoProblem::NoSignal);
    }
    (playback.frames != FrameState::Recent).then_some(VideoProblem::NoFrames)
}

fn source_status(
    playback: Option<&PlaybackStatus>,
    metadata: &VideoMetadataStatus,
) -> SourceStatus {
    let Some(reading) = metadata.latest.as_ref().filter(|_| {
        metadata.state == VideoMetadataState::Ready && playback.is_some_and(playback_available)
    }) else {
        return SourceStatus::Unavailable;
    };
    if reading.signal == SignalState::Absent {
        return SourceStatus::NoSignal;
    }
    SourceStatus::from_timing(reading)
}

impl SourceStatus {
    /// Format retained timing independently of signal/connection freshness.
    pub(super) fn from_timing(reading: &crate::hardware::VideoMetadata) -> Self {
        let (width, height) = if reading.width != 0 && reading.height != 0 {
            (reading.width, reading.height)
        } else {
            (0, 0)
        };
        Self::Available {
            width,
            height,
            fps: available_rate(reading.fps),
            pixel_clock_mhz: available_rate(reading.pixel_clock_mhz),
        }
    }
}

fn available_rate(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        0.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usb_speed_grade_uses_backend_preference_independently_of_generation() {
        use UsbGeneration::{Usb2, Usb3};
        for (speed, preferred, expected) in [
            (Some(480_000), 5_000_000, UsbStatus::BelowPreferred(Usb2)),
            (Some(5_000_000), 5_000_000, UsbStatus::Sufficient(Usb3)),
            (Some(10_000_000), 5_000_000, UsbStatus::Sufficient(Usb3)),
            (Some(480_000), 480_000, UsbStatus::Sufficient(Usb2)),
            (Some(5_000_000), 10_000_000, UsbStatus::BelowPreferred(Usb3)),
            (None, 5_000_000, UsbStatus::Unknown),
            (Some(0), 5_000_000, UsbStatus::Unknown),
        ] {
            assert_eq!(UsbStatus::from_speed(speed, preferred), expected);
        }
    }
    use crate::hardware::VideoMetadata;
    use std::io;
    use std::time::{Duration, Instant};
    use wayland_video::PlaybackFailure;

    fn metadata() -> VideoMetadataStatus {
        VideoMetadataStatus {
            state: VideoMetadataState::Ready,
            latest: Some(VideoMetadata {
                signal: SignalState::Present,
                width: 3840,
                height: 2160,
                fps: 120.0,
                pixel_clock_mhz: 594.0,
                last_updated: Instant::now(),
            }),
        }
    }

    fn playing() -> PlaybackStatus {
        PlaybackStatus {
            state: PlaybackState::Playing,
            frames: FrameState::Recent,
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

    fn startup_failure(selected_mode: bool, kind: io::ErrorKind) -> PlaybackStatus {
        PlaybackStatus {
            state: PlaybackState::Stopped,
            frames: FrameState::Awaiting,
            capture_dimensions: selected_mode.then_some((1920, 1080)),
            failure: Some(PlaybackFailure::Startup {
                kind,
                message: "startup failed".into(),
            }),
            ..playing()
        }
    }

    #[test]
    fn capture_problem_separates_missing_device_missing_mode_and_playback_failure() {
        let metadata = metadata();

        // A present device without a matching mode.
        let missing_mode = startup_failure(false, io::ErrorKind::Unsupported);
        let mut status = UiStatus::from_video(Some(&missing_mode), &metadata);
        assert_eq!(status.video_problem, Some(VideoProblem::CaptureUnavailable));
        status.capture_present = true;
        status.resolve_capture_problem(Some(&missing_mode));
        assert_eq!(status.video_problem, Some(VideoProblem::NoMatchingMode));

        // A selected mode that failed to start.
        let playback_failed = startup_failure(true, io::ErrorKind::Other);
        let mut status = UiStatus::from_video(Some(&playback_failed), &metadata);
        status.capture_present = true;
        status.resolve_capture_problem(Some(&playback_failed));
        assert_eq!(status.video_problem, Some(VideoProblem::PlaybackFailed));

        // A retained selected mode does not outrank an absent capture endpoint.
        let mut status = UiStatus::from_video(Some(&playback_failed), &metadata);
        status.capture_present = false;
        status.resolve_capture_problem(Some(&playback_failed));
        assert_eq!(status.video_problem, Some(VideoProblem::CaptureUnavailable));

        // Other startup failures still read as waiting for a usable device.
        let other_startup = startup_failure(false, io::ErrorKind::Other);
        let mut status = UiStatus::from_video(Some(&other_startup), &metadata);
        status.capture_present = true;
        status.resolve_capture_problem(Some(&other_startup));
        assert_eq!(status.video_problem, Some(VideoProblem::CaptureUnavailable));

        // Mid-stream failures are not startup failures.
        let mid_stream = PlaybackStatus {
            failure: Some(PlaybackFailure::Disconnected("removed".into())),
            ..playback_failed
        };
        let mut status = UiStatus::from_video(Some(&mid_stream), &metadata);
        status.capture_present = true;
        status.resolve_capture_problem(Some(&mid_stream));
        assert_eq!(status.video_problem, Some(VideoProblem::CaptureUnavailable));

        // Signal/scaler overlays are preserved.
        let mut status = UiStatus::from_video(Some(&missing_mode), &metadata);
        status.capture_present = true;
        status.video_problem = Some(VideoProblem::NoSignal);
        status.resolve_capture_problem(Some(&missing_mode));
        assert_eq!(status.video_problem, Some(VideoProblem::NoSignal));
    }

    #[test]
    fn measured_capture_rate_is_independent_of_metadata_and_clears_when_unavailable() {
        let metadata = VideoMetadataStatus::default();
        let mut playback = playing();
        playback.fps_hundredths = Some(5994);
        assert_eq!(
            UiStatus::from_video(Some(&playback), &metadata).capture_fps_hundredths,
            Some(5994)
        );
        playback.fps_hundredths = Some(0);
        assert_eq!(
            UiStatus::from_video(Some(&playback), &metadata).capture_fps_hundredths,
            Some(0)
        );
        playback.state = PlaybackState::Stopped;
        assert_eq!(
            UiStatus::from_video(Some(&playback), &metadata).capture_fps_hundredths,
            None
        );
        assert_eq!(
            UiStatus::from_video(None, &metadata).capture_fps_hundredths,
            None
        );
    }

    #[test]
    fn waiting_for_first_frame_shows_no_frames_and_retains_available_timing() {
        let metadata = metadata();
        let mut playback = playing();
        let source = UiStatus::from_video(Some(&playback), &metadata).source;
        playback.state = PlaybackState::WaitingForFirstFrame;
        for frames in [FrameState::Awaiting, FrameState::Stalled] {
            playback.frames = frames;
            let status = UiStatus::from_video(Some(&playback), &metadata);
            assert_eq!(status.video, VideoStatus::WaitingForFrames);
            assert_eq!(status.video_problem, Some(VideoProblem::NoFrames));
            assert_eq!(status.source, source);
        }
    }

    #[test]
    fn initialized_playback_states_have_identical_presentation() {
        let mut metadata = metadata();
        let mut playback = playing();
        for metadata_state in [
            VideoMetadataState::Ready,
            VideoMetadataState::Opening,
            VideoMetadataState::Failed,
        ] {
            metadata.state = metadata_state;
            for signal in [
                SignalState::Present,
                SignalState::Absent,
                SignalState::Unsupported,
            ] {
                metadata.latest.as_mut().unwrap().signal = signal;
                for frames in [
                    FrameState::Awaiting,
                    FrameState::Recent,
                    FrameState::Stalled,
                    FrameState::Corrupted,
                ] {
                    playback.frames = frames;
                    for failure in [None, Some(PlaybackFailure::Disconnected("removed".into()))] {
                        playback.failure = failure;
                        playback.state = PlaybackState::Playing;
                        let expected = UiStatus::from_video(Some(&playback), &metadata);
                        playback.state = PlaybackState::WaitingForFirstFrame;
                        assert_eq!(UiStatus::from_video(Some(&playback), &metadata), expected);
                    }
                }
            }
        }
    }

    #[test]
    fn receiving_requires_connected_metadata_signal_and_recent_frames() {
        let mut metadata = metadata();
        let mut playback = playing();
        let initial = UiStatus::from_video(Some(&playback), &metadata);
        assert_eq!(initial.video, VideoStatus::Receiving);
        assert_eq!(initial.video_problem, None);
        assert_eq!(
            initial.source,
            SourceStatus::Available {
                width: 3840,
                height: 2160,
                fps: 120.0,
                pixel_clock_mhz: 594.0,
            }
        );
        for frames in [
            FrameState::Awaiting,
            FrameState::Stalled,
            FrameState::Corrupted,
        ] {
            playback.frames = frames;
            let status = UiStatus::from_video(Some(&playback), &metadata);
            assert_eq!(status.video, VideoStatus::WaitingForFrames);
            assert_eq!(status.video_problem, Some(VideoProblem::NoFrames));
            assert_eq!(status.source, initial.source);
        }
        metadata.latest.as_mut().unwrap().signal = SignalState::Absent;
        for frames in [
            FrameState::Recent,
            FrameState::Awaiting,
            FrameState::Stalled,
            FrameState::Corrupted,
        ] {
            playback.frames = frames;
            let status = UiStatus::from_video(Some(&playback), &metadata);
            assert_eq!(status.video, VideoStatus::NoSignal);
            assert_eq!(status.video_problem, Some(VideoProblem::NoSignal));
            assert_eq!(status.source, SourceStatus::NoSignal);
        }
        playback = playing();
        metadata.latest.as_mut().unwrap().signal = SignalState::Present;
        assert_eq!(UiStatus::from_video(Some(&playback), &metadata), initial);
    }

    #[test]
    fn playback_unavailability_overrides_retained_signal_and_measurements() {
        let mut metadata = metadata();
        let mut playback = playing();
        let unavailable = UiStatus::from_video(None, &metadata);
        assert_eq!(UiStatus::default(), unavailable);
        assert_eq!(unavailable.video, VideoStatus::Unavailable);
        assert_eq!(unavailable.source, SourceStatus::Unavailable);
        assert_eq!(
            unavailable.video_problem,
            Some(VideoProblem::CaptureUnavailable)
        );
        for state in [
            PlaybackState::Starting,
            PlaybackState::Stopping,
            PlaybackState::Stopped,
        ] {
            playback.state = state;
            assert_eq!(
                UiStatus::from_video(Some(&playback), &metadata),
                unavailable
            );
        }
        playback = playing();
        playback.failure = Some(PlaybackFailure::Disconnected("removed".into()));
        metadata.latest.as_mut().unwrap().signal = SignalState::Absent;
        assert_eq!(
            UiStatus::from_video(Some(&playback), &metadata),
            unavailable
        );
    }

    #[test]
    fn metadata_unavailability_hides_readings_without_covering_working_video() {
        let mut metadata = metadata();
        let mut playback = playing();
        let retained = metadata.latest;
        let initial = UiStatus::from_video(Some(&playback), &metadata);
        for state in [
            VideoMetadataState::Closed,
            VideoMetadataState::Opening,
            VideoMetadataState::Failed,
            VideoMetadataState::Stopped,
        ] {
            metadata.state = state;
            let status = UiStatus::from_video(Some(&playback), &metadata);
            assert_eq!(status.video, VideoStatus::Receiving);
            assert_eq!(status.source, SourceStatus::Unavailable);
            assert_eq!(status.video_problem, None);
            assert_eq!(metadata.latest, retained);
            playback.frames = FrameState::Stalled;
            let status = UiStatus::from_video(Some(&playback), &metadata);
            assert_eq!(status.video, VideoStatus::WaitingForFrames);
            assert_eq!(status.video_problem, Some(VideoProblem::NoFrames));
            playback.frames = FrameState::Recent;
        }
        metadata.state = VideoMetadataState::Ready;
        assert_eq!(UiStatus::from_video(Some(&playback), &metadata), initial);
    }

    #[test]
    fn unknown_and_unsupported_signal_detection_are_distinct() {
        let mut metadata = metadata();
        let playback = playing();
        let source = UiStatus::from_video(Some(&playback), &metadata).source;
        metadata.latest.as_mut().unwrap().signal = SignalState::Unsupported;
        let unsupported = UiStatus::from_video(Some(&playback), &metadata);
        assert_eq!(unsupported.video, VideoStatus::Unsupported);
        assert_eq!(unsupported.video_problem, None);
        assert_eq!(unsupported.source, source);
        metadata.latest = None;
        let unknown = UiStatus::from_video(Some(&playback), &metadata);
        assert_eq!(unknown.video, VideoStatus::Unknown);
        assert_eq!(unknown.video_problem, None);
        assert_eq!(unknown.source, SourceStatus::Unavailable);
    }

    #[test]
    fn sample_time_changes_do_not_change_presentation_state() {
        let mut metadata = metadata();
        let playback = playing();
        let initial = UiStatus::from_video(Some(&playback), &metadata);
        metadata.latest.as_mut().unwrap().last_updated += Duration::from_secs(1);
        assert_eq!(UiStatus::from_video(Some(&playback), &metadata), initial);
    }

    #[test]
    fn invalid_numeric_fields_use_zero_and_keep_snapshots_comparable() {
        let mut metadata = metadata();
        let playback = playing();
        for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let reading = metadata.latest.as_mut().unwrap();
            reading.width = 0;
            reading.fps = invalid;
            reading.pixel_clock_mhz = invalid;
            let status = UiStatus::from_video(Some(&playback), &metadata);
            assert_eq!(
                status.source,
                SourceStatus::Available {
                    width: 0,
                    height: 0,
                    fps: 0.0,
                    pixel_clock_mhz: 0.0,
                }
            );
            assert_eq!(status, UiStatus::from_video(Some(&playback), &metadata));
        }
    }
}
