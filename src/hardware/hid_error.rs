//! Backend-independent failures exposed by HID transport and lifecycle operations.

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
            io::ErrorKind::BrokenPipe
            | io::ErrorKind::UnexpectedEof
            | io::ErrorKind::NotConnected
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted => Self::Disconnected,
            _ => Self::Io(error),
        }
    }
}
