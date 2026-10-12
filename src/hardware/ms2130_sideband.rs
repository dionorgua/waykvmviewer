use super::find_candidates;
use crate::device::{Device, Subsystem, UsbId};

const SUPPORTED_USB_IDS: &[UsbId] = &[UsbId {
    vendor_id: 0x345f,
    product_id: 0x2132,
}];

/// MS2130 capture-control HID; connection handling is not implemented yet.
pub struct Ms2130Sideband;

impl Ms2130Sideband {
    /// Returns all compatible capture-control HID candidates from the inventory.
    /// The application will select a candidate and handle ambiguity.
    pub fn find(devices: &[Device]) -> Vec<&Device> {
        find_candidates(devices, Subsystem::Hidraw, SUPPORTED_USB_IDS)
    }
}
