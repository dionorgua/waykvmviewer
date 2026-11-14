//! Fixed startup scaler role, source policy, and best-effort retained geometry.

use super::{
    geometry::{ScalerGeometry, ScalerGeometryStatus},
    information,
    ui_status::{
        ScalerConnection, ScalerStatus as UiScalerStatus, SourceStatus, UiStatus, VideoProblem,
        VideoStatus,
    },
};
use crate::{
    device::Device,
    hardware::{
        ExtronScaler, ScalerMonitorState, ScalerMonitorStatus, ScalerMonitorSubmitError,
        ScalerProtocol, SignalState, ThreadedScalerMonitor, VideoMetadataState,
        VideoMetadataStatus, scaler::ScalerDimensions,
    },
};
use std::{io, time::Duration};

pub(super) struct Control {
    monitor: ThreadedScalerMonitor,
    device: Device,
    opening_after: Option<u64>,
    pub view: View,
}

impl Control {
    pub fn spawn(
        device: Device,
        wakeup: impl Fn() + Send + 'static,
        protocol: Option<ScalerProtocol>,
        baud_rate: Option<u32>,
    ) -> io::Result<Self> {
        let backend = ExtronScaler::new(Duration::from_secs(3))
            .map_err(|error| io::Error::other(error.to_string()))?
            .with_protocol(protocol)
            .with_baud_rate(baud_rate);
        let mut monitor = ThreadedScalerMonitor::spawn(backend)?;
        monitor.set_wakeup_callback(wakeup);
        let mut control = Self {
            monitor,
            device: device.clone(),
            opening_after: None,
            view: View::default(),
        };
        control.reopen(device).map_err(|error| {
            io::Error::other(format!("Cannot submit scaler initialization: {error:?}"))
        })?;
        Ok(control)
    }

    pub fn poll(&mut self) {
        if let Some(status) = self.monitor.poll_notification() {
            if status.state != self.view.status.state
                || status.generation != self.view.status.generation
            {
                log::debug!(
                    "Scaler: {:?}, generation {}",
                    status.state,
                    status.generation
                );
                if status.state == ScalerMonitorState::Failed
                    && let Some(error) = &status.last_error
                {
                    log::warn!("Scaler communication failed: {error}");
                }
                if status.state == ScalerMonitorState::Ready
                    && let Some(identity) = &status.identity
                {
                    log::info!(
                        "Scaler ready: {}, firmware {}",
                        identity.model,
                        identity.firmware
                    );
                }
            }
            self.opening_after = pending_open(self.opening_after, &status);
            self.view.update(status);
        }
    }

    pub fn needs_recovery(&self) -> bool {
        self.opening_after.is_none()
            && matches!(
                self.view.status.state,
                ScalerMonitorState::Failed | ScalerMonitorState::Closed
            )
    }

    pub fn connected(&self) -> bool {
        self.view.status.state == ScalerMonitorState::Ready && self.opening_after.is_none()
    }

    pub fn reopen(&mut self, device: Device) -> Result<(), ScalerMonitorSubmitError> {
        let generation = self.monitor.current_status().generation;
        self.monitor.open(device.clone())?;
        self.opening_after = Some(generation);
        self.device = device;
        Ok(())
    }

    /// Close the live connection before reopening it. A plain open request is
    /// rejected while the monitor is already connected.
    pub fn reset(&mut self) -> Result<(), ScalerMonitorSubmitError> {
        let generation = self.monitor.current_status().generation;
        self.monitor.close()?;
        self.opening_after = Some(generation);
        match self.monitor.open(self.device.clone()) {
            Ok(()) => Ok(()),
            Err(error) => {
                self.opening_after = None;
                Err(error)
            }
        }
    }

    pub fn request_shutdown(&mut self) {
        self.monitor.request_shutdown();
    }

    pub fn information(&self) -> String {
        let ui = self.view.ui_status();
        let state = match ui.connection {
            ScalerConnection::Ready => "ready",
            ScalerConnection::Connecting => "connecting",
            ScalerConnection::Degraded => "status unavailable",
            ScalerConnection::Disconnected => "disconnected",
        };
        let input = ui.input.as_deref().unwrap_or("Unknown");
        let source = if self.view.fresh_signal() == Some(false) {
            "No signal".into()
        } else {
            self.view.source_timing.dimensions.map_or_else(
                || "Unknown".into(),
                |dimensions| {
                    format!(
                        "{}x{}, {} Hz",
                        dimensions.width,
                        dimensions.height,
                        self.view
                            .source_timing
                            .vertical_hz
                            .map_or_else(|| "Unknown".into(), |rate| rate.to_string()),
                    )
                },
            )
        };
        let output = self
            .view
            .status
            .latest
            .as_ref()
            .and_then(|sample| sample.status.output_timing)
            .map_or_else(
                || "Unknown".into(),
                |timing| {
                    format!(
                        "{}x{}, {:.2} Hz{}",
                        timing.dimensions.width,
                        timing.dimensions.height,
                        f64::from(timing.rate_hundredths_hz) / 100.0,
                        if timing.interlaced { " interlaced" } else { "" }
                    )
                },
            );
        format!(
            "Scaler:           {} ({state})\nScaler control:   {}\nScaler input:     {input} ({source})\nScaler output:    {output}\nScaler mapping:   {}",
            ui.model,
            information::endpoint(Some(&self.device), self.connected()),
            if self.view.geometry().is_some() {
                "Available (best effort)"
            } else {
                "Unknown; using Scale settings"
            }
        )
    }
}

fn pending_open(after: Option<u64>, status: &ScalerMonitorStatus) -> Option<u64> {
    after.filter(|generation| {
        status.state != ScalerMonitorState::Stopped
            && (status.generation == *generation
                || !matches!(
                    status.state,
                    ScalerMonitorState::Ready | ScalerMonitorState::Failed
                ))
    })
}

#[derive(Default)]
struct SourceTiming {
    dimensions: Option<ScalerDimensions>,
    vertical_hz: Option<f32>,
}

impl SourceTiming {
    fn update(&mut self, dimensions: Option<ScalerDimensions>, vertical_hz: Option<f32>) {
        if let Some(dimensions) = dimensions.filter(|d| d.width > 0 && d.height > 0) {
            self.dimensions = Some(dimensions);
        }
        if let Some(rate) = vertical_hz.filter(|rate| rate.is_finite() && *rate > 0.0) {
            self.vertical_hz = Some(rate);
        }
    }

    fn status(&self) -> SourceStatus {
        if self.dimensions.is_none() && self.vertical_hz.is_none() {
            return SourceStatus::Unavailable;
        }
        SourceStatus::Available {
            width: self.dimensions.map_or(0, |d| d.width),
            height: self.dimensions.map_or(0, |d| d.height),
            fps: self.vertical_hz.unwrap_or(0.0),
            pixel_clock_mhz: 0.0,
        }
    }
}

#[derive(Default)]
pub(super) struct View {
    status: ScalerMonitorStatus,
    /// Timing can be known even when no complete geometry is available.
    source_timing: SourceTiming,
    /// One retained observation shared by transformation and the Scale panel.
    geometry: Option<ScalerGeometry>,
}

impl View {
    pub fn update(&mut self, status: ScalerMonitorStatus) {
        self.status = status;
        if let Some(sample) = self
            .status
            .latest
            .as_ref()
            .filter(|sample| sample.generation == self.status.generation)
        {
            let reading = &sample.status;
            self.source_timing
                .update(reading.input_dimensions, reading.vertical_hz);
        }
        if let Some(geometry) = self.observed_geometry() {
            self.geometry = Some(geometry);
        }
    }

    fn observed_geometry(&self) -> Option<ScalerGeometry> {
        let reading = &self
            .status
            .latest
            .as_ref()
            .filter(|sample| sample.generation == self.status.generation)?
            .status;
        let source = reading
            .input_dimensions
            .filter(|d| d.width > 0 && d.height > 0)?;
        let output = reading.output_timing?.dimensions;
        if output.width == 0 || output.height == 0 {
            return None;
        }
        Some(ScalerGeometry {
            source_dimensions: (u32::from(source.width), u32::from(source.height)),
            output_dimensions: (u32::from(output.width), u32::from(output.height)),
            mapping: reading.geometry?,
        })
    }

    pub fn geometry_status(&self) -> ScalerGeometryStatus {
        if self.fresh_signal() == Some(true)
            && let Some(geometry) = self.observed_geometry()
        {
            ScalerGeometryStatus::Current(geometry)
        } else {
            self.geometry.map_or(
                ScalerGeometryStatus::Unavailable,
                ScalerGeometryStatus::Retained,
            )
        }
    }

    pub fn geometry(&self) -> Option<ScalerGeometry> {
        self.geometry
    }

    pub fn source_dimensions(&self) -> Option<(u32, u32)> {
        self.source_timing
            .dimensions
            .map(|d| (u32::from(d.width), u32::from(d.height)))
    }

    pub fn model(&self) -> &str {
        self.status
            .identity
            .as_ref()
            .map_or("Extron scaler", |identity| identity.model.as_str())
    }

    fn fresh_signal(&self) -> Option<bool> {
        let sample = self.status.latest.as_ref().filter(|sample| {
            self.status.state == ScalerMonitorState::Ready
                && self.status.last_error.is_none()
                && sample.generation == self.status.generation
        })?;
        sample.status.signal.map(|signal| signal.present)
    }

    fn ui_status(&self) -> UiScalerStatus {
        let connection = match self.status.state {
            ScalerMonitorState::Opening => ScalerConnection::Connecting,
            ScalerMonitorState::Ready if self.status.last_error.is_some() => {
                ScalerConnection::Degraded
            }
            // Ready means validated communication, including while a source
            // notification has invalidated observations pending refresh.
            ScalerMonitorState::Ready => ScalerConnection::Ready,
            _ => ScalerConnection::Disconnected,
        };
        let input = self.status.latest.as_ref().map(|sample| {
            self.status
                .identity
                .as_ref()
                .and_then(|identity| identity.input_name(sample.status.selected_input))
                .map(str::to_owned)
                .unwrap_or_else(|| format!("Input {}", sample.status.selected_input.number()))
        });
        UiScalerStatus {
            connection,
            model: self.model().into(),
            input,
        }
    }

    pub fn apply_ui(
        &self,
        ui: &mut UiStatus,
        downstream: &VideoMetadataStatus,
        playback: Option<&wayland_video::PlaybackStatus>,
    ) {
        ui.scaler = Some(self.ui_status());
        // Never substitute scaler-output/capture timing for hidden TARGET timing.
        ui.source = match self.fresh_signal() {
            Some(false) => SourceStatus::NoSignal,
            _ => self.source_timing.status(),
        };
        match self.fresh_signal() {
            Some(false) if playback.is_some_and(super::ui_status::playback_available) => {
                // Scaler-generated no-signal frames stay live under this overlay.
                ui.video = VideoStatus::NoSignal;
                ui.video_problem = Some(VideoProblem::NoSignal);
            }
            Some(true)
                if playback.is_some_and(super::ui_status::playback_available)
                    && downstream.state == VideoMetadataState::Ready
                    && downstream
                        .latest
                        .is_some_and(|reading| reading.signal == SignalState::Absent) =>
            {
                ui.video = VideoStatus::NoSignal;
                ui.video_problem = Some(VideoProblem::ScalerOutputMissing);
            }
            // Serial loss does not assert stale source absence or cover live video.
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::geometry::{
        AspectRatio, ScaleMode, ScaleSettings, SourceGeometry, VideoGeometry,
    };
    use crate::hardware::{
        ScalerSample, VideoMetadata,
        scaler::{
            ScalerDimensions, ScalerError, ScalerIdentity, ScalerInput, ScalerInputDescriptor,
            ScalerOutputTiming, ScalerSignalObservation, ScalerStatus,
        },
    };
    use crate::video_geometry::{NormalizedRect, TargetGeometry};
    use std::{sync::Arc, time::Instant};
    use wayland_video::{FrameState, PlaybackState, PlaybackStatus};

    const HDMI: ScalerInput = ScalerInput::new(3).unwrap();
    const INPUTS: &[ScalerInputDescriptor] = &[ScalerInputDescriptor {
        id: HDMI,
        name: "HDMI",
    }];

    fn snapshot(present: bool) -> ScalerMonitorStatus {
        ScalerMonitorStatus {
            state: ScalerMonitorState::Ready,
            generation: 1,
            identity: Some(ScalerIdentity {
                model: "DSC 301 HD".into(),
                part_number: "60-1253-01".into(),
                firmware: "1.28".into(),
                inputs: INPUTS,
            }),
            latest: Some(ScalerSample {
                generation: 1,
                status: ScalerStatus {
                    selected_input: HDMI,
                    signal: Some(ScalerSignalObservation {
                        present,
                        sampled_at: Instant::now(),
                    }),
                    input_dimensions: present.then_some(ScalerDimensions {
                        width: 1024,
                        height: 768,
                    }),
                    vertical_hz: present.then_some(75.0),
                    output_timing: Some(ScalerOutputTiming {
                        dimensions: ScalerDimensions {
                            width: 1920,
                            height: 1080,
                        },
                        rate_hundredths_hz: 6000,
                        interlaced: false,
                    }),
                    geometry: present.then_some(TargetGeometry::uncropped(
                        NormalizedRect::new(0.125, 0.0, 0.75, 1.0).unwrap(),
                    )),
                    sampled_at: Instant::now(),
                },
            }),
            last_error: None,
        }
    }

    fn downstream(signal: SignalState) -> VideoMetadataStatus {
        VideoMetadataStatus {
            state: VideoMetadataState::Ready,
            latest: Some(VideoMetadata {
                signal,
                width: 1920,
                height: 1080,
                fps: 60.0,
                pixel_clock_mhz: 148.5,
                last_updated: Instant::now(),
            }),
        }
    }

    fn playback() -> PlaybackStatus {
        PlaybackStatus {
            state: PlaybackState::Playing,
            frames: FrameState::Recent,
            fps_hundredths: Some(6000),
            capture_dimensions: Some((1920, 1080)),
            capture_format: None,
            capture_frame_rate: Some((60, 1)),
            path: None,
            attempt_failures: Vec::new(),
            failure: None,
        }
    }

    fn ui(view: &View, downstream: &VideoMetadataStatus, playback: &PlaybackStatus) -> UiStatus {
        let mut ui = UiStatus::from_video(Some(playback), downstream);
        view.apply_ui(&mut ui, downstream, Some(playback));
        ui
    }

    #[test]
    fn source_timing_and_input_label_come_from_scaler_not_capture_output() {
        let mut view = View::default();
        view.update(snapshot(true));
        let ui = ui(&view, &downstream(SignalState::Present), &playback());
        assert_eq!(
            ui.source,
            SourceStatus::Available {
                width: 1024,
                height: 768,
                fps: 75.0,
                pixel_clock_mhz: 0.0
            }
        );
        let scaler = ui.scaler.unwrap();
        assert_eq!(scaler.model, "DSC 301 HD");
        assert_eq!(scaler.input.as_deref(), Some("HDMI"));
        assert_eq!(scaler.connection, ScalerConnection::Ready);
        assert_eq!(ui.video, VideoStatus::Receiving);
        assert_eq!(ui.video_problem, None);
    }

    #[test]
    fn source_absence_overlays_live_scaler_screen_and_stopped_frames() {
        let mut view = View::default();
        view.update(snapshot(false));
        for frames in [FrameState::Recent, FrameState::Stalled] {
            for signal in [SignalState::Present, SignalState::Absent] {
                let mut playback = playback();
                playback.frames = frames;
                let ui = ui(&view, &downstream(signal), &playback);
                assert_eq!(ui.video_problem, Some(VideoProblem::NoSignal));
                assert_eq!(ui.video, VideoStatus::NoSignal);
                assert_eq!(ui.source, SourceStatus::NoSignal);
                assert_eq!(ui.scaler.unwrap().connection, ScalerConnection::Ready);
            }
        }
        let mut missing_metadata = downstream(SignalState::Present);
        missing_metadata.state = VideoMetadataState::Failed;
        let mut stalled = playback();
        stalled.frames = FrameState::Stalled;
        assert_eq!(
            ui(&view, &missing_metadata, &stalled).video_problem,
            Some(VideoProblem::NoSignal)
        );
    }

    #[test]
    fn source_refresh_keeps_connection_ready_without_asserting_stale_signal() {
        for present in [true, false] {
            let mut view = View::default();
            view.update(snapshot(present));
            let retained = view.geometry();
            let mut changed = snapshot(present);
            let reading = &mut changed.latest.as_mut().unwrap().status;
            // Reconfig invalidates the source while the connection stays open.
            reading.signal = None;
            reading.input_dimensions = None;
            reading.vertical_hz = None;
            reading.geometry = None;
            view.update(changed);
            let shown = ui(&view, &downstream(SignalState::Present), &playback());
            assert_eq!(shown.scaler.unwrap().connection, ScalerConnection::Ready);
            assert_eq!(view.fresh_signal(), None);
            assert_ne!(shown.video_problem, Some(VideoProblem::NoSignal));
            assert_eq!(view.geometry(), retained);

            view.update(snapshot(!present));
            assert_eq!(view.ui_status().connection, ScalerConnection::Ready);
            assert_eq!(view.fresh_signal(), Some(!present));
        }
    }

    #[test]
    fn connection_health_tracks_validated_communication_before_source_is_known() {
        let mut view = View::default();
        let mut status = snapshot(false);
        status.latest = None;
        for (state, expected) in [
            (ScalerMonitorState::Opening, ScalerConnection::Connecting),
            (ScalerMonitorState::Ready, ScalerConnection::Ready),
            (ScalerMonitorState::Failed, ScalerConnection::Disconnected),
        ] {
            status.state = state;
            view.update(status.clone());
            assert_eq!(view.ui_status().connection, expected);
            assert_eq!(view.fresh_signal(), None);
        }
    }

    #[test]
    fn transformations_and_scale_details_share_retained_geometry() {
        let resolve = |view: &View, mode| -> VideoGeometry {
            let mut source = SourceGeometry::default();
            if let Some(dimensions) = view.source_dimensions() {
                source.update_dimensions(dimensions);
            }
            source
                .resolve_with_scaler(
                    ScaleSettings {
                        mode,
                        ..ScaleSettings::default()
                    },
                    Some((1920, 1080)),
                    view.geometry(),
                )
                .unwrap()
        };
        let mut view = View::default();
        assert_eq!(view.geometry_status(), ScalerGeometryStatus::Unavailable);
        assert_eq!(view.geometry(), None);
        let initial = snapshot(true);
        view.update(initial.clone());
        let ScalerGeometryStatus::Current(original) = view.geometry_status() else {
            panic!("expected current geometry");
        };
        assert_eq!(original.source_dimensions, (1024, 768));
        assert_eq!(original.output_dimensions, (1920, 1080));
        let previous = [ScaleMode::ScaleToAspect, ScaleMode::PreserveCaptureAspect]
            .map(|mode| (mode, resolve(&view, mode)));

        let mut changed = initial;
        let reading = &mut changed.latest.as_mut().unwrap().status;
        reading.input_dimensions = Some(ScalerDimensions {
            width: 1920,
            height: 1080,
        });
        reading.output_timing.as_mut().unwrap().dimensions = ScalerDimensions {
            width: 1280,
            height: 1024,
        };
        reading.vertical_hz = Some(60.0);
        reading.geometry = None;
        view.update(changed.clone());
        assert_eq!(view.source_dimensions(), Some((1920, 1080)));
        assert_eq!(
            ui(&view, &downstream(SignalState::Present), &playback()).source,
            SourceStatus::Available {
                width: 1920,
                height: 1080,
                fps: 60.0,
                pixel_clock_mhz: 0.0,
            }
        );
        assert_eq!(
            view.geometry_status(),
            ScalerGeometryStatus::Retained(original)
        );
        assert_eq!(view.geometry(), Some(original));
        for (mode, expected) in previous {
            assert_eq!(resolve(&view, mode), expected);
        }

        let mut lost = changed.clone();
        lost.state = ScalerMonitorState::Failed;
        lost.latest = None;
        view.update(lost);
        assert_eq!(
            view.geometry_status(),
            ScalerGeometryStatus::Retained(original)
        );
        for (mode, expected) in previous {
            assert_eq!(resolve(&view, mode), expected);
        }

        let mapping = TargetGeometry::uncropped(NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap());
        changed.latest.as_mut().unwrap().status.geometry = Some(mapping);
        view.update(changed.clone());
        let expected = ScalerGeometry {
            source_dimensions: (1920, 1080),
            output_dimensions: (1280, 1024),
            mapping,
        };
        assert_eq!(
            view.geometry_status(),
            ScalerGeometryStatus::Current(expected)
        );
        assert_eq!(view.geometry(), Some(expected));
        for (mode, _) in previous {
            let geometry = resolve(&view, mode);
            assert_eq!(geometry.source_dimensions, expected.source_dimensions);
            assert_eq!(geometry.transformation.abs_mouse_area(), mapping.full_area);
            assert_eq!(geometry.transformation.visible_area(), mapping.visible_area);
            assert_eq!(
                geometry.transformation.content_aspect_ratio(),
                AspectRatio::SIXTEEN_NINE
            );
            let display_aspect = match mode {
                ScaleMode::ScaleToAspect => 16.0 / 9.0,
                ScaleMode::PreserveCaptureAspect => 5.0 / 4.0,
            };
            assert_eq!(geometry.transformation.display_aspect(), display_aspect);
        }

        changed.last_error = Some(Arc::new(ScalerError::ChangedDuringQuery));
        view.update(changed.clone());
        assert_eq!(
            view.geometry_status(),
            ScalerGeometryStatus::Retained(expected)
        );
        changed.last_error = None;
        changed.generation += 1;
        let stale = &mut changed.latest.as_mut().unwrap().status;
        stale.input_dimensions = Some(ScalerDimensions {
            width: 640,
            height: 480,
        });
        stale.vertical_hz = Some(30.0);
        stale.geometry = Some(TargetGeometry::uncropped(NormalizedRect::WHOLE_FRAME));
        view.update(changed);
        assert_eq!(
            view.geometry_status(),
            ScalerGeometryStatus::Retained(expected)
        );
        assert_eq!(view.geometry(), Some(expected));
        assert_eq!(view.source_dimensions(), Some((1920, 1080)));
        assert_eq!(view.source_timing.vertical_hz, Some(60.0));
    }

    #[test]
    fn source_timing_is_retained_and_updated_without_complete_geometry() {
        let mut view = View::default();
        let mut status = snapshot(true);
        let reading = &mut status.latest.as_mut().unwrap().status;
        reading.geometry = None;
        reading.output_timing = None;
        view.update(status.clone());
        assert_eq!(view.source_dimensions(), Some((1024, 768)));
        assert_eq!(view.source_timing.vertical_hz, Some(75.0));
        assert_eq!(view.geometry(), None);

        for (width, height) in [(0, 0), (1920, 0), (0, 1080)] {
            for rate in [0.0, -1.0, f32::NAN, f32::INFINITY] {
                let reading = &mut status.latest.as_mut().unwrap().status;
                reading.input_dimensions = Some(ScalerDimensions { width, height });
                reading.vertical_hz = Some(rate);
                view.update(status.clone());
                assert_eq!(view.source_dimensions(), Some((1024, 768)));
                assert_eq!(view.source_timing.vertical_hz, Some(75.0));
            }
        }
        let reading = &mut status.latest.as_mut().unwrap().status;
        reading.input_dimensions = None;
        reading.vertical_hz = Some(60.0);
        view.update(status.clone());
        assert_eq!(view.source_dimensions(), Some((1024, 768)));
        assert_eq!(view.source_timing.vertical_hz, Some(60.0));

        let reading = &mut status.latest.as_mut().unwrap().status;
        reading.input_dimensions = Some(ScalerDimensions {
            width: 1280,
            height: 1024,
        });
        reading.vertical_hz = None;
        view.update(status);
        assert_eq!(view.source_dimensions(), Some((1280, 1024)));
        assert_eq!(view.source_timing.vertical_hz, Some(60.0));
        assert_eq!(view.geometry(), None);
    }

    #[test]
    fn downstream_loss_does_not_hide_known_target_resolution_or_claim_cable_cause() {
        let mut view = View::default();
        view.update(snapshot(true));
        let ui = ui(&view, &downstream(SignalState::Absent), &playback());
        assert_eq!(ui.video_problem, Some(VideoProblem::ScalerOutputMissing));
        assert!(matches!(
            ui.source,
            SourceStatus::Available {
                width: 1024,
                height: 768,
                ..
            }
        ));
    }

    #[test]
    fn serial_failure_retains_geometry_and_timing_without_asserting_stale_absence() {
        let mut view = View::default();
        let mut initial = snapshot(true);
        let geometry = TargetGeometry {
            full_area: NormalizedRect::new(0.2, 0.2, 0.6, 0.6).unwrap(),
            visible_area: NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap(),
        };
        initial.latest.as_mut().unwrap().status.geometry = Some(geometry);
        view.update(initial);
        view.update(snapshot(false));
        let mut lost = snapshot(false);
        lost.state = ScalerMonitorState::Failed;
        lost.last_error = Some(Arc::new(ScalerError::Disconnected));
        view.update(lost);
        let ui = ui(&view, &downstream(SignalState::Present), &playback());
        assert_eq!(ui.video_problem, None);
        assert_eq!(ui.video, VideoStatus::Receiving);
        assert_eq!(
            ui.scaler.unwrap().connection,
            ScalerConnection::Disconnected
        );
        assert!(matches!(
            ui.source,
            SourceStatus::Available {
                width: 1024,
                height: 768,
                fps: 75.0,
                ..
            }
        ));
        assert_eq!(
            view.geometry().map(|snapshot| snapshot.mapping),
            Some(geometry)
        );
    }

    #[test]
    fn unvalidated_or_stale_generation_never_borrows_capture_timing_or_source_absence() {
        let mut view = View::default();
        assert_eq!(
            ui(&view, &downstream(SignalState::Present), &playback()).source,
            SourceStatus::Unavailable
        );
        let mut stale = snapshot(false);
        stale.generation = 2;
        view.update(stale);
        let shown = ui(&view, &downstream(SignalState::Present), &playback());
        assert_eq!(shown.video_problem, None);
        assert_eq!(shown.scaler.unwrap().connection, ScalerConnection::Ready);
        let mut rejected = snapshot(false);
        rejected.last_error = Some(Arc::new(ScalerError::ChangedDuringQuery));
        view.update(rejected);
        let shown = ui(&view, &downstream(SignalState::Present), &playback());
        assert_eq!(shown.video_problem, None);
        assert_eq!(shown.scaler.unwrap().connection, ScalerConnection::Degraded);
    }

    #[test]
    fn capture_failure_remains_distinct_even_when_source_signal_is_known_absent() {
        let mut view = View::default();
        view.update(snapshot(false));
        let mut playback = playback();
        playback.state = PlaybackState::Stopped;
        let ui = ui(&view, &downstream(SignalState::Absent), &playback);
        assert_eq!(ui.video_problem, Some(VideoProblem::CaptureUnavailable));
        assert_eq!(ui.source, SourceStatus::NoSignal);
    }

    #[test]
    fn pending_reconnect_ignores_old_failed_snapshot_and_new_opening() {
        let mut status = snapshot(true);
        status.state = ScalerMonitorState::Failed;
        assert_eq!(pending_open(Some(1), &status), Some(1));
        status.generation = 2;
        status.state = ScalerMonitorState::Opening;
        assert_eq!(pending_open(Some(1), &status), Some(1));
        for state in [
            ScalerMonitorState::Ready,
            ScalerMonitorState::Failed,
            ScalerMonitorState::Stopped,
        ] {
            status.state = state;
            assert_eq!(pending_open(Some(1), &status), None);
        }
    }
}
