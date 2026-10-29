#![forbid(unsafe_code)]

#[path = "support/usb_action.rs"]
pub mod usb_action;

mod hardware {
    mod interactive {
        use crate::usb_action::{TestResult, UsbAction, UsbEndpoint, request_usb, wait_for};
        use std::{
            io,
            path::PathBuf,
            thread::{self, JoinHandle},
            time::{Duration, Instant},
        };
        use waykvmviewer::{
            application::{capture::query_config, ui_status::UiStatus},
            discovery::discover,
            hardware::{V4lCapture, VideoMetadataStatus},
            ui::{self, Viewer},
        };
        use wayland_video::{PlaybackFailure, PlaybackState};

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

        fn capture_device() -> io::Result<Option<(PathBuf, PathBuf)>> {
            let devices = discover()?;
            let captures = V4lCapture::find(&devices);
            match captures.as_slice() {
                [] => Ok(None),
                [device] => Ok(Some((device.devnode.clone(), device.usb_syspath.clone()))),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Expected one KVM-Go capture endpoint, found {captures:?}"),
                )),
            }
        }

        fn start(viewer: &mut Viewer<'_>, path: PathBuf, attempt: Attempt) -> io::Result<Phase> {
            let requested = Instant::now();
            eprintln!(
                "[WAITING] {attempt:?} playback on {}: advancing frame timestamps (15 seconds)",
                path.display()
            );
            viewer.start(move || query_config(path))?;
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
