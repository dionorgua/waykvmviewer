#![forbid(unsafe_code)]

#[path = "support/usb_action.rs"]
pub mod usb_action;

mod hardware {
    use std::{io, path::PathBuf};
    use waykvmviewer::{discovery::discover, hardware::V4lCapture};

    fn capture_device() -> io::Result<Option<(PathBuf, PathBuf)>> {
        let devices = discover()?;
        let captures = V4lCapture::find(&devices);
        match captures.as_slice() {
            [] => Ok(None),
            [device] => {
                let Some(usb) = device.usb.as_ref() else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Capture endpoint has no USB identity: {device:?}"),
                    ));
                };
                Ok(Some((device.devnode.clone(), usb.syspath.clone())))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("Expected one KVM-Go capture endpoint, found {captures:?}"),
            )),
        }
    }

    mod automatic {
        mod video {
            use super::super::capture_device;
            use gstreamer::{self as gst, prelude::*};
            use std::{
                io,
                time::{Duration, Instant},
            };
            use waykvmviewer::{
                application::ui_status::UiStatus,
                gpu::HardwareInventory,
                hardware::{V4lCapture, VideoMetadataStatus},
                ui,
            };
            use wayland_video::{
                CaptureConfig, CaptureFormat, DEFAULT_PLAYBACK_ORDER, PlaybackFailure,
                PlaybackState, recipes,
            };

            enum Phase {
                Start,
                Frames {
                    deadline: Instant,
                    first: Option<Instant>,
                },
                Stop {
                    deadline: Instant,
                },
                Done,
            }

            fn capture(format: CaptureFormat) -> io::Result<CaptureConfig> {
                let (device, _) = capture_device()?.ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::NotFound,
                        "Connect one KVM-Go HOST USB capture device",
                    )
                })?;
                let reported = V4lCapture::query_capabilities(&device)?;
                let builder = match format {
                    CaptureFormat::Nv12 => {
                        gst::Caps::builder("video/x-raw").field("format", "NV12")
                    }
                    CaptureFormat::Yuyv => {
                        gst::Caps::builder("video/x-raw").field("format", "YUY2")
                    }
                    CaptureFormat::Mjpeg => gst::Caps::builder("image/jpeg"),
                };
                let caps = builder
                    .field("width", 1920)
                    .field("height", 1080)
                    .field("framerate", gst::Fraction::new(60, 1))
                    .build();
                if !caps.can_intersect(&reported) {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!(
                            "{} does not advertise the test mode {caps}; use a USB connection supporting this mode",
                            device.display()
                        ),
                    ));
                }
                Ok(CaptureConfig { device, caps })
            }

            fn check_recipe(format: CaptureFormat) -> io::Result<()> {
                let _ = env_logger::Builder::from_env(
                    env_logger::Env::default().default_filter_or("warn,waykvmviewer=info"),
                )
                .is_test(true)
                .try_init();
                let order = DEFAULT_PLAYBACK_ORDER;
                let gpu = HardwareInventory::discover().playback_config(None);
                let candidates = recipes(format, order, &gpu)
                    .into_iter()
                    .map(|recipe| recipe.kind)
                    .collect::<Vec<_>>();
                if candidates.is_empty() {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        format!("No recipe for {format} in {order:?}"),
                    ));
                }
                eprintln!(
                    "[WAITING] {format} / {candidates:?}: two five-second playback runs with a complete stop between them. Inspect the image and resize the window; it closes automatically."
                );
                let mut phase = Phase::Start;
                let mut completed = 0;
                ui::run_with(|viewer| {
                    let now = Instant::now();
                    if let Some(status) = viewer.current_status() {
                        if let Some(error) = &status.failure
                            && !(matches!(error, PlaybackFailure::PathUnavailable { .. })
                                && status.state != PlaybackState::Stopped)
                        {
                            return Err(io::Error::other(format!(
                                "{format} / {candidates:?}: {error}"
                            )));
                        }
                        if let Some(path) = status.path
                            && !candidates.contains(&path)
                        {
                            return Err(io::Error::other(format!(
                                "Expected a path in {candidates:?}, got {path:?}"
                            )));
                        }
                        viewer.set_status(UiStatus::from_video(
                            Some(&status),
                            &VideoMetadataStatus::default(),
                        ));
                    }
                    match &mut phase {
                        Phase::Start => {
                            viewer.start(
                                DEFAULT_PLAYBACK_ORDER.to_vec(),
                                gpu.clone(),
                                move || capture(format),
                            )?;
                            phase = Phase::Frames {
                                deadline: now + Duration::from_secs(15),
                                first: None,
                            };
                        }
                        Phase::Frames { deadline, first } => {
                            if now >= *deadline {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "Sink frames did not advance for five seconds within the 15-second deadline",
                                ));
                            }
                            if let Some(last) = viewer.last_frame_at() {
                                let status = viewer.current_status().ok_or_else(|| {
                                    io::Error::other("Frames arrived without playback status")
                                })?;
                                let failed = status
                                    .attempt_failures
                                    .iter()
                                    .map(|(path, _)| *path)
                                    .collect::<Vec<_>>();
                                let expected_selected = candidates.get(failed.len()).copied();
                                if failed != candidates[..failed.len()]
                                    || status.path != expected_selected
                                {
                                    return Err(io::Error::other(format!(
                                        "Unexpected fallback history: {failed:?}, selected {:?}, candidates {candidates:?}",
                                        status.path
                                    )));
                                }
                                let initial = *first.get_or_insert_with(|| {
                                eprintln!(
                                    "[OK] {format} / {:?}: first sink buffer in run {}; previous failures: {:?}",
                                    status.path, completed + 1, status.attempt_failures
                                );
                                last
                            });
                                if last.saturating_duration_since(initial) >= Duration::from_secs(5)
                                {
                                    viewer.request_shutdown();
                                    phase = Phase::Stop {
                                        deadline: now + Duration::from_secs(15),
                                    };
                                }
                            }
                        }
                        Phase::Stop { deadline } => {
                            if viewer
                                .current_status()
                                .is_some_and(|status| status.state == PlaybackState::Stopped)
                            {
                                completed += 1;
                                eprintln!("[OK] {format}: run {completed} stopped cleanly");
                                phase = if completed == 2 {
                                    viewer.close();
                                    Phase::Done
                                } else {
                                    Phase::Start
                                };
                            } else if now >= *deadline {
                                return Err(io::Error::new(
                                    io::ErrorKind::TimedOut,
                                    "Playback did not stop within 15 seconds",
                                ));
                            }
                        }
                        Phase::Done => {}
                    }
                    Ok(Some(Duration::from_millis(50)))
                })?;
                if completed != 2 {
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "Window closed before both playback runs completed",
                    ));
                }
                Ok(())
            }

            #[test]
            #[ignore = "requires Wayland, one KVM-Go advertising NV12 1080p60, video permissions and GStreamer plugins; opens a window for two five-second runs; uses the default playback path order; close other capture clients and run hardware tests serially"]
            fn recipe_nv12() -> io::Result<()> {
                check_recipe(CaptureFormat::Nv12)
            }

            #[test]
            #[ignore = "requires Wayland, one KVM-Go advertising YUYV 1080p60, video permissions and GStreamer plugins; opens a window for two five-second runs; uses the default playback path order and permits fallback; close other capture clients and run hardware tests serially"]
            fn recipe_yuyv() -> io::Result<()> {
                check_recipe(CaptureFormat::Yuyv)
            }

            #[test]
            #[ignore = "requires Wayland, one KVM-Go advertising MJPEG 1080p60, video permissions and GStreamer plugins; opens a window for two five-second runs; uses the default playback path order; close other capture clients and run hardware tests serially"]
            fn recipe_mjpeg() -> io::Result<()> {
                check_recipe(CaptureFormat::Mjpeg)
            }

            #[test]
            #[ignore = "requires Wayland and one KVM-Go advertising MJPEG 1080p60; holds capture in a separate pipeline and verifies the player reports busy without trying another recipe; close other capture clients and run serially"]
            fn recipe_capture_busy_stops_fallback() -> io::Result<()> {
                let capture = capture(CaptureFormat::Mjpeg)?;
                let gpu = HardwareInventory::discover().playback_config(None);
                let expected = recipes(CaptureFormat::Mjpeg, DEFAULT_PLAYBACK_ORDER, &gpu)
                    .first()
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::Unsupported, "Test needs an MJPEG recipe")
                    })?
                    .kind;
                let owner = gst::parse::launch("v4l2src name=capture-owner io-mode=mmap ! capsfilter name=owner-mode ! fakesink sync=false")
                .map_err(io::Error::other)?.downcast::<gst::Pipeline>()
                .map_err(|_| io::Error::other("Capture owner is not a pipeline"))?;
                let source = owner
                    .by_name("capture-owner")
                    .ok_or_else(|| io::Error::other("Owner source missing"))?;
                source.set_property(
                    "device",
                    capture
                        .device
                        .to_str()
                        .ok_or_else(|| io::Error::other("Invalid capture path"))?,
                );
                owner
                    .by_name("owner-mode")
                    .ok_or_else(|| io::Error::other("Owner mode filter missing"))?
                    .set_property("caps", &capture.caps);
                let (sent, first_frame) = crossbeam_channel::bounded(1);
                source
                    .static_pad("src")
                    .ok_or_else(|| io::Error::other("Owner source pad missing"))?
                    .add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                        let _ = sent.try_send(());
                        gst::PadProbeReturn::Remove
                    })
                    .ok_or_else(|| io::Error::other("Owner probe could not be installed"))?;
                let result = (|| {
                    owner
                        .set_state(gst::State::Playing)
                        .map_err(io::Error::other)?;
                    first_frame
                        .recv_timeout(Duration::from_secs(5))
                        .map_err(|error| {
                            io::Error::other(format!(
                                "Capture owner did not receive a frame: {error}"
                            ))
                        })?;
                    eprintln!(
                        "[WAITING] Capture is held by the test; the player must stop after its first busy error."
                    );
                    let mut capture = Some(capture);
                    let mut verified = false;
                    let deadline = Instant::now() + Duration::from_secs(15);
                    ui::run_with(|viewer| {
                        if let Some(capture) = capture.take() {
                            viewer.start(
                                DEFAULT_PLAYBACK_ORDER.to_vec(),
                                gpu.clone(),
                                move || Ok(capture),
                            )?;
                        }
                        if let Some(status) = viewer.current_status()
                            && status.state == PlaybackState::Stopped
                        {
                            if status.path != Some(expected)
                                || status.attempt_failures.len() != 1
                                || !matches!(status.failure, Some(PlaybackFailure::Disconnected(_)))
                            {
                                return Err(io::Error::other(format!(
                                    "Busy capture incorrectly triggered fallback: {status:?}"
                                )));
                            }
                            eprintln!("[OK] Busy capture stopped the attempt list: {status:?}");
                            verified = true;
                            viewer.close();
                        } else if Instant::now() >= deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "Busy playback did not finish teardown",
                            ));
                        }
                        Ok(Some(Duration::from_millis(50)))
                    })?;
                    if !verified {
                        return Err(io::Error::new(
                            io::ErrorKind::Interrupted,
                            "Viewer closed before busy-capture verification",
                        ));
                    }
                    Ok(())
                })();
                let stopped = owner
                    .set_state(gst::State::Null)
                    .map(|_| ())
                    .map_err(io::Error::other);
                result.and(stopped)
            }
        }
    }

    mod interactive {
        use super::capture_device;
        use crate::usb_action::{TestResult, UsbAction, UsbEndpoint, request_usb, wait_for};
        use std::{
            io,
            path::PathBuf,
            thread::{self, JoinHandle},
            time::{Duration, Instant},
        };
        use waykvmviewer::{
            application::{capture::query_config, ui_status::UiStatus},
            gpu::HardwareInventory,
            hardware::VideoMetadataStatus,
            ui::{self, Viewer},
        };
        use wayland_video::{DEFAULT_PLAYBACK_ORDER, PlaybackFailure, PlaybackState};

        const FRAME_TIMEOUT: Duration = Duration::from_secs(15);
        const FRAME_PROGRESS: Duration = Duration::from_millis(500);
        const POLL_INTERVAL: Duration = Duration::from_millis(50);

        #[derive(Clone, Copy, Debug)]
        enum Attempt {
            Initial,
            Restarted,
        }

        enum Phase {
            Frames {
                attempt: Attempt,
                requested: Instant,
                first: Option<Instant>,
                deadline: Instant,
            },
            Request(UsbAction),
            Unplug {
                deadline: Instant,
            },
            Replug {
                deadline: Instant,
            },
            Stop {
                deadline: Instant,
            },
            Done,
        }

        fn request(action: UsbAction) -> io::Result<JoinHandle<TestResult<Duration>>> {
            thread::Builder::new()
                .name("viewer-test-usb".into())
                .spawn(move || request_usb(UsbEndpoint::Host, action))
        }

        fn join_request(task: JoinHandle<TestResult<Duration>>) -> io::Result<Duration> {
            task.join()
                .map_err(|_| io::Error::other("USB request worker panicked"))?
                .map_err(io::Error::other)
        }

        fn start(viewer: &mut Viewer<'_>, path: PathBuf, attempt: Attempt) -> io::Result<Phase> {
            let requested = Instant::now();
            eprintln!(
                "[WAITING] {attempt:?} playback on {}: advancing frame timestamps (15 seconds)",
                path.display()
            );
            let gpu = HardwareInventory::discover().playback_config(None);
            viewer.start(DEFAULT_PLAYBACK_ORDER.to_vec(), gpu, move || {
                query_config(path)
            })?;
            Ok(Phase::Frames {
                attempt,
                requested,
                first: None,
                deadline: requested + FRAME_TIMEOUT,
            })
        }

        #[test]
        #[ignore = "requires a Wayland session, one KVM-Go HOST USB connection, video-node permissions, GStreamer v4l2/wayland plugins, and no competing capture client; opens the viewer, requests HOST USB unplug/replug via hardware-test-usb or manual prompts while HDMI stays connected, and verifies frame arrival before/after restart"]
        fn viewer_frames_and_host_usb_reconnect() -> io::Result<()> {
            let _ = env_logger::Builder::from_env(
                env_logger::Env::default().default_filter_or("warn,waykvmviewer=info"),
            )
            .is_test(true)
            .try_init();
            let (initial_path, usb_path) = capture_device()?.ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "Connect one KVM-Go HOST USB cable and close other capture clients",
                )
            })?;
            let mut initial_path = Some(initial_path);
            let mut phase = Phase::Done;
            let mut finished = false;
            let mut usb_request: Option<JoinHandle<TestResult<Duration>>> = None;
            let mut host_restore_needed = false;

            let result = ui::run_with(|viewer| {
                if let Some(path) = initial_path.take() {
                    phase = start(viewer, path, Attempt::Initial)?;
                }
                let now = Instant::now();
                let status = viewer
                    .current_status()
                    .ok_or_else(|| io::Error::other("Viewer has no playback"))?;
                match &mut phase {
                    Phase::Frames {
                        attempt,
                        requested,
                        first,
                        deadline,
                    } => {
                        if let Some(error) = &status.failure {
                            return Err(io::Error::other(format!(
                                "{attempt:?} playback failed: {error}"
                            )));
                        }
                        if now >= *deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                format!(
                                    "{attempt:?} playback did not deliver advancing frames: {status:?}"
                                ),
                            ));
                        }
                        if let Some(last) = viewer.last_frame_at() {
                            if last < *requested {
                                return Err(io::Error::other(
                                    "A frame timestamp from the previous stream was retained",
                                ));
                            }
                            let first = *first.get_or_insert(last);
                            if last.saturating_duration_since(first) >= FRAME_PROGRESS
                                && status.state == PlaybackState::Playing
                            {
                                eprintln!(
                                    "[OK] {attempt:?} frame timestamps advanced by {:?}",
                                    last.duration_since(first)
                                );
                                phase = match attempt {
                                    Attempt::Initial => {
                                        eprintln!(
                                            "[WAITING] Disconnecting HOST USB; keep HDMI connected."
                                        );
                                        host_restore_needed = true;
                                        usb_request = Some(request(UsbAction::Disconnect)?);
                                        Phase::Request(UsbAction::Disconnect)
                                    }
                                    Attempt::Restarted => {
                                        viewer.request_shutdown();
                                        Phase::Stop {
                                            deadline: now + FRAME_TIMEOUT,
                                        }
                                    }
                                };
                            }
                        }
                    }
                    Phase::Request(action) => {
                        if usb_request.as_ref().is_some_and(|task| task.is_finished()) {
                            let timeout = join_request(
                                usb_request
                                    .take()
                                    .expect("Finished USB request owns its handle"),
                            )?;
                            phase = match action {
                                UsbAction::Disconnect => Phase::Unplug {
                                    deadline: now + timeout,
                                },
                                UsbAction::Connect => Phase::Replug {
                                    deadline: now + timeout,
                                },
                            };
                        }
                    }
                    Phase::Unplug { deadline } => {
                        if let Some(error) = &status.failure
                            && !matches!(error, PlaybackFailure::Disconnected(_))
                        {
                            return Err(io::Error::other(format!(
                                "Expected a capture disconnection, got: {error}"
                            )));
                        }
                        if !usb_path.try_exists()?
                            && status.state == PlaybackState::Stopped
                            && matches!(status.failure, Some(PlaybackFailure::Disconnected(_)))
                        {
                            eprintln!(
                                "[OK] HOST USB is absent; playback reported disconnected and stopped."
                            );
                            usb_request = Some(request(UsbAction::Connect)?);
                            phase = Phase::Request(UsbAction::Connect);
                        } else if now >= *deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                format!(
                                    "HOST USB removal and playback disconnection were not both observed: {status:?}"
                                ),
                            ));
                        }
                    }
                    Phase::Replug { deadline } => {
                        if now >= *deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "Capture endpoint did not return after HOST USB replug",
                            ));
                        }
                        if usb_path.try_exists()?
                            && let Some((path, returned_usb)) = capture_device()?
                        {
                            if returned_usb != usb_path {
                                return Err(io::Error::other(
                                    "Capture returned on a different USB port",
                                ));
                            }
                            host_restore_needed = false;
                            phase = start(viewer, path, Attempt::Restarted)?;
                        }
                    }
                    Phase::Stop { deadline } => {
                        if status.state == PlaybackState::Stopped {
                            if let Some(error) = &status.failure {
                                return Err(io::Error::other(format!(
                                    "Final playback shutdown failed: {error}"
                                )));
                            }
                            finished = true;
                            phase = Phase::Done;
                            viewer.close();
                        } else if now >= *deadline {
                            return Err(io::Error::new(
                                io::ErrorKind::TimedOut,
                                "Playback did not finish final shutdown",
                            ));
                        }
                    }
                    Phase::Done => {}
                }
                viewer.set_status(UiStatus::from_video(
                    viewer.current_status().as_ref(),
                    &VideoMetadataStatus::default(),
                ));
                Ok(Some(POLL_INTERVAL))
            });
            // Finish any in-flight action before restoring HOST, including when
            // the window was closed or playback failed during the helper call.
            let pending = usb_request.take().map(join_request).transpose();
            let restored = if !host_restore_needed && matches!(usb_path.try_exists(), Ok(true)) {
                Ok(())
            } else {
                request_usb(UsbEndpoint::Host, UsbAction::Connect)
                    .and_then(|timeout| {
                        wait_for("HOST USB restoration after viewer test", timeout, || {
                            usb_path
                                .try_exists()
                                .map(|present| present.then_some(()))
                                .map_err(|error| format!("Observe capture USB ancestor: {error}"))
                        })
                    })
                    .map_err(io::Error::other)
            };
            if result.is_err() || pending.is_err() || restored.is_err() {
                return Err(io::Error::other(format!(
                    "Viewer test: {result:?}; pending USB request: {pending:?}; HOST restoration: {restored:?}"
                )));
            }
            if !finished {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Viewer closed before the reconnect test completed",
                ));
            }
            Ok(())
        }
    }
}
