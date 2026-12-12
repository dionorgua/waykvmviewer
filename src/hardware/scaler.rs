//! Read-only scaler observations. Missing values are not inferred from capture.

use super::DeviceFailure;
use crate::video_geometry::TargetGeometry;
use std::{error::Error, fmt, io, time::Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScalerIdentity {
    /// Display name only; compatibility is validated inside the backend.
    pub model: String,
    pub part_number: String,
    pub firmware: String,
    /// Fixed labels from the scaler case, independent of the selected signal type.
    pub inputs: &'static [ScalerInputDescriptor],
}

impl ScalerIdentity {
    pub fn input_name(&self, input: ScalerInput) -> Option<&'static str> {
        self.inputs
            .iter()
            .find(|entry| entry.id == input)
            .map(|entry| entry.name)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScalerInputDescriptor {
    pub id: ScalerInput,
    pub name: &'static str,
}

/// Number on the scaler, not a tty index. Validated by the device backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScalerInput(pub(super) u8);

impl ScalerInput {
    /// Construct a nonzero protocol ID. The backend validates whether its device
    /// actually supports it; display names come from the identity's input list.
    pub const fn new(number: u8) -> Option<Self> {
        if number == 0 {
            None
        } else {
            Some(Self(number))
        }
    }

    pub fn number(self) -> u8 {
        self.0
    }
}

/// Active image width and height in pixels, excluding blanking intervals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScalerDimensions {
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScalerOutputTiming {
    pub dimensions: ScalerDimensions,
    /// Configured output rate in 0.01 Hz, decoded by the backend.
    /// For interlaced presets this is the listed field rate, not frame rate.
    pub rate_hundredths_hz: u16,
    pub interlaced: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScalerInputSignal {
    pub input: ScalerInput,
    pub present: bool,
}

/// A successful signal/communication check, independent of cached source timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScalerSignalCheck {
    /// The selected source, only when its selection is still validated. None
    /// before the initial refresh, after Reconfig, or if selection changed during
    /// the check. A later check can use selection supplied by In<input> All.
    /// A check with None still establishes successful command communication.
    pub signal: Option<ScalerInputSignal>,
    pub sampled_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScalerSignalObservation {
    pub present: bool,
    pub sampled_at: Instant,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ScalerStatus {
    pub selected_input: ScalerInput,
    /// Only the selected source. None while its presence is invalidated/unknown.
    /// Its timestamp is independent of the last timing/geometry refresh.
    pub signal: Option<ScalerSignalObservation>,
    /// Full TARGET dimensions when the backend recognizes the sampled mode,
    /// including restoration of cropped sampling counts from known overscan.
    /// Otherwise the reported sampling dimensions are retained as best effort.
    /// None when source absent, zero-valued, or the query is inapplicable.
    pub input_dimensions: Option<ScalerDimensions>,
    /// Reported with the device's decimal precision; zero means unavailable.
    pub vertical_hz: Option<f32>,
    /// Configured output timing decoded by the driver. Not a measurement of
    /// physical HDMI delivery; None if unknown (for example a custom preset).
    pub output_timing: Option<ScalerOutputTiming>,
    /// Full TARGET projection and visible image footprint in normalized
    /// scaler-output coordinates, not capture coordinates. The full projection
    /// preserves cropped-away desktop edges; the visible area limits hit testing.
    /// Both rectangles are published and invalidated together. Consumers account
    /// for output-frame clipping and capture resizing separately.
    /// None if source absent, data missing, or interpretation not yet implemented.
    pub geometry: Option<TargetGeometry>,
    /// Last completed source refresh. Signal checks and configuration changes
    /// do not advance timing/geometry freshness.
    pub sampled_at: Instant,
}

/// Refresh hints, not complete state updates. Notifications may be coalesced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalerChange {
    InputChanged(ScalerInput),
    Reconfigured,
    OutputHotplug,
    SettingsChanged,
}

#[derive(Debug)]
pub enum ScalerError {
    InvalidRequest(String),
    NotOpen,
    Timeout,
    Disconnected,
    Io(io::Error),
    Protocol(String),
    IncompatibleDevice(String),
    Rejected(u8),
    /// No mixed snapshot was published. The connection remains usable.
    ChangedDuringQuery,
}

impl fmt::Display for ScalerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(s) => write!(f, "Invalid scaler request: {s}"),
            Self::NotOpen => f.write_str("Scaler connection is not open"),
            Self::Timeout => f.write_str("Scaler operation timed out"),
            Self::Disconnected => f.write_str("Scaler disconnected"),
            Self::Io(e) => write!(f, "Scaler I/O: {e}"),
            Self::Protocol(s) => write!(f, "Invalid scaler reply: {s}"),
            Self::IncompatibleDevice(s) => write!(f, "Incompatible scaler: {s}"),
            Self::Rejected(code) => write!(f, "Scaler rejected command: E{code:02}"),
            Self::ChangedDuringQuery => {
                f.write_str("Scaler input or settings changed during query")
            }
        }
    }
}

impl Error for ScalerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for ScalerError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::TimedOut => Self::Timeout,
            kind if super::serial_byte_io::is_disconnect(kind) => Self::Disconnected,
            _ => Self::Io(error),
        }
    }
}

impl ScalerError {
    pub(crate) fn failure(&self) -> DeviceFailure {
        match self {
            Self::Io(error) => DeviceFailure::from_io_kind(error.kind()),
            Self::NotOpen
            | Self::Disconnected
            | Self::InvalidRequest(_)
            | Self::Timeout
            | Self::Protocol(_)
            | Self::IncompatibleDevice(_)
            | Self::Rejected(_)
            | Self::ChangedDuringQuery => DeviceFailure::Failed,
        }
    }

    pub(crate) fn reason(&self) -> String {
        match self {
            Self::InvalidRequest(reason) => reason.clone(),
            Self::NotOpen => "Not open".into(),
            Self::Timeout => "Timed out".into(),
            Self::Disconnected => "Connection lost".into(),
            Self::Io(error) => error.to_string(),
            Self::Protocol(reason) => reason.clone(),
            Self::IncompatibleDevice(reason) => reason.clone(),
            Self::Rejected(code) => format!("Command rejected with E{code:02}"),
            Self::ChangedDuringQuery => "Status changed".into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DeviceFailure, ScalerError};
    use std::io;

    #[test]
    fn scaler_errors_share_the_device_status_classification() {
        for error in [
            ScalerError::Io(io::ErrorKind::PermissionDenied.into()),
            ScalerError::Io(io::Error::from_raw_os_error(13)),
        ] {
            assert_eq!(
                error.failure(),
                DeviceFailure::PermissionDenied,
                "{error:?}"
            );
        }
        assert_eq!(
            ScalerError::Io(io::ErrorKind::WouldBlock.into()).failure(),
            DeviceFailure::Busy
        );
        for error in [
            ScalerError::NotOpen,
            ScalerError::Disconnected,
            ScalerError::InvalidRequest("failed".into()),
            ScalerError::Timeout,
            ScalerError::Protocol("failed".into()),
            ScalerError::IncompatibleDevice("failed".into()),
            ScalerError::Rejected(1),
            ScalerError::ChangedDuringQuery,
            ScalerError::Io(io::ErrorKind::NotFound.into()),
            ScalerError::Io(io::ErrorKind::NotConnected.into()),
            ScalerError::Io(io::ErrorKind::Other.into()),
        ] {
            assert_eq!(error.failure(), DeviceFailure::Failed, "{error:?}");
        }
    }
}
