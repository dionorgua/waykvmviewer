//! Synchronous device API for video metadata backends.

use super::video_metadata::{VideoMetadata, VideoMetadataError};
use crate::device::Device;

/// One owned metadata connection, with synchronous, serialized hardware queries.
///
/// Calls may block for device I/O; keep them off the Wayland/input thread.
/// Configure bounded operation deadlines when constructing the concrete backend.
/// A deadline prevents further work but cannot cancel an in-flight kernel ioctl;
/// concrete backends must document any such blocking limitation.
/// The backend validates protocol replies and interprets device-specific values.
/// Raw register evidence can be logged for diagnostics. Values are best effort;
/// consumers decide their usability.
///
/// Polling, bursts, cached metadata, notifications, and reconnect scheduling belong
/// to the monitoring wrapper. It can own any `VideoMetadataBackend + Send + 'static`.
pub trait VideoMetadataBackend {
    /// Open the selected endpoint and establish query readiness while closed.
    /// Success does not establish source signal presence or obtain metadata.
    /// Failure leaves the backend closed. Opening an already open backend returns
    /// InvalidRequest and preserves the existing connection.
    fn open(&mut self, device: &Device) -> Result<(), VideoMetadataError>;

    /// Release the connection; harmless when already closed. Owned resources must
    /// also be released automatically when the backend is dropped.
    fn close(&mut self);

    /// Perform one bounded hardware query, blocking the caller until completion.
    /// Returns fresh metadata with the successful query's completion timestamp.
    /// Zero represents unavailable or invalid numeric values; fields need not be
    /// mutually consistent. Signal absence is a successful query, not an error.
    ///
    /// Querying while closed returns InvalidRequest without I/O. Timeout,
    /// disconnect, or malformed protocol replies retire the connection before
    /// returning an error. A later open establishes a fresh connection.
    fn query(&mut self) -> Result<VideoMetadata, VideoMetadataError>;
}
