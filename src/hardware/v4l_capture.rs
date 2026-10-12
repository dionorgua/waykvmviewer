use super::find_candidates;
use crate::device::{Device, Subsystem, UsbId};

const SUPPORTED_USB_IDS: &[UsbId] = &[UsbId {
    vendor_id: 0x345f,
    product_id: 0x2132,
}];

/// V4L capture source; player integration is not implemented yet.
pub struct V4lCapture;

impl V4lCapture {
    /// Returns all compatible video candidates from a capture-filtered inventory.
    /// The application will select a candidate and handle ambiguity.
    pub fn find(devices: &[Device]) -> Vec<&Device> {
        find_candidates(devices, Subsystem::Video4Linux, SUPPORTED_USB_IDS)
    }
}
