use crate::device::Device;
use crate::discovery::discover;
use crate::hardware::{
    Ch9329HidTransport, Ms2130Metadata, ThreadedVideoMetadataMonitor, V4lCapture,
    VideoMetadataMonitor, VideoMetadataNotification, VideoMetadataState, VideoMetadataSubmitError,
};
use std::io;
use std::time::{Duration, Instant};
use wayland_video::{PlaybackFailure, PlaybackState, PlaybackStatus};

pub mod capture;
pub mod geometry;
mod recovery;

/// Coordinates startup selection and the native user window.
pub struct Application;

impl Application {
    /// Selects KVM-Go endpoints and supplies capture preparation to playback.
    pub fn run(&self) -> io::Result<()> {
        let devices = discover()?;
        let selected = select_startup_devices(&devices)?;

        log::info!(
            "Selected KVM-Go endpoints: HID={}, metadata={}, capture={}",
            selected.hid.devnode.display(),
            selected.metadata.devnode.display(),
            selected.capture.devnode.display(),
        );

        let mut capture_path = selected.capture.devnode.clone();
        let capture = capture_path.clone();
        let backend = Ms2130Metadata::new(Duration::from_secs(2)).map_err(|error| {
            io::Error::other(format!("Cannot create metadata backend: {error:?}"))
        })?;
        let mut metadata = ThreadedVideoMetadataMonitor::spawn(backend)?;
        metadata.open(selected.metadata.clone()).map_err(|error| {
            io::Error::other(format!("Cannot submit metadata connection: {error:?}"))
        })?;

        let mut geometry = geometry::SourceGeometry::default();
        let mut prepare_capture = Some(move || capture::query_config(capture));
        let mut recovery = None;
        let mut metadata_open_pending = true;
        let result = crate::ui::run_with(|viewer| {
            if let Some(prepare) = prepare_capture.take() {
                metadata.set_wakeup_callback(viewer.wakeup());
                recovery = Some(recovery::Recovery::spawn(viewer.wakeup())?);
                viewer.start(prepare)?;
            }
            if viewer.take_frame_hint() {
                metadata.request_burst();
            }
            while let Some(notification) = metadata.poll_notification() {
                match notification {
                    VideoMetadataNotification::Failure(error) => {
                        log::warn!("Video metadata failed: {error:?}");
                    }
                    VideoMetadataNotification::StateChanged(state) => {
                        log::debug!("Video metadata: {state:?}");
                        if matches!(
                            state,
                            VideoMetadataState::Ready | VideoMetadataState::Failed
                        ) {
                            metadata_open_pending = false;
                        }
                    }
                    VideoMetadataNotification::MetadataUpdated(_) => {}
                }
            }
            let mut status = metadata.current_status();
            if capture_needs_restart(viewer.current_status().as_ref()) {
                let path = capture_path.clone();
                log::info!(
                    "Restarting video capture after corrupted frames: {}",
                    path.display()
                );
                viewer.start(move || capture::query_config(path))?;
            }
            let capture_failed = capture_needs_recovery(viewer.current_status().as_ref())?;
            let metadata_failed =
                status.state == VideoMetadataState::Failed && !metadata_open_pending;
            // The scanner never selects a backend: these are the same concrete
            // matchers and owners selected at startup, with fresh node paths.
            let recovery = recovery.as_mut().expect("Recovery starts with playback");
            if let Some(devices) = recovery.take_inventory(Instant::now())? {
                if capture_failed {
                    match select_one("video capture", &V4lCapture::find(&devices)) {
                        Ok(device) => {
                            let path = device.devnode.clone();
                            capture_path = path.clone();
                            log::info!("Reconnecting video capture: {}", path.display());
                            viewer.start(move || capture::query_config(path))?;
                        }
                        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                            log::warn!("Cannot select capture replacement: {error}");
                        }
                        Err(error) => log::debug!("Waiting for video capture: {error}"),
                    }
                }
                if metadata_failed {
                    match select_one("capture metadata", &Ms2130Metadata::find(&devices)) {
                        Ok(device) => match metadata.open(device.clone()) {
                            Ok(()) => {
                                metadata_open_pending = true;
                                log::info!(
                                    "Reconnecting video metadata: {}",
                                    device.devnode.display()
                                );
                            }
                            Err(VideoMetadataSubmitError::QueueFull) => {}
                            Err(error) => {
                                return Err(io::Error::other(format!(
                                    "Cannot reconnect metadata: {error:?}"
                                )));
                            }
                        },
                        Err(error) if error.kind() == io::ErrorKind::InvalidData => {
                            log::warn!("Cannot select metadata replacement: {error}");
                        }
                        Err(error) => log::debug!("Waiting for video metadata: {error}"),
                    }
                }
                status = metadata.current_status();
            }
            if let Some(latest) = &status.latest {
                geometry.update(latest);
            }
            if let Some(capture) = viewer
                .current_status()
                .and_then(|status| status.capture_dimensions)
            {
                viewer.set_video_dimensions(geometry.dimensions(capture))?;
            }
            let playback_status = viewer.current_status();
            if playback_status.as_ref().is_some_and(|playback| {
                playback.state == PlaybackState::Playing && playback.failure.is_none()
            }) && status.state == VideoMetadataState::Ready
                && !metadata_open_pending
            {
                recovery.recovered();
            }
            viewer.set_video_metadata(status);
            recovery.update(
                Instant::now(),
                capture_needs_recovery(playback_status.as_ref())?
                    || (metadata_failed && !metadata_open_pending),
            )
        });
        // The window/input loop has finished, so joining an in-flight metadata
        // query here cannot block input dispatch or native playback teardown.
        metadata.request_shutdown();
        if let Some(recovery) = recovery {
            recovery.shutdown();
        }
        drop(metadata);
        result
    }
}

fn capture_needs_restart(status: Option<&PlaybackStatus>) -> bool {
    status.is_some_and(|status| {
        status.state == PlaybackState::Stopped
            && matches!(status.failure, Some(PlaybackFailure::CorruptedFrames(_)))
    })
}

fn capture_needs_recovery(status: Option<&PlaybackStatus>) -> io::Result<bool> {
    let Some(status) = status else {
        return Ok(false);
    };
    if status.state != PlaybackState::Stopped {
        return Ok(false);
    }
    match &status.failure {
        Some(PlaybackFailure::Startup { kind, message }) => {
            if matches!(
                kind,
                io::ErrorKind::Unsupported | io::ErrorKind::InvalidInput
            ) {
                Err(io::Error::new(*kind, message.clone()))
            } else {
                Ok(true)
            }
        }
        Some(PlaybackFailure::Disconnected(_)) => Ok(true),
        // A frame gap, media error, intentional stop, or unsafe cleanup does not
        // warrant opening another capture connection.
        _ => Ok(false),
    }
}

/// Selected endpoint metadata, not opened connections or verified readiness.
#[derive(Debug)]
struct StartupDevices<'a> {
    hid: &'a Device,
    metadata: &'a Device,
    capture: &'a Device,
}

fn select_startup_devices(devices: &[Device]) -> io::Result<StartupDevices<'_>> {
    let controllers = Ch9329HidTransport::find(devices);
    let metadata_devices = Ms2130Metadata::find(devices);
    let captures = V4lCapture::find(devices);

    log_candidates("HID controller", &controllers);
    log_candidates("Capture metadata", &metadata_devices);
    log_candidates("V4L capture", &captures);

    Ok(StartupDevices {
        hid: select_one("HID controller", &controllers)?,
        metadata: select_one("capture metadata", &metadata_devices)?,
        capture: select_one("video capture", &captures)?,
    })
}

fn select_one<'a>(role: &str, candidates: &[&'a Device]) -> io::Result<&'a Device> {
    match candidates {
        [] => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("No KVM-Go {role} endpoint found"),
        )),
        [device] => Ok(device),
        _ => {
            let paths = candidates
                .iter()
                .map(|device| device.devnode.display().to_string())
                .collect::<Vec<_>>()
                .join(", ");
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "Ambiguous KVM-Go {role}: expected one endpoint, found {}: {paths}",
                    candidates.len(),
                ),
            ))
        }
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

#[cfg(test)]
mod tests {
    use super::{capture_needs_recovery, capture_needs_restart, select_startup_devices};
    use crate::device::{Device, Subsystem, UsbId};
    use std::io;
    use std::path::Path;
    use wayland_video::{FrameState, PlaybackFailure, PlaybackState, PlaybackStatus};

    fn playback(state: PlaybackState, failure: Option<PlaybackFailure>) -> PlaybackStatus {
        PlaybackStatus {
            state,
            frames: FrameState::Stalled,
            capture_dimensions: Some((1920, 1080)),
            failure,
        }
    }

    #[test]
    fn corrupted_capture_reopens_only_after_cleanup_without_usb_rediscovery() {
        for state in [
            PlaybackState::Starting,
            PlaybackState::Playing,
            PlaybackState::Stopping,
            PlaybackState::Stopped,
        ] {
            let status = playback(
                state,
                Some(PlaybackFailure::CorruptedFrames("too many".into())),
            );
            assert_eq!(
                capture_needs_restart(Some(&status)),
                state == PlaybackState::Stopped
            );
            assert!(!capture_needs_recovery(Some(&status)).unwrap());
        }
        for failure in [
            None,
            Some(PlaybackFailure::Other("media error".into())),
            Some(PlaybackFailure::CleanupFailed(
                "cannot retire old stream".into(),
            )),
            Some(PlaybackFailure::Disconnected("USB removed".into())),
        ] {
            assert!(!capture_needs_restart(Some(&playback(
                PlaybackState::Stopped,
                failure
            ))));
        }
        assert!(!capture_needs_restart(None));
    }

    #[test]
    fn capture_replacement_waits_for_teardown_and_requires_a_connection_failure() {
        for state in [
            PlaybackState::Starting,
            PlaybackState::Playing,
            PlaybackState::Stopping,
        ] {
            assert!(
                !capture_needs_recovery(Some(&playback(
                    state,
                    Some(PlaybackFailure::Disconnected("USB removed".into())),
                )))
                .unwrap()
            );
        }
        assert!(
            capture_needs_recovery(Some(&playback(
                PlaybackState::Stopped,
                Some(PlaybackFailure::Disconnected("USB removed".into())),
            )))
            .unwrap()
        );
        for failure in [
            None,
            Some(PlaybackFailure::Other("media failed".into())),
            Some(PlaybackFailure::CleanupFailed(
                "cannot retire resources".into(),
            )),
        ] {
            assert!(
                !capture_needs_recovery(Some(&playback(PlaybackState::Stopped, failure))).unwrap()
            );
        }
        assert!(!capture_needs_recovery(None).unwrap());
        // HDMI loss and stalled frames do not imply USB loss.
        assert!(!capture_needs_recovery(Some(&playback(PlaybackState::Playing, None))).unwrap());
    }

    #[test]
    fn temporary_startup_failure_is_retried_but_unsupported_configuration_is_fatal() {
        for kind in [
            io::ErrorKind::NotFound,
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::Other,
        ] {
            assert!(
                capture_needs_recovery(Some(&playback(
                    PlaybackState::Stopped,
                    Some(PlaybackFailure::Startup {
                        kind,
                        message: "not ready".into()
                    })
                )))
                .unwrap()
            );
        }
        for kind in [io::ErrorKind::Unsupported, io::ErrorKind::InvalidInput] {
            let error = capture_needs_recovery(Some(&playback(
                PlaybackState::Stopped,
                Some(PlaybackFailure::Startup {
                    kind,
                    message: "unsupported mode".into(),
                }),
            )))
            .unwrap_err();
            assert_eq!(error.kind(), kind);
            assert_eq!(error.to_string(), "unsupported mode");
        }
    }

    fn inventory() -> Vec<Device> {
        [
            ("/dev/ttyACM19", Subsystem::Tty, 0x1a86, 0xfe0c),
            ("/dev/hidraw42", Subsystem::Hidraw, 0x345f, 0x2132),
            ("/dev/video24", Subsystem::Video4Linux, 0x345f, 0x2132),
        ]
        .map(|(path, subsystem, vendor_id, product_id)| Device {
            subsystem,
            devnode: path.into(),
            usb_id: UsbId {
                vendor_id,
                product_id,
            },
            usb_syspath: format!("/sys/devices/test-{vendor_id:04x}-{product_id:04x}").into(),
        })
        .into()
    }

    #[test]
    fn selects_endpoints_independently_of_order_node_numbers_and_unrelated_devices() {
        let mut devices = inventory();
        let unrelated = inventory().into_iter().map(|mut device| {
            device.usb_id.vendor_id = 0xffff;
            device.devnode.set_extension("unrelated");
            device
        });
        devices.extend(unrelated);
        devices.reverse();

        let selected = select_startup_devices(&devices).unwrap();
        assert_eq!(selected.hid.devnode, Path::new("/dev/ttyACM19"));
        assert_eq!(selected.metadata.devnode, Path::new("/dev/hidraw42"));
        assert_eq!(selected.capture.devnode, Path::new("/dev/video24"));
    }

    #[test]
    fn rejects_each_missing_role() {
        for (index, role) in ["HID controller", "capture metadata", "video capture"]
            .into_iter()
            .enumerate()
        {
            let mut devices = inventory();
            devices.remove(index);
            let error = select_startup_devices(&devices).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::NotFound);
            assert_eq!(
                error.to_string(),
                format!("No KVM-Go {role} endpoint found")
            );
        }
    }

    #[test]
    fn rejects_each_ambiguous_role_and_reports_all_candidate_paths() {
        for (index, role) in ["HID controller", "capture metadata", "video capture"]
            .into_iter()
            .enumerate()
        {
            let mut devices = inventory();
            let mut duplicate = inventory().remove(index);
            duplicate.devnode.set_extension("second");
            duplicate.usb_syspath.push("second-unit");
            devices.push(duplicate);
            let error = select_startup_devices(&devices).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            let message = error.to_string();
            assert!(message.contains(&format!("Ambiguous KVM-Go {role}")));
            assert!(message.contains("found 2:"));
            assert!(message.contains(&devices[index].devnode.display().to_string()));
            assert!(message.contains(&devices[3].devnode.display().to_string()));
        }
    }

    #[test]
    fn empty_inventory_is_a_startup_error() {
        let error = select_startup_devices(&[]).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(error.to_string().contains("HID controller"));
    }
}
