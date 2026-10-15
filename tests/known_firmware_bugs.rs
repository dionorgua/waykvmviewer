#![forbid(unsafe_code)]

mod support;

// Separate filter namespace: ordinary hardware:: runs exclude these reproducers.
mod known_firmware_bugs {
    mod interactive {
        use crate::support::connection::verify_connection_sequence;
        use crate::support::usb::UsbEndpoint;

        // KVM-GO-001 reproducer: the disconnected assertion is expected to fail
        // on affected firmware. Reconnect and continued communication are still checked.
        #[test]
        #[ignore = "known KVM-GO-001 firmware bug reproducer; requires both KVM-Go USB ends on this PC and tty/TARGET input-node access; requests TARGET unplug/replug while HOST stays connected; verifies keyboard delivery after reconnect; expected to fail on affected firmware"]
        fn ch9329_target_unplug_and_replug_changes_enumeration() {
            verify_connection_sequence(&[UsbEndpoint::Target], &[UsbEndpoint::Target])
                .expect("TARGET unplug/replug failed (known firmware bug KVM-GO-001)");
        }
    }
}
