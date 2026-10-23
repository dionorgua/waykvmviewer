use crate::device::Device;
use crate::discovery::discover;
use crate::hardware::{Ch9329HidTransport, Ms2130Metadata, V4lCapture};
use std::io;

/// Coordinates application behavior; currently only reports startup candidates.
pub struct Application;

impl Application {
    /// Discovers once and reports candidates without selecting or opening them.
    pub fn run(&self) -> io::Result<()> {
        let devices = discover()?;

        let controllers = Ch9329HidTransport::find(&devices);
        let metadata_devices = Ms2130Metadata::find(&devices);
        let captures = V4lCapture::find(&devices);

        log_candidates("HID controller", &controllers);
        log_candidates("Capture metadata", &metadata_devices);
        log_candidates("V4L capture", &captures);

        Ok(())
    }
}

fn log_candidates(label: &str, devices: &[&Device]) {
    log::info!("{label}: {} candidate(s)", devices.len());
    for device in devices {
        log::info!(
            "{label}: {} ({:04x}:{:04x})",
            device.devnode.display(),
            device.usb_id.vendor_id,
            device.usb_id.product_id,
        );
    }
}
