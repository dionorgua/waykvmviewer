//! Synchronous hardware boundary for DSC 301 HD and IN1604 scaler backends.

use super::scaler::{ScalerChange, ScalerError, ScalerIdentity, ScalerSignalCheck, ScalerStatus};
use crate::device::Device;
use std::time::Duration;

/// One owned scaler control connection, with serialized, bounded operations.
///
/// All methods are synchronous. Call them on an ordinary hardware owner thread,
/// never on the Wayland/input thread. A worker can own
/// `Box<dyn ScalerBackend + Send + 'static>`; the trait itself requires neither
/// Send nor Sync. No async runtime or device-specific async driver is required.
///
/// Discovery/matching and construction stay on concrete backends. Application
/// policy owns manual scaler overrides, retained fallback observations, polling
/// cadence, reconnect scheduling, and presentation. The backend owns its current
/// connection's observation cache. This interface neither discovers a
/// replacement nor changes the startup-selected backend kind on failure.
///
/// This initial interface observes the scaler without input selection or picture
/// setting writes. Connection setup may enable notifications. It represents the
/// observations needed by the two planned families,
/// rather than a general device-control API. IN1604 implementation is pending.
pub trait ScalerBackend {
    /// Open the selected endpoint, synchronize, and validate model/firmware.
    /// The concrete backend configures an overall initialization/query timeout
    /// at construction. Opening alone is insufficient for success.
    ///
    /// Success makes identity() available; it does not establish video signal
    /// presence or obtain a status snapshot. Failure leaves the driver closed.
    /// Opening while already open returns InvalidRequest and preserves it.
    /// Do not change input, EDID, output timings, or picture settings.
    fn open(&mut self, device: &Device) -> Result<(), ScalerError>;

    /// Validated identity of the current connection, without I/O. None while
    /// closed/failed. The consumer may retain the previous identity separately.
    fn identity(&self) -> Option<&ScalerIdentity>;

    /// Read cached observations without device I/O. None before the first
    /// refresh or after close/communication failure. Notifications can update
    /// settings and invalidate source observations. Signal checks update only
    /// signal freshness; neither advances timing/geometry's sampled_at.
    fn status(&self) -> Option<&ScalerStatus>;

    /// Explicitly reread source observations within one total operation budget,
    /// even if the cache is valid. Configuration still uses notification-backed
    /// per-connection caches. Normal event handling should use refresh_pending().
    /// Signal absence is successful status; unsupported or inapplicable fields
    /// are unavailable, not fabricated measurements. Device-specific preset
    /// codes and picture settings stay inside the backend. It reports decoded
    /// output timing and paired full-TARGET/visible-image rectangles in
    /// scaler-output coordinates; unavailable geometry must not be replaced
    /// with a guess. Retain or invalidate both rectangles together.
    ///
    /// Queries are not atomic. A detected change that invalidates the snapshot
    /// returns ChangedDuringQuery with the connection usable; no automatic retry
    /// or wait for stable successive snapshots is required.
    ///
    /// Timeout, disconnect, malformed replies, and I/O errors close the connection
    /// before returning. Valid device rejections leave it usable. Never retry a
    /// transaction internally. Refreshing while closed returns NotOpen without
    /// I/O. Success makes status() available. A nonfatal failure retains the
    /// preceding refresh time; independently received notifications may still
    /// update or invalidate affected cached fields.
    fn refresh(&mut self) -> Result<(), ScalerError>;

    /// Refresh only observations invalidated by notifications or signal checks.
    /// Return true if at least one command response was received; false means
    /// no reads were needed. A no-op must not advance any observation timestamp
    /// or postpone a communication heartbeat. Failure handling is as in refresh().
    fn refresh_pending(&mut self) -> Result<bool, ScalerError>;

    /// Check signal/communication with one bounded command, without a full
    /// refresh. The DSC backend sends only 0LS. Return selected-source presence
    /// when its context is still validated; otherwise return an unknown source
    /// with successful communication. Never refresh source timing or geometry,
    /// advance timing/geometry's sampled_at, or automatically issue follow-up reads.
    /// Update the cached signal observation and its own timestamp. A presence
    /// transition invalidates cached source timing/geometry until refreshed.
    /// Errors retire the connection as in refresh().
    fn check_signal(&mut self) -> Result<ScalerSignalCheck, ScalerError>;

    /// Receive a change hint, including hints collected during reads, without
    /// sending a command. Apply notification values and invalidate affected
    /// observations in the backend cache before returning a coalesced hint.
    /// Keep receiving while otherwise idle.
    ///
    /// Wait at most timeout; Ok(None) is a healthy idle timeout, preserving any
    /// partial notification. Zero/unrepresentable durations return InvalidRequest
    /// without I/O or retiring a healthy session. Other communication failures
    /// close it as in refresh(). A closed backend returns NotOpen.
    fn wait_for_change(&mut self, timeout: Duration) -> Result<Option<ScalerChange>, ScalerError>;

    /// Release the connection and clear its identity and observation cache.
    /// Idempotent. Drop must also release owned resources; neither close nor drop
    /// changes scaler settings.
    fn close(&mut self);
}

/// Allow the common worker to own either a concrete backend or a trait object.
impl<B: ScalerBackend + ?Sized> ScalerBackend for Box<B> {
    fn open(&mut self, device: &Device) -> Result<(), ScalerError> {
        (**self).open(device)
    }
    fn identity(&self) -> Option<&ScalerIdentity> {
        (**self).identity()
    }
    fn status(&self) -> Option<&ScalerStatus> {
        (**self).status()
    }
    fn refresh(&mut self) -> Result<(), ScalerError> {
        (**self).refresh()
    }
    fn refresh_pending(&mut self) -> Result<bool, ScalerError> {
        (**self).refresh_pending()
    }
    fn check_signal(&mut self) -> Result<ScalerSignalCheck, ScalerError> {
        (**self).check_signal()
    }
    fn wait_for_change(&mut self, timeout: Duration) -> Result<Option<ScalerChange>, ScalerError> {
        (**self).wait_for_change(timeout)
    }
    fn close(&mut self) {
        (**self).close();
    }
}
