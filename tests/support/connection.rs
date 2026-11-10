use crate::support::target_hid::GrabbedTarget;
use crate::support::usb::{TestResult, UsbEndpoint, UsbFixture};
use crate::support::{
    DEFAULT_TRANSACTION_TIMEOUT, discover_controller, init_logging, open_session,
};
use evdev::KeyCode;
use std::time::{Duration, Instant};
use waykvmviewer::hardware::ch9329_protocol::{Command, ControllerIdentity, ControllerKind, Reply};
use waykvmviewer::hardware::ch9329_session::Ch9329Session;
use waykvmviewer::hardware::hid_error::HidError;

pub fn verify_connection_sequence(
    disconnect: &[UsbEndpoint],
    reconnect: &[UsbEndpoint],
) -> TestResult<()> {
    init_logging();
    let fixture = UsbFixture::discover()?;
    let device = discover_controller();
    let mut baseline = open_session(&device);
    let kind = fixture.controller_kind();
    let initial = query_info(&mut baseline, kind)?;
    if initial.payload[1] != 1 {
        return Err("TARGET must initially be enumerated".into());
    }
    // Retain the same HOST session for TARGET-only replug. A sequence
    // disconnecting HOST releases its session before touching the cables.
    let mut session = if disconnect.contains(&UsbEndpoint::Host) {
        drop(baseline);
        None
    } else {
        Some(baseline)
    };

    // Keep failures as values so both cables can be restored before
    // returning. No panicking assertions inside the cable-changing phase.
    let result = (|| -> TestResult<()> {
        for (index, endpoint) in disconnect.iter().enumerate() {
            fixture.request_usb_disconnect(*endpoint)?;
            verify_usb_state(&fixture, &disconnect[..=index], &[])?;
        }

        // A valid stale flag leaves the stream healthy. Save that failure
        // until TARGET has been restored and recovery has been checked.
        let mut status_failure = None;
        if let Some(session) = session.as_mut() {
            let reply = query_info(session, kind)?;
            verify_usb_state(&fixture, disconnect, &[])?;
            if reply.payload[1] != 0 {
                status_failure = Some(format!(
                    "{kind:?}: Linux observed TARGET absent, but GetInfo still reports enumerated: {reply:?}"
                ));
            }
        }

        for (index, endpoint) in reconnect.iter().enumerate() {
            fixture.request_usb_connect(*endpoint)?;
            let connected = &reconnect[..=index];
            verify_usb_state(&fixture, disconnect, connected)?;
            if *endpoint == UsbEndpoint::Host {
                // Rediscover the tty and construct one fresh synchronized
                // session. Protocol failures abort without retries.
                session = Some(open_synchronized_host(&fixture)?);
            }
            if let Some(session) = session.as_mut()
                && !fixture.is_present(UsbEndpoint::Target)?
            {
                let reply = query_info(session, kind)?;
                verify_usb_state(&fixture, disconnect, connected)?;
                if reply.payload[1] != 0 {
                    status_failure = Some(format!(
                        "Expected TARGET not enumerated with HOST alone: {reply:?}"
                    ));
                }
            }
        }

        let session = session
            .as_mut()
            .ok_or("Sequence ended without a HOST session")?;
        check_basic_communication(session, &fixture)?;
        verify_usb_state(&fixture, disconnect, reconnect)?;
        match status_failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    })();
    drop(session);

    // Attempt both restorations even if the phase or first restoration fails.
    let host_restored = fixture.request_usb_connect(UsbEndpoint::Host);
    let target_restored = fixture.request_usb_connect(UsbEndpoint::Target);
    if result.is_ok() && host_restored.is_ok() && target_restored.is_ok() {
        Ok(())
    } else {
        Err(format!(
            "Disconnect {disconnect:?}, reconnect {reconnect:?}: {result:?}; restore HOST: {host_restored:?}; restore TARGET: {target_restored:?}"
        ))
    }
}

/// Checks protocol communication and actual keyboard delivery on fresh TARGET nodes.
pub fn check_basic_communication(
    session: &mut Ch9329Session,
    fixture: &UsbFixture,
) -> TestResult<()> {
    check_target_enumerated(session, fixture.controller_kind())?;
    let mut target = GrabbedTarget::discover_and_grab(fixture)?;
    log::debug!(
        "Checking keyboard delivery with {} grabbed TARGET nodes",
        target.node_count()
    );
    check_keyboard_delivery(session, &mut target)
}

/// Status-only check for tests that already own TARGET grabs.
pub fn check_target_enumerated(
    session: &mut Ch9329Session,
    kind: ControllerKind,
) -> TestResult<()> {
    wait_target_enumerated(session, kind)?;
    let reply = query_info(session, kind)?;
    if reply.payload[1] != 1 {
        return Err(format!("TARGET enumeration lost: {reply:?}"));
    }
    Ok(())
}

/// Reused by connection checks and the standalone keyboard delivery test.
/// Caller retains the session and must dispose of it if this check fails.
pub fn check_keyboard_delivery(
    session: &mut Ch9329Session,
    target: &mut GrabbedTarget,
) -> TestResult<()> {
    let neutral = [0; 8];
    // USB HID usage 04 is A; Linux evdev uses KEY_A instead.
    let pressed = [0, 0, 0x04, 0, 0, 0, 0, 0];
    let mut connection_failed = false;
    let result = {
        let mut send = |report: &[u8; 8]| {
            let result = session.transact(Command::Keyboard, report);
            if matches!(&result, Err(HidError::ConnectionFailed(_))) {
                connection_failed = true;
            }
            result
                .map(|_| ())
                .map_err(|error| format!("Keyboard command failed: {error:?}"))
        };
        (|| -> TestResult<()> {
            send(&neutral)?;
            target.drain_events()?;
            target.check_key_released(KeyCode::KEY_A)?;
            send(&pressed)?;
            target.expect_keyboard_transitions(&[(KeyCode::KEY_A, 1)])?;
            send(&neutral)?;
            target.expect_keyboard_transitions(&[(KeyCode::KEY_A, 0)])
        })()
    };
    // Cleanup remains inside the grab lifetime. Never write to a failed stream.
    let cleanup = if connection_failed {
        Err("Keyboard cleanup not attempted: HOST connection failed".into())
    } else {
        session
            .transact(Command::Keyboard, &neutral)
            .map(|_| ())
            .map_err(|error| format!("Keyboard cleanup command failed: {error:?}"))
            .and_then(|()| target.drain_events())
            .and_then(|()| target.check_key_released(KeyCode::KEY_A))
    };
    if result.is_ok() && cleanup.is_ok() {
        Ok(())
    } else {
        Err(format!(
            "Keyboard delivery: {result:?}; cleanup: {cleanup:?}"
        ))
    }
}

pub fn open_synchronized_host(fixture: &UsbFixture) -> TestResult<Ch9329Session> {
    let io = fixture.open_host_io()?;
    Ch9329Session::new_for_controller(
        Box::new(io),
        DEFAULT_TRANSACTION_TIMEOUT,
        fixture.controller_kind(),
    )
    .map_err(|error| format!("Fresh HOST synchronization failed: {error:?}"))
}

fn verify_usb_state(
    fixture: &UsbFixture,
    disconnected: &[UsbEndpoint],
    reconnected: &[UsbEndpoint],
) -> TestResult<()> {
    for endpoint in [UsbEndpoint::Host, UsbEndpoint::Target] {
        let expected = !disconnected.contains(&endpoint) || reconnected.contains(&endpoint);
        if fixture.is_present(endpoint)? != expected {
            return Err(format!(
                "Unexpected {endpoint:?} USB state; expected connected={expected}"
            ));
        }
    }
    Ok(())
}

/// Validate the family, not equality between a board selector and a version byte.
/// Session transactions separately validate framing, payload length, and target flag.
pub fn check_controller_identity(
    info_byte: u8,
    expected: ControllerKind,
) -> TestResult<ControllerIdentity> {
    let identity = ControllerIdentity::from_info_byte(info_byte).ok_or_else(|| {
        format!("Unsupported GetInfo identity 0x{info_byte:02x}; expected {expected:?}")
    })?;
    if identity.kind() != expected {
        return Err(format!(
            "Expected controller {expected:?}, got {identity:?} (GetInfo identity 0x{info_byte:02x})"
        ));
    }
    Ok(identity)
}

fn query_info(session: &mut Ch9329Session, kind: ControllerKind) -> TestResult<Reply> {
    let reply = session
        .transact(Command::GetInfo, &[])
        .map_err(|error| format!("GetInfo failed: {error:?}"))?;
    check_controller_identity(reply.payload[0], kind)?;
    Ok(reply)
}

fn wait_target_enumerated(session: &mut Ch9329Session, kind: ControllerKind) -> TestResult<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if Instant::now() >= deadline {
            return Err(
                "TARGET USB appeared, but GetInfo did not report enumeration within five seconds"
                    .into(),
            );
        }
        let reply = query_info(session, kind)?;
        if reply.payload[1] == 1 {
            return Ok(());
        }
        // A valid not-enumerated observation may precede USB configuration.
        // Never retry a failed transaction or reopen the session here.
        std::thread::sleep(
            Duration::from_millis(100).min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_info_accepts_supported_identities_only_for_the_expected_family() {
        assert_eq!(
            check_controller_identity(1, ControllerKind::KvmGo).unwrap(),
            ControllerIdentity::KvmGo
        );
        for version in [0x30, 0x31, 0x38] {
            assert_eq!(
                check_controller_identity(version, ControllerKind::Ch9329).unwrap(),
                ControllerIdentity::Ch9329 { version }
            );
            let error = check_controller_identity(version, ControllerKind::KvmGo).unwrap_err();
            assert!(error.contains("Expected controller KvmGo"));
            assert!(error.contains(&format!("0x{version:02x}")));
        }
        assert!(
            check_controller_identity(1, ControllerKind::Ch9329)
                .unwrap_err()
                .contains("Expected controller Ch9329")
        );
        for unknown in [0, 2, 3, 0xff] {
            for kind in [ControllerKind::KvmGo, ControllerKind::Ch9329] {
                let error = check_controller_identity(unknown, kind).unwrap_err();
                assert!(error.contains("Unsupported GetInfo identity"));
                assert!(error.contains(&format!("0x{unknown:02x}")));
            }
        }
    }
}
