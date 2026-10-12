use super::find_candidates;
use crate::device::{Device, Subsystem, UsbId};

const SUPPORTED_USB_IDS: &[UsbId] = &[UsbId {
    vendor_id: 0x1a86,
    product_id: 0xfe0c,
}];

/// HID controller targeting KVM-Go's CH9329-like HOST serial firmware.
/// Connection handling and compatibility with original CH9329 hardware are not
/// implemented or verified yet.
pub struct Ch9329HidController;

impl Ch9329HidController {
    /// Returns all HOST serial controller candidates from the inventory.
    /// The application will select a candidate and handle ambiguity.
    pub fn find(devices: &[Device]) -> Vec<&Device> {
        find_candidates(devices, Subsystem::Tty, SUPPORTED_USB_IDS)
    }
}

#[cfg(test)]
mod tests {
    use super::Ch9329HidController;
    use crate::device::{Device, Subsystem, UsbId};

    fn device(path: &str, subsystem: Subsystem, vendor_id: u16, product_id: u16) -> Device {
        Device {
            subsystem,
            devnode: path.into(),
            usb_id: UsbId {
                vendor_id,
                product_id,
            },
        }
    }

    #[test]
    fn returns_all_host_serial_candidates() {
        let devices = [
            device("/dev/ttyACM0", Subsystem::Tty, 0x1a86, 0xfe0c),
            device("/dev/input/event0", Subsystem::Input, 0x1a86, 0xfe00),
            device("/dev/hidraw0", Subsystem::Hidraw, 0x1a86, 0xfe0c),
            device("/dev/ttyACM1", Subsystem::Tty, 0x1234, 0xfe0c),
            device("/dev/ttyACM2", Subsystem::Tty, 0x1a86, 0xfe00),
            device("/dev/ttyACM9", Subsystem::Tty, 0x1a86, 0xfe0c),
        ];

        assert_eq!(
            Ch9329HidController::find(&devices),
            vec![&devices[0], &devices[5]]
        );
        assert!(Ch9329HidController::find(&devices[1..5]).is_empty());
    }

    #[test]
    fn empty_inventory_has_no_candidates() {
        assert!(Ch9329HidController::find(&[]).is_empty());
    }
}
