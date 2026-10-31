//! Asynchronous input policy and serialized output, on separate worker threads.
//!
//! Application calls only enqueue commands. A manager thread owns delayed keys,
//! pressed state, and timers, submitting committed output to a hardware worker.
//! ThreadedHidManager owns the manager thread; InputPolicy can also be exercised
//! synchronously with explicit time and a fake output queue.
//! Use ThreadedHidManager::spawn_with_wakeup to signal an application event loop
//! after notifications are published, without polling or an extra relay thread.

mod policy;
mod threaded;

pub use policy::InputPolicy;
pub use threaded::ThreadedHidManager;

use crate::hid_input::InputEvent;
use crate::hid_key::HidKey;
use crate::hid_output_queue::{
    DeviceCommand, DeviceCommandId, DeviceCommandSubmitError, ManagerNotification,
};
use std::time::Duration;

/// Restarted only when a new key extends a configured delayed prefix.
pub const KEY_DELAY_TIMEOUT: Duration = Duration::from_secs(1);

/// Ordered HID keys: Left Meta; Left Ctrl then Left Shift; Left Alt.
/// Right-side modifiers do not match these prefixes.
pub const DELAYED_KEY_PREFIXES: &[&[HidKey]] = &[
    &[HidKey::LeftMeta],
    &[HidKey::LeftCtrl, HidKey::LeftShift],
    &[HidKey::LeftAlt],
];

/// Immediate failure to enqueue a manager command, not a policy/device result.
/// Full queue capacity panics for now rather than waiting for free space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSubmitError {
    ManagerUnavailable,
    Stopping,
}

/// Application-side handle to a dedicated manager thread, with no device I/O.
///
/// The manager thread tracks delayed presses separately from committed holds.
/// It waits for input or its next timer deadline, independently of hardware I/O.
/// Policy has one owner: no shared pressed-state mutex, application timer hooks,
/// or public forwarding-session IDs. Full queues panic; LED support is deferred.
/// There is no separate forwarding-enabled state. The hardware worker checks
/// readiness when executing input; manager policy clears old delayed keys at
/// connection boundaries. Rejections and device results arrive through notifications.
pub trait HidManager {
    /// Immediately enqueue input for the manager. Success only means queued,
    /// not validated, committed to output, transmitted, or delivered to TARGET.
    /// The manager rejects input while unavailable before applying delayed-key
    /// policy; the hardware worker rechecks readiness when executing committed input.
    fn submit_input(&mut self, event: InputEvent) -> Result<(), InputSubmitError>;

    /// Immediately enqueue a release request after earlier manager commands.
    /// When processed, cancel/discard delayed keys, clear pressed state, and enqueue
    /// an output-worker release request behind committed input, preserving it.
    /// The worker constructs neutral keyboard and both mouse reports in FIFO order.
    /// This does not disable later submissions, which cannot overtake the releases.
    fn release_all(&mut self) -> Result<(), InputSubmitError>;

    /// Queue the capture-policy setting. Disabling flushes pending keys in FIFO
    /// order; this never changes either mouse interface or waits for hardware.
    fn set_key_delay_enabled(&mut self, enabled: bool) -> Result<(), InputSubmitError>;

    /// Submits device control/status work to the output worker, returning acceptance only.
    /// Close/reboot discard delayed keys; the output worker neutralizes earlier
    /// committed input in FIFO order. Open is allowed only while closed or failed.
    /// The manager assigns the ID before output submission; a later refusal is
    /// reported as DeviceCommandFailure::Submission. Multiple commands may queue
    /// without collecting earlier results. The hardware worker validates each
    /// command against the connection state when it executes. The caller receives
    /// results through poll_notification and owns command/result correlation;
    /// worker failure can leave accepted commands without an individual result.
    /// Old input is never replayed.
    fn submit_device_command(
        &mut self,
        command: DeviceCommand,
    ) -> Result<DeviceCommandId, DeviceCommandSubmitError>;

    /// Nonblocking. The manager processes device notifications and clears failed
    /// connection state independently of application polling. Failed-connection
    /// input is rejected; reconnect always starts with neutral reports. State
    /// changes, input rejections, and results use one bounded FIFO; a full FIFO
    /// panics for now, so the application must collect notifications regularly.
    fn poll_notification(&mut self) -> Option<ManagerNotification>;

    /// Reject new submissions and enqueue manager shutdown. It discards delayed
    /// keys and stops the hardware worker, which neutralizes committed input
    /// before closing. Returns immediately; Stopped follows output-owner cleanup.
    fn request_shutdown(&mut self);
}
