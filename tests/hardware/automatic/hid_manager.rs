//! Full manager-to-TARGET hardware checks.

use crate::support::target_hid::GrabbedTarget;
use crate::support::usb::{TestResult, UsbEndpoint, UsbFixture};
use crate::support::{DEFAULT_TRANSACTION_TIMEOUT, discover_controller, init_logging};
use evdev::KeyCode;
use std::time::Duration;
use waykvmviewer::hardware::Ch9329HidTransport;
use waykvmviewer::hid_input::{ButtonState, InputEvent};
use waykvmviewer::hid_key::HidKey;
use waykvmviewer::hid_manager::{HidManager, ThreadedHidManager};
use waykvmviewer::hid_output_queue::{
    DeviceCommand, DeviceCommandResult, ManagerNotification, ManagerState, ThreadedOutputQueue,
};

fn wait_manager_notification(
    manager: &mut impl HidManager,
    description: &str,
    mut expected: impl FnMut(&ManagerNotification) -> bool,
) -> TestResult<()> {
    let mut failure = None;
    crate::support::usb::wait_for(description, Duration::from_secs(30), || {
        // Bound each drain so unexpected notification traffic cannot
        // postpone the outer deadline. Retain failures through cleanup.
        for _ in 0..64 {
            let Some(notification) = manager.poll_notification() else {
                break;
            };
            log::debug!("HID manager: {notification:?}");
            if matches!(
                &notification,
                ManagerNotification::InputFailed { .. }
                    | ManagerNotification::InputRejected { .. }
                    | ManagerNotification::DeviceCommandCompleted { result: Err(_), .. }
            ) {
                failure.get_or_insert_with(|| format!("{description}: {notification:?}"));
            }
            if expected(&notification) {
                return match failure.take() {
                    Some(error) => Err(error),
                    None => Ok(Some(())),
                };
            }
            if matches!(
                notification,
                ManagerNotification::StateChanged(ManagerState::Stopped)
            ) {
                return Err(format!(
                    "{description}: manager stopped unexpectedly; prior failure: {failure:?}"
                ));
            }
        }
        Ok(None)
    })
}

#[test]
#[ignore = "requires both KVM-Go USB ends on this PC, TARGET input-node and HOST tty access, and no other controller/input-grabbing clients; grabs TARGET nodes and verifies threaded manager keyboard delivery, release_all, and shutdown releases"]
fn ch9329_threaded_manager_keyboard_and_release_all_reach_target() {
    init_logging();
    let fixture = UsbFixture::discover().expect("Connect both KVM-Go USB ends");
    // Grabs outlive the whole manager/output/backend chain, including
    // error cleanup. No low-level session sends input in this test.
    let mut target = GrabbedTarget::discover_and_grab(&fixture)
        .expect("TARGET input discovery or exclusive grab failed");
    let device = discover_controller();
    assert_eq!(
        device.usb_syspath(),
        Some(fixture.usb_path(UsbEndpoint::Host))
    );
    let backend =
        Ch9329HidTransport::new(DEFAULT_TRANSACTION_TIMEOUT).expect("Invalid CH9329 configuration");
    let output = ThreadedOutputQueue::spawn(backend).expect("Spawn HID output worker");
    let mut manager = ThreadedHidManager::spawn(output).expect("Spawn HID manager");
    let result = (|| -> TestResult<()> {
        let open = manager
            .submit_device_command(DeviceCommand::Open(device))
            .map_err(|error| format!("Queue manager Open: {error:?}"))?;
        let mut ready = false;
        let mut opened = false;
        wait_manager_notification(&mut manager, "manager Open completion", |notification| {
            match notification {
                ManagerNotification::StateChanged(state) => ready = *state == ManagerState::Ready,
                ManagerNotification::DeviceCommandCompleted { command, result }
                    if *command == open =>
                {
                    opened = matches!(result, Ok(DeviceCommandResult::Opened));
                    return true;
                }
                _ => {}
            }
            false
        })?;
        if !opened || !ready {
            return Err(format!(
                "Manager Open did not establish readiness: opened={opened}, ready={ready}"
            ));
        }
        target.drain_events()?;
        for key in [KeyCode::KEY_A, KeyCode::KEY_B, KeyCode::KEY_C] {
            target.check_key_released(key)?;
        }
        // Queue both transitions without waiting for either hardware send.
        for state in [ButtonState::Pressed, ButtonState::Released] {
            manager
                .submit_input(InputEvent::Key {
                    key: HidKey::A,
                    state,
                })
                .map_err(|error| format!("Queue keyboard A {state:?}: {error:?}"))?;
        }
        target.expect_keyboard_transitions(&[(KeyCode::KEY_A, 1), (KeyCode::KEY_A, 0)])?;
        manager
            .submit_input(InputEvent::Key {
                key: HidKey::B,
                state: ButtonState::Pressed,
            })
            .map_err(|error| format!("Queue keyboard B press: {error:?}"))?;
        target.expect_keyboard_transitions(&[(KeyCode::KEY_B, 1)])?;
        manager
            .release_all()
            .map_err(|error| format!("Queue release_all: {error:?}"))?;
        target.expect_keyboard_transitions(&[(KeyCode::KEY_B, 0)])?;
        target.check_key_released(KeyCode::KEY_B)?;
        manager
            .submit_input(InputEvent::Key {
                key: HidKey::C,
                state: ButtonState::Pressed,
            })
            .map_err(|error| format!("Queue keyboard C press: {error:?}"))?;
        target.expect_keyboard_transitions(&[(KeyCode::KEY_C, 1)])
    })();
    // Always request cleanup, even after setup/delivery failure. Stopped
    // follows backend destruction; keep the grab until releases are checked.
    manager.request_shutdown();
    let shutdown = wait_manager_notification(&mut manager, "manager shutdown", |notification| {
        matches!(
            notification,
            ManagerNotification::StateChanged(ManagerState::Stopped)
        )
    });
    let cleanup = (|| -> TestResult<()> {
        if result.is_ok() && shutdown.is_ok() {
            target.expect_keyboard_transitions(&[(KeyCode::KEY_C, 0)])?;
        }
        target.drain_events()?;
        for key in [KeyCode::KEY_A, KeyCode::KEY_B, KeyCode::KEY_C] {
            target.check_key_released(key)?;
        }
        Ok(())
    })();
    drop(manager);
    drop(target);
    assert!(
        result.is_ok() && shutdown.is_ok() && cleanup.is_ok(),
        "Threaded HID manager delivery: {result:?}; shutdown: {shutdown:?}; TARGET cleanup: {cleanup:?}"
    );
}
