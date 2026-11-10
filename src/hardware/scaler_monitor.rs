//! Nonblocking application access to one synchronous scaler backend.
//!
//! The monitor owns the backend on one thread. Application control selects fixed
//! backend kinds and supplies endpoints, including replacements after failure.
//! No discovery, automatic reconnect, or presentation policy lives here.

use super::scaler::{ScalerError, ScalerIdentity, ScalerStatus};
use std::sync::Arc;

mod schedule;
mod threaded;

pub use threaded::ThreadedScalerMonitor;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ScalerMonitorState {
    #[default]
    Closed,
    Opening,
    /// Identity validated; does not imply signal presence or a fresh sample.
    Ready,
    Failed,
    Stopping,
    /// Backend resources have been released, including after a worker panic.
    Stopped,
}

/// Published backend observations associated with their connection.
#[derive(Debug, Clone, PartialEq)]
pub struct ScalerSample {
    pub generation: u64,
    pub status: ScalerStatus,
}

#[derive(Debug, Clone, Default)]
pub struct ScalerMonitorStatus {
    pub state: ScalerMonitorState,
    /// Changes whenever a new open attempt starts. Endpoint renumbering does not
    /// change backend kind. A retained sample can belong to an older generation.
    pub generation: u64,
    /// Last successfully validated identity, retained on close/failure/reopen.
    pub identity: Option<ScalerIdentity>,
    /// Last published backend cache, retained across close/failure/reopen.
    /// Notifications can update or invalidate observations without a refresh.
    /// The consumer owns geometry fallback; signal absence is a valid observation.
    pub latest: Option<ScalerSample>,
    /// Last operation error, cleared on a new open, successful read/signal check,
    /// or close. Notifications and no-op refreshes do not clear it.
    /// Shared ownership preserves typed I/O errors without converting to strings.
    pub last_error: Option<Arc<ScalerError>>,
}

impl ScalerMonitorStatus {
    fn set_sample(&mut self, status: ScalerStatus) {
        self.latest = Some(ScalerSample {
            generation: self.generation,
            status,
        });
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScalerMonitorSubmitError {
    QueueFull,
    Stopping,
    WorkerUnavailable,
}
