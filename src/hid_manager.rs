//! Draft asynchronous HID manager interface.
//!
//! Application calls only enqueue commands. A manager thread owns delayed keys,
//! pressed state, and timers, submitting committed output to a hardware worker.
//! The synchronous InputPolicy is implemented separately. The manager thread,
//! channels, and timer driver are not implemented yet.

mod policy;

pub use policy::InputPolicy;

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
/// There is no separate forwarding-enabled state; readiness is checked when
/// processing input. Rejections and device results arrive through notifications.
pub trait HidManager {
    /// Immediately enqueue input for the manager. Success only means queued,
    /// not validated, committed to output, transmitted, or delivered to TARGET.
    /// Processing, delayed-key timing, and validation all run on the manager thread.
    fn submit_input(&mut self, event: InputEvent) -> Result<(), InputSubmitError>;

    /// Immediately enqueue a release request after earlier manager commands.
    /// When processed, cancel/discard delayed keys, clear pressed state, and enqueue
    /// an output-worker release request behind committed input, preserving it.
    /// The worker constructs neutral keyboard and both mouse reports in FIFO order.
    /// This does not disable later submissions, which cannot overtake the releases.
    fn release_all(&mut self) -> Result<(), InputSubmitError>;

    /// Submits device control/status work to the output worker, returning acceptance only.
    /// Close/reboot first release input without waiting for hardware. Open is
    /// allowed only while closed or failed; no old input is replayed after it.
    fn submit_device_command(
        &mut self,
        command: DeviceCommand,
    ) -> Result<DeviceCommandId, DeviceCommandSubmitError>;

    /// Nonblocking. The manager processes device notifications and clears failed
    /// connection state independently of application polling. Failed-connection
    /// input is rejected; reconnect always starts with neutral reports.
    fn poll_notification(&mut self) -> Option<ManagerNotification>;

    /// Reject new submissions and enqueue manager shutdown. It discards delayed
    /// keys, queues releases, and stops the hardware worker before exiting itself.
    /// Returns immediately; Stopped means both threads have completed cleanup.
    fn request_shutdown(&mut self);
}
