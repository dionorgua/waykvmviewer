mod ch9329_hid_transport;
pub mod ch9329_io;
pub mod ch9329_protocol;
pub mod ch9329_session;
mod device_failure;
mod extron_scaler;
mod extron_sis;
pub mod hid_connection;
pub mod hid_device;
pub mod hid_error;
pub mod hid_transport;
mod ms2109_decoder;
mod ms2109s_decoder;
mod ms2130_decoder;
mod ms2130s_decoder;
mod ms21xx_metadata;
mod ms21xx_protocol;
pub mod scaler;
pub mod scaler_backend;
pub mod scaler_monitor;
pub mod serial_byte_io;
pub mod serial_io;
mod v4l_capture;
pub mod video_metadata;
pub mod video_metadata_backend;

pub use ch9329_hid_transport::Ch9329HidTransport;
pub use ch9329_protocol::ControllerKind;
pub(crate) use device_failure::{DeviceFailure, permission_denied};
pub use extron_scaler::ExtronScaler;
pub use extron_scaler::ScalerProtocol;
pub use ms21xx_metadata::{MetadataProtocol, Ms21xxMetadata};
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
    use super::{Ms21xxMetadata, V4lCapture};
    use crate::device::{Device, Subsystem, UsbId, UsbIdentity};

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
            ("/dev/video8", Subsystem::Video4Linux, 0x345f, 0x2109),
            ("/dev/hidraw4", Subsystem::Hidraw, 0x345f, 0x2109),
        ]
        .map(|(path, subsystem, vendor_id, product_id)| Device {
            subsystem,
            devnode: path.into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id,
                    product_id,
                },
                syspath: "/sys/devices/test-usb".into(),
                link_speed_kbps: None,
            }),
            name: None,
        });

        assert_eq!(
            V4lCapture::find(&devices),
            vec![&devices[0], &devices[3], &devices[7], &devices[9]]
        );
        assert_eq!(
            Ms21xxMetadata::find(&devices),
            vec![&devices[1], &devices[4], &devices[8], &devices[10]]
        );
        assert_eq!(V4lCapture::find(&devices[2..7]), vec![&devices[3]]);
        assert_eq!(Ms21xxMetadata::find(&devices[2..7]), vec![&devices[4]]);
        assert!(V4lCapture::find(&[]).is_empty());
        assert!(Ms21xxMetadata::find(&[]).is_empty());
    }
}
