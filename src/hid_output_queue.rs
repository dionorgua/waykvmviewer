//! Committed HID input, report construction, and device control on one worker.
//!
//! The worker applies committed input to working reports and accumulates adjacent
//! motion. Device commands share the FIFO and cannot overtake input.

mod dispatch;
mod lifecycle;
mod report;
mod worker;

use report::{AbsoluteMouseOutput, CannotApply, RelativeMouseOutput};
pub use worker::ThreadedOutputQueue;

use crate::device::Device;
use crate::hardware::DeviceFailure;
use crate::hardware::hid_connection::HidStatus;
use crate::hardware::hid_error::HidError;
use crate::hardware::hid_transport::KeyboardReport;
use crate::hid_input::{InputEvent, InputRejection};

/// Correlates an accepted device command with its eventual completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceCommandId(pub u64);

/// Complete working reports, independent of delayed-key policy.
#[derive(Debug, Clone, Copy, PartialEq)]
enum HidOutputReport {
    /// Every keyboard snapshot is sent independently, including repeated reports.
    Keyboard(KeyboardReport),
    AbsoluteMouse(AbsoluteMouseOutput),
    RelativeMouse(RelativeMouseOutput),
}

/// The output command channel is unavailable after shutdown or receiver loss.
/// A full FIFO panics for now instead of waiting for capacity.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputUnavailable;

/// Lifecycle/status work, executed on the same worker as report transactions.
#[derive(Debug)]
pub enum DeviceCommand {
    Open(Device),
    Close,
    /// One command only; completion does not establish USB return or boot readiness.
    Reboot,
    QueryStatus,
}

/// Immediate errors accepting a device command, not its execution result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceCommandSubmitError {
    NotReady,
    Stopping,
    WorkerUnavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceCommandResult {
    Opened,
    Closed,
    RebootAcknowledged,
    Status(HidStatus),
}

/// Failure while submitting or executing an accepted device command.
#[derive(Debug)]
pub enum DeviceCommandFailure {
    /// Accepted by the manager, but could not be submitted to its output worker.
    Submission(DeviceCommandSubmitError),
    Backend(HidError),
    Neutralization(HidError),
    Cancelled,
}

impl DeviceCommandFailure {
    /// Returns the device availability classification, if this failure carries
    /// one. Submission and cancellation are not device access outcomes.
    pub(crate) fn failure(&self) -> Option<DeviceFailure> {
        match self {
            Self::Backend(error) | Self::Neutralization(error) => error.failure(),
            Self::Submission(_) | Self::Cancelled => None,
        }
    }

    /// Owner diagnostic for display when this is a device failure.
    pub(crate) fn reason(&self) -> Option<String> {
        match self {
            Self::Backend(error) | Self::Neutralization(error) => Some(error.reason()),
            Self::Submission(_) | Self::Cancelled => None,
        }
    }
}

/// Ready includes neutral initialization; it is not proof of TARGET delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagerState {
    Closed,
    Opening,
    WaitingForTarget,
    Ready,
    Closing,
    Rebooting,
    Failed,
    Stopping,
    Stopped,
}

/// Results are polled separately from submissions. Device commands share the
/// input FIFO; old input is discarded while unavailable and never replayed on open.
#[derive(Debug)]
pub enum ManagerNotification {
    StateChanged(ManagerState),
    /// Latest unpolled rejection; earlier rejections may coalesce while unread.
    InputRejected {
        event: InputEvent,
        reason: InputRejection,
    },
    InputFailed {
        error: HidError,
    },
    DeviceCommandCompleted {
        command: DeviceCommandId,
        result: Result<DeviceCommandResult, DeviceCommandFailure>,
    },
}

/// Output-worker interface and testing seam for the application-side manager.
///
/// The channel is std::sync::mpsc::sync_channel, using try_send. No
/// producer-side merging or delay occurs here. Full capacity panics for now.
/// One worker serializes device calls and merges only compatible queued motion,
/// without deliberately waiting to collect it. Keyboard transitions remain distinct.
pub trait HidOutputQueue {
    /// Register a bounded one-slot wakeup channel. Send a token after publishing
    /// any notification/state change, and once on registration for existing work.
    /// A full channel already holds a wakeup; never block waiting to send one.
    fn set_notification_wakeup(&mut self, wakeup: crossbeam_channel::Sender<()>);

    /// Immediately enqueue one committed event, regardless of connection state.
    /// Submission stamps the current output generation. The worker discards
    /// obsolete input and checks readiness before applying it. Reaching Ready
    /// after initialization invalidates input queued during connection recovery.
    /// Success is neither hardware completion nor TARGET delivery. No hardware
    /// or queue-space wait occurs.
    fn submit_output(&mut self, event: InputEvent) -> Result<(), OutputUnavailable>;

    /// Append neutral keyboard and both mouse reports after prior committed input.
    /// Clears held report state and fractions while retaining absolute position.
    /// Like input, an obsolete-generation release is discarded; reconnect sends
    /// unconditional neutral reports before reaching Ready.
    fn release_all(&mut self) -> Result<(), OutputUnavailable>;

    /// Returns an acceptance ID; completion arrives separately. Commands share
    /// the bounded FIFO and are validated when executed, in FIFO order.
    /// Generation filtering never cancels device commands or their results.
    /// Open includes synchronization and unconditional neutral keyboard/both
    /// mouse reports before Ready. A non-enumerated TARGET leaves the endpoint
    /// open in WaitingForTarget; a later status query initializes before Ready.
    /// Unsupported target-status queries permit Ready after neutralization,
    /// without claiming TARGET delivery. Initialization failure leaves input disabled.
    /// Close/reboot follow previously committed input and release work on a
    /// healthy connection. Connection failure discards pending input instead.
    fn submit_device_command(
        &mut self,
        command: DeviceCommand,
    ) -> Result<DeviceCommandId, DeviceCommandSubmitError>;

    /// Nonblocking. On connection failure the worker discards unsent input,
    /// disables forwarding, and reports the error without retrying uncertain input.
    /// State transitions, connection failures, and command completions use one
    /// notification FIFO. Each command reports its resulting state before its
    /// completion, even when unchanged. Only input rejections may coalesce.
    /// No per-input success notifications are generated.
    fn poll_notification(&mut self) -> Option<ManagerNotification>;

    /// Stop accepting output and request cleanup/exit after committed work while
    /// healthy, including neutralization and close. Never wait for I/O or join here.
    /// Report Stopped after cleanup; complete or cancel accepted device commands.
    fn request_shutdown(&mut self);
}

#[cfg(test)]
pub(crate) mod tests {
    use super::{ManagerNotification, ManagerState};

    /// Wait for a result/rejection or terminal state, ignoring progress updates.
    pub(crate) fn next_result(
        mut receive: impl FnMut() -> ManagerNotification,
    ) -> ManagerNotification {
        loop {
            let notification = receive();
            if matches!(notification, ManagerNotification::StateChanged(state) if state != ManagerState::Stopped)
            {
                continue;
            }
            return notification;
        }
    }
}
