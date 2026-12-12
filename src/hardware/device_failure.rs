//! Normalized device failures shared by every hardware backend.
//!
//! Backend error types keep their transport-specific variants for recovery and
//! diagnosis. This module only defines the small set of access outcomes that the
//! device-status presentation consumes.

use std::{fs::OpenOptions, io, path::Path};
use wayland_video::PlaybackFailure;

/// Why a device backend is not usable, independent of its transport.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeviceFailure {
    /// The endpoint exists but access was refused by the operating system.
    PermissionDenied,
    /// Discovery can no longer find the endpoint. I/O errors alone never set
    /// this state; owners must observe absence separately.
    NotConnected,
    /// The endpoint exists but is held by another owner.
    Busy,
    /// The endpoint is reachable but failed for another reason.
    Failed,
}

impl DeviceFailure {
    /// Normalizes standard I/O kinds. Only permission and busy have dedicated
    /// access states; every other I/O failure is a generic failure. Disconnection
    /// is established by discovery, not by interpreting an I/O error.
    pub(crate) fn from_io_kind(kind: io::ErrorKind) -> Self {
        match kind {
            io::ErrorKind::PermissionDenied => Self::PermissionDenied,
            io::ErrorKind::WouldBlock | io::ErrorKind::ResourceBusy => Self::Busy,
            _ => Self::Failed,
        }
    }
}

/// Verifies read/write access by attempting to open the node. Use only for
/// file-like device nodes such as V4L2 and hidraw; opening a tty can change
/// modem-control lines and must not be used for a permission probe.
pub(crate) fn permission_denied(path: &Path) -> Option<io::Error> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .err()
        .filter(|error| error.kind() == io::ErrorKind::PermissionDenied)
}

impl From<&PlaybackFailure> for DeviceFailure {
    fn from(failure: &PlaybackFailure) -> Self {
        match failure {
            PlaybackFailure::Startup { kind, .. }
            | PlaybackFailure::PathUnavailable { kind, .. } => Self::from_io_kind(*kind),
            PlaybackFailure::Disconnected(_)
            | PlaybackFailure::Other(_)
            | PlaybackFailure::CleanupFailed(_) => Self::Failed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DeviceFailure;
    use std::io;
    use wayland_video::PlaybackFailure;

    #[test]
    fn io_kinds_map_to_the_shared_access_names() {
        assert_eq!(
            DeviceFailure::from_io_kind(io::ErrorKind::PermissionDenied),
            DeviceFailure::PermissionDenied
        );
        for kind in [io::ErrorKind::WouldBlock, io::ErrorKind::ResourceBusy] {
            assert_eq!(
                DeviceFailure::from_io_kind(kind),
                DeviceFailure::Busy,
                "{kind:?}"
            );
        }
        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::NotConnected,
            io::ErrorKind::ConnectionReset,
            io::ErrorKind::ConnectionAborted,
            io::ErrorKind::BrokenPipe,
            io::ErrorKind::UnexpectedEof,
            io::ErrorKind::TimedOut,
            io::ErrorKind::Unsupported,
            io::ErrorKind::Other,
        ] {
            assert_eq!(
                DeviceFailure::from_io_kind(kind),
                DeviceFailure::Failed,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn playback_failures_use_the_retained_io_kind() {
        assert_eq!(
            DeviceFailure::from(&PlaybackFailure::Startup {
                kind: io::ErrorKind::PermissionDenied,
                message: "denied".into(),
            }),
            DeviceFailure::PermissionDenied
        );
        assert_eq!(
            DeviceFailure::from(&PlaybackFailure::PathUnavailable {
                kind: io::ErrorKind::WouldBlock,
                message: "busy".into(),
            }),
            DeviceFailure::Busy
        );
        assert_eq!(
            DeviceFailure::from(&PlaybackFailure::Disconnected("removed".into())),
            DeviceFailure::Failed
        );
        assert_eq!(
            DeviceFailure::from(&PlaybackFailure::Other("failed".into())),
            DeviceFailure::Failed
        );
    }
}
