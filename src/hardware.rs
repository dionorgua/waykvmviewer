mod ch9329_hid_transport;
pub mod ch9329_io;
pub mod ch9329_protocol;
pub mod ch9329_session;
mod extron_scaler;
mod extron_sis;
pub mod hid_connection;
pub mod hid_device;
pub mod hid_error;
pub mod hid_transport;
mod ms2130_metadata;
mod ms2130_protocol;
pub mod scaler;
pub mod scaler_backend;
pub mod scaler_monitor;
pub mod serial_byte_io;
pub mod serial_io;
mod v4l_capture;
pub mod video_metadata;
pub mod video_metadata_backend;

pub use ch9329_hid_transport::Ch9329HidTransport;
pub use extron_scaler::ExtronScaler;
pub use ms2130_metadata::Ms2130Metadata;
pub use scaler_backend::ScalerBackend;
pub use scaler_monitor::{
    ScalerMonitorState, ScalerMonitorStatus, ScalerMonitorSubmitError, ScalerSample,
    ThreadedScalerMonitor,
};
pub use v4l_capture::V4lCapture;
pub use video_metadata::*;

fn find_candidates<'a>(
    devices: &'a [crate::device::Device],
    subsystem: crate::device::Subsystem,
    usb_ids: &[crate::device::UsbId],
) -> Vec<&'a crate::device::Device> {
    devices
        .iter()
        .filter(|device| device.matches(subsystem, usb_ids))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::{Ms2130Metadata, V4lCapture};
    use crate::device::{Device, Subsystem, UsbId};

    #[test]
    fn capture_and_metadata_match_their_own_subsystems() {
        // One shared inventory exercises both roles of the composite capture device.
        let devices = [
            ("/dev/video0", Subsystem::Video4Linux, 0x345f, 0x2132),
            ("/dev/hidraw0", Subsystem::Hidraw, 0x345f, 0x2132),
            ("/dev/ttyACM0", Subsystem::Tty, 0x345f, 0x2132),
            ("/dev/video2", Subsystem::Video4Linux, 0x345f, 0x2130),
            ("/dev/hidraw1", Subsystem::Hidraw, 0x345f, 0x2130),
            ("/dev/video4", Subsystem::Video4Linux, 0x1234, 0x2132),
            ("/dev/hidraw2", Subsystem::Hidraw, 0x1234, 0x2132),
            ("/dev/video6", Subsystem::Video4Linux, 0x345f, 0x2132),
            ("/dev/hidraw3", Subsystem::Hidraw, 0x345f, 0x2132),
        ]
        .map(|(path, subsystem, vendor_id, product_id)| Device {
            subsystem,
            devnode: path.into(),
            usb_syspath: "/sys/devices/test-usb".into(),
            usb_link_speed_kbps: None,
            usb_id: UsbId {
                vendor_id,
                product_id,
            },
        });

        assert_eq!(V4lCapture::find(&devices), vec![&devices[0], &devices[7]]);
        assert_eq!(
            Ms2130Metadata::find(&devices),
            vec![&devices[1], &devices[8]]
        );
        assert!(V4lCapture::find(&devices[2..7]).is_empty());
        assert!(Ms2130Metadata::find(&devices[2..7]).is_empty());
        assert!(V4lCapture::find(&[]).is_empty());
        assert!(Ms2130Metadata::find(&[]).is_empty());
    }
}
