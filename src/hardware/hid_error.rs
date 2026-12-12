//! Backend-independent failures exposed by HID transport and lifecycle operations.

use super::DeviceFailure;
use std::error::Error;
use std::fmt;
use std::io;

#[derive(Debug)]
pub enum HidError {
    /// Rejected before I/O; the connection remains usable.
    InvalidRequest(String),
    /// The device does not implement this command. Ordinary report transactions
    /// leave the connection usable; explicit reboot still closes it by contract.
    UnsupportedCommand,
    /// A validated device rejection; ordinary report transactions leave the
    /// connection usable. Explicit reboot still closes it by contract.
    Rejected { status: u8 },
    /// Communication cannot continue without establishing a fresh connection.
    /// The failed operation may have taken effect and must not be replayed.
    ConnectionFailed(HidConnectionError),
}

#[derive(Debug)]
pub enum HidConnectionError {
    NotOpen,
    Timeout,
    DeadlineOverflow,
    Disconnected,
    Io(io::Error),
    /// Invalid framing, reply ordering, or reply contents.
    Protocol(String),
    IncompatibleDevice(String),
    InputDrainLimitReached {
        bytes: usize,
    },
    /// Recovery requires a fresh endpoint; this does not establish reboot success.
    ReopenRequired(String),
}

impl HidError {
    /// Only connection failures describe device availability. Request-level
    /// rejections leave the connection usable and stay out of the status panel.
    pub(crate) fn failure(&self) -> Option<DeviceFailure> {
        match self {
            Self::ConnectionFailed(error) => Some(error.failure()),
            Self::InvalidRequest(_) | Self::UnsupportedCommand | Self::Rejected { .. } => None,
        }
    }

    pub(crate) fn reason(&self) -> String {
        match self {
            Self::ConnectionFailed(error) => error.reason(),
            Self::InvalidRequest(reason) => reason.clone(),
            Self::UnsupportedCommand => "Unsupported command".into(),
            Self::Rejected { status } => format!("Command rejected with status 0x{status:02x}"),
        }
    }
}

impl fmt::Display for HidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRequest(reason) => write!(f, "Invalid HID request: {reason}"),
            Self::UnsupportedCommand => f.write_str("HID command is unsupported"),
            Self::Rejected { status } => {
                write!(f, "HID request rejected with status 0x{status:02x}")
            }
            Self::ConnectionFailed(source) => write!(f, "HID connection failed: {source}"),
        }
    }
}

impl Error for HidError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidRequest(_) | Self::UnsupportedCommand | Self::Rejected { .. } => None,
            Self::ConnectionFailed(source) => Some(source),
        }
    }
}

impl fmt::Display for HidConnectionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotOpen => f.write_str("Connection is not open"),
            Self::Timeout => f.write_str("Operation timed out"),
            Self::DeadlineOverflow => f.write_str("Operation deadline exceeds the clock range"),
            Self::Disconnected => f.write_str("Device disconnected"),
            Self::Io(source) => write!(f, "I/O failed: {source}"),
            Self::Protocol(reason) => write!(f, "Protocol failure: {reason}"),
            Self::IncompatibleDevice(reason) => write!(f, "Incompatible device: {reason}"),
            Self::InputDrainLimitReached { bytes } => {
                write!(f, "Input drain limit reached after {bytes} bytes")
            }
            Self::ReopenRequired(reason) => write!(f, "Connection must be reopened: {reason}"),
        }
    }
}

impl HidConnectionError {
    pub(crate) fn failure(&self) -> DeviceFailure {
        match self {
            Self::Io(error) => DeviceFailure::from_io_kind(error.kind()),
            Self::NotOpen
            | Self::Timeout
            | Self::DeadlineOverflow
            | Self::Disconnected
            | Self::Protocol(_)
            | Self::IncompatibleDevice(_)
            | Self::InputDrainLimitReached { .. }
            | Self::ReopenRequired(_) => DeviceFailure::Failed,
        }
    }

    pub(crate) fn reason(&self) -> String {
        match self {
            Self::NotOpen => "Not open".into(),
            Self::Timeout => "Timed out".into(),
            Self::DeadlineOverflow => "Internal timing error".into(),
            Self::Disconnected => "Connection lost".into(),
            Self::Io(error) => error.to_string(),
            Self::Protocol(reason) => reason.clone(),
            Self::IncompatibleDevice(reason) => reason.clone(),
            Self::InputDrainLimitReached { bytes } => {
                format!("Input drain limit reached after {bytes} bytes")
            }
            Self::ReopenRequired(reason) => reason.clone(),
        }
    }
}

impl Error for HidConnectionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(source) => Some(source),
            Self::NotOpen
            | Self::Timeout
            | Self::DeadlineOverflow
            | Self::Disconnected
            | Self::Protocol(_)
            | Self::IncompatibleDevice(_)
            | Self::InputDrainLimitReached { .. }
            | Self::ReopenRequired(_) => None,
        }
    }
}

impl From<io::Error> for HidConnectionError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::TimedOut => Self::Timeout,
            kind if super::serial_byte_io::is_disconnect(kind) => Self::Disconnected,
            _ => Self::Io(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{DeviceFailure, HidConnectionError, HidError};
    use std::io;

    #[test]
    fn connection_errors_share_the_device_status_classification() {
        for error in [
            HidConnectionError::Io(io::ErrorKind::PermissionDenied.into()),
            HidConnectionError::Io(io::Error::from_raw_os_error(13)),
        ] {
            assert_eq!(
                error.failure(),
                DeviceFailure::PermissionDenied,
                "{error:?}"
            );
        }
        assert_eq!(
            HidConnectionError::Io(io::ErrorKind::WouldBlock.into()).failure(),
            DeviceFailure::Busy
        );
        for error in [
            HidConnectionError::NotOpen,
            HidConnectionError::Disconnected,
            HidConnectionError::Timeout,
            HidConnectionError::DeadlineOverflow,
            HidConnectionError::Protocol("failed".into()),
            HidConnectionError::IncompatibleDevice("failed".into()),
            HidConnectionError::InputDrainLimitReached { bytes: 1 },
            HidConnectionError::ReopenRequired("failed".into()),
            HidConnectionError::Io(io::ErrorKind::NotFound.into()),
            HidConnectionError::Io(io::ErrorKind::NotConnected.into()),
            HidConnectionError::Io(io::ErrorKind::BrokenPipe.into()),
            HidConnectionError::Io(io::ErrorKind::Other.into()),
        ] {
            assert_eq!(error.failure(), DeviceFailure::Failed, "{error:?}");
        }
    }

    #[test]
    fn only_connection_failures_reach_the_status_layer() {
        assert_eq!(
            HidError::ConnectionFailed(HidConnectionError::Io(io::Error::from_raw_os_error(13)))
                .failure(),
            Some(DeviceFailure::PermissionDenied)
        );
        for error in [
            HidError::InvalidRequest("failed".into()),
            HidError::UnsupportedCommand,
            HidError::Rejected { status: 1 },
        ] {
            assert_eq!(error.failure(), None, "{error:?}");
        }
    }
}
