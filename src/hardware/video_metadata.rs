//! Asynchronous video metadata monitoring.
//!
//! ThreadedVideoMetadataMonitor owns any synchronous VideoMetadataBackend.
//! MS2130S hardware access is provided by Ms21xxMetadata.
//!
//! A synchronous backend owns one connection and returns video metadata.
//! A monitoring worker owns that backend and schedules slow polling and temporary
//! bursts. Consumers decide how to use metadata and retain fallback metadata.
//! Application calls enqueue work without device I/O.

use super::DeviceFailure;
use crate::device::Device;
use std::time::Instant;

mod schedule;
mod threaded;

pub use super::video_metadata_backend::VideoMetadataBackend;
pub use threaded::ThreadedVideoMetadataMonitor;

/// Connection lifecycle of the metadata worker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoMetadataState {
    #[default]
    Closed,
    Opening,
    Ready,
    Failed,
    Stopped,
}

/// Signal presence reported by a successful hardware query.
/// No metadata yet is represented by `VideoMetadataStatus::latest == None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignalState {
    Present,
    Absent,
    Unsupported,
}

/// Best-effort video metadata from hardware, optionally merged by a consumer.
/// All values are best effort; consumers handle missing or implausible values
/// without assuming that fields are mutually consistent. Dimensions describe the
/// source, independently of the negotiated capture dimensions. Zero indicates an
/// unavailable or invalid dimension, frame rate, or pixel clock.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoMetadata {
    pub signal: SignalState,
    pub width: u16,
    pub height: u16,
    pub fps: f32,
    pub pixel_clock_mhz: f32,
    /// Completion time of the latest successful query applied to this metadata.
    /// After merging, retained fields may come from earlier queries.
    pub last_updated: Instant,
}

impl VideoMetadata {
    /// Return a merged snapshot without changing either input, retaining numeric
    /// fields when the incoming value is zero or invalid. Rates must be finite and
    /// positive. Width and height update together only when both incoming values
    /// are nonzero; consumers remain responsible for choosing sane values.
    /// Signal state (including Unsupported) and timestamp always come from `newer`.
    /// This helper performs no I/O and does not run automatically on worker updates.
    #[must_use]
    pub fn merged(&self, newer: &Self) -> Self {
        let mut merged = *self;
        if newer.width != 0 && newer.height != 0 {
            merged.width = newer.width;
            merged.height = newer.height;
        }
        if newer.fps.is_finite() && newer.fps > 0.0 {
            merged.fps = newer.fps;
        }
        if newer.pixel_clock_mhz.is_finite() && newer.pixel_clock_mhz > 0.0 {
            merged.pixel_clock_mhz = newer.pixel_clock_mhz;
        }
        merged.signal = newer.signal;
        merged.last_updated = newer.last_updated;
        merged
    }
}

/// Latest snapshot of the metadata state, queryable without hardware I/O wait.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct VideoMetadataStatus {
    pub state: VideoMetadataState,
    /// Latest successful query; None before the first success. Retained across
    /// failures, close, and reconnect until a newer successful query replaces it.
    /// Consumers may keep using this data while the connection is unavailable.
    pub latest: Option<VideoMetadata>,
}

/// Immediate error when submitting a metadata command, not an execution result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoMetadataSubmitError {
    /// Command or notification capacity is reserved by earlier accepted work.
    QueueFull,
    WorkerUnavailable,
    Stopping,
}

/// Recoverable or fatal errors reported by the metadata hardware worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoMetadataError {
    InvalidRequest(String),
    Disconnected,
    PermissionDenied(String),
    Busy,
    Timeout,
    Io(String),
    Protocol(String),
}

impl VideoMetadataError {
    pub(crate) fn reason(&self) -> &str {
        match self {
            Self::PermissionDenied(message) => message,
            Self::Busy => "Device busy",
            Self::Disconnected => "Connection lost",
            Self::Timeout => "Timed out",
            Self::Io(message) | Self::Protocol(message) | Self::InvalidRequest(message) => message,
        }
    }

    pub(crate) fn failure(&self) -> DeviceFailure {
        match self {
            Self::PermissionDenied(_) => DeviceFailure::PermissionDenied,
            Self::Busy => DeviceFailure::Busy,
            Self::Disconnected
            | Self::InvalidRequest(_)
            | Self::Timeout
            | Self::Io(_)
            | Self::Protocol(_) => DeviceFailure::Failed,
        }
    }
}

/// Asynchronous notifications published by the metadata worker.
#[derive(Debug, Clone, PartialEq)]
pub enum VideoMetadataNotification {
    StateChanged(VideoMetadataState),
    /// A successful query, including unchanged values and its hardware sample time.
    /// Consumers own any filtering and fallback policy.
    MetadataUpdated(VideoMetadata),
    Failure(VideoMetadataError),
}

/// Public API for video metadata monitoring.
///
/// Implementations run on a background worker thread. All methods on this trait
/// are nonblocking and never perform hardware I/O directly on the calling thread.
/// Commands and notifications are bounded. Metadata updates may coalesce;
/// lifecycle/failure notifications retain order. Queue saturation must never
/// block the hardware owner or application thread. Open/close can return QueueFull;
/// collect notifications before retrying. Bursts coalesce in a separate one-slot
/// channel. Backend failures require application control to explicitly open a
/// fresh endpoint; the monitor does not automatically reconnect.
pub trait VideoMetadataMonitor {
    /// Asynchronously opens a specific endpoint (e.g. after initial discovery or reconnect).
    /// Does not block for I/O; state transitions arrive via notifications.
    /// Open is valid only while closed or failed; execution-time rejection is
    /// reported as Failure(InvalidRequest). Ready means synchronized backend I/O,
    /// not signal presence or successfully obtained metadata. Old connection
    /// results must not overwrite new metadata or be published after the new Opening event.
    fn open(&mut self, device: Device) -> Result<(), VideoMetadataSubmitError>;

    /// Asynchronously closes the active connection.
    /// Runs after earlier lifecycle commands, cancels polling/bursts, and retains
    /// the latest metadata. Closing an already closed connection is harmless.
    fn close(&mut self) -> Result<(), VideoMetadataSubmitError>;

    /// Requests 150 ms polling until at least `deadline`. The longest requested
    /// deadline wins; a shorter request never shortens an active burst. A
    /// continuous burst is capped by the monitor. Ignore requests while not ready
    /// or stopping. Application control owns the requested durations.
    fn request_burst_until(&mut self, deadline: Instant);

    /// Non-blocking query of the latest known status.
    /// Returns the cached worker state and latest metadata; performs no I/O.
    fn current_status(&self) -> VideoMetadataStatus;

    /// Non-blocking poll for state transitions and video metadata.
    fn poll_notification(&mut self) -> Option<VideoMetadataNotification>;

    /// Drains all available notifications and invokes the provided closure.
    fn dispatch_notifications(&mut self, mut on_change: impl FnMut(VideoMetadataNotification))
    where
        Self: Sized,
    {
        while let Some(notification) = self.poll_notification() {
            on_change(notification);
        }
    }

    /// Register a bounded one-slot notification wakeup channel. Wake after
    /// publishing, and once on registration for existing work. Never wait to
    /// send: a full channel already contains a wakeup. Registration is optional.
    fn set_wakeup(&mut self, wakeup: crossbeam_channel::Sender<()>);

    /// Requests worker thread shutdown and resource cleanup.
    /// Returns immediately, rejects later open/close submissions with Stopping,
    /// and cancels polling/bursts. Stopped follows backend close and resource
    /// cleanup. A concrete owner's Drop may join; keep it off the input thread
    /// until Stopped. Shutdown must not depend on notification collection.
    /// Queued commands are cancelled; an in-flight backend call finishes before
    /// cleanup. Its result is not published after shutdown has been requested.
    fn request_shutdown(&mut self);
}

#[cfg(test)]
mod tests {
    use super::{
        SignalState, VideoMetadata, VideoMetadataError, VideoMetadataState, VideoMetadataStatus,
    };
    use crate::hardware::DeviceFailure;
    use std::time::{Duration, Instant};

    fn metadata() -> VideoMetadata {
        VideoMetadata {
            signal: SignalState::Present,
            width: 1920,
            height: 1080,
            fps: 60.0,
            pixel_clock_mhz: 148.5,
            last_updated: Instant::now(),
        }
    }

    #[test]
    fn merged_updates_available_fields_without_changing_inputs() {
        let current = metadata();
        let newer = VideoMetadata {
            signal: SignalState::Absent,
            width: 1280,
            height: 0,
            fps: 0.0,
            pixel_clock_mhz: 74.25,
            last_updated: current.last_updated + Duration::from_secs(1),
        };

        let original_current = current;
        let original_newer = newer;

        let merged = current.merged(&newer);

        assert_eq!(merged.width, 1920);
        assert_eq!(merged.height, 1080);
        assert_eq!(merged.fps, 60.0);
        assert_eq!(merged.pixel_clock_mhz, 74.25);
        assert_eq!(merged.signal, SignalState::Absent);
        assert_eq!(merged.last_updated, newer.last_updated);
        assert_eq!(current, original_current);
        assert_eq!(newer, original_newer);
    }

    #[test]
    fn merged_preserves_both_dimensions_when_either_is_unavailable() {
        let current = metadata();
        for (width, height) in [(0, 720), (1280, 0), (0, 0)] {
            let newer = VideoMetadata {
                width,
                height,
                fps: 30.0,
                ..current
            };

            let merged = current.merged(&newer);

            assert_eq!((merged.width, merged.height), (1920, 1080));
            assert_eq!(merged.fps, 30.0);
        }
    }

    #[test]
    fn merged_preserves_numeric_fields_for_unavailable_or_invalid_updates() {
        for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let current = metadata();
            let newer = VideoMetadata {
                signal: SignalState::Unsupported,
                width: 0,
                height: 0,
                fps: invalid,
                pixel_clock_mhz: invalid,
                last_updated: current.last_updated + Duration::from_secs(1),
            };

            let merged = current.merged(&newer);

            assert_eq!(merged.width, 1920);
            assert_eq!(merged.height, 1080);
            assert_eq!(merged.fps, 60.0);
            assert_eq!(merged.pixel_clock_mhz, 148.5);
            assert_eq!(merged.signal, SignalState::Unsupported);
            assert_eq!(merged.last_updated, newer.last_updated);
        }
    }

    #[test]
    fn merged_replaces_all_fields_when_update_is_available() {
        let current = metadata();
        let newer = VideoMetadata {
            width: 2560,
            height: 1440,
            fps: 120.0,
            pixel_clock_mhz: 497.75,
            ..metadata()
        };

        assert_eq!(current.merged(&newer), newer);
    }

    #[test]
    fn initial_status_does_not_claim_hardware_metadata() {
        let status = VideoMetadataStatus::default();

        assert_eq!(status.state, VideoMetadataState::Closed);
        assert!(status.latest.is_none());
    }

    #[test]
    fn metadata_errors_share_the_device_status_classification() {
        let permission =
            VideoMetadataError::PermissionDenied("Permission denied (os error 13)".into());
        assert_eq!(permission.failure(), DeviceFailure::PermissionDenied);
        assert_eq!(permission.reason(), "Permission denied (os error 13)");
        assert_eq!(
            VideoMetadataError::Io("ioctl diagnostic".into()).reason(),
            "ioctl diagnostic"
        );
        assert_eq!(
            VideoMetadataError::Disconnected.failure(),
            DeviceFailure::Failed
        );
        assert_eq!(VideoMetadataError::Busy.failure(), DeviceFailure::Busy);
        for error in [
            VideoMetadataError::Timeout,
            VideoMetadataError::Io("failed".into()),
            VideoMetadataError::Protocol("failed".into()),
            VideoMetadataError::InvalidRequest("failed".into()),
        ] {
            assert_eq!(error.failure(), DeviceFailure::Failed, "{error:?}");
        }
    }
}
