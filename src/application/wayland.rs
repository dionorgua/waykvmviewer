//! Applies application messages through the current concrete Wayland frontend.

use super::{
    app_layout::AppLayoutChoice,
    capture, control,
    ui_bridge::{
        ApplicationSide, ClipboardContent, ImagePurpose, PlaybackUpdate, REQUEST_CAPACITY,
        StreamId, UiRequest, UiSide, bridge,
    },
    ui_status::UiStatus,
};
use crate::compositor::preferred_capability;
use crate::{
    cli::{AppLayoutArg, CaptureModeRule, MenuKey},
    ui::{self, Frontend, Viewer},
};
use std::{io, path::PathBuf, sync::Arc};
use wayland_video::{
    CompositorDmabufFormats, HardwarePlaybackConfig, PlaybackPath, PlaybackState, PlaybackStatus,
    Rectangle,
};

pub(super) fn run(
    capture_modes: Arc<[CaptureModeRule]>,
    pipeline: Arc<[PlaybackPath]>,
    hardware: HardwarePlaybackConfig,
    app_layout: AppLayoutArg,
    menu_key: MenuKey,
    initial_status: UiStatus,
    control: impl FnOnce(&mut ApplicationSide) -> io::Result<()> + Send + 'static,
) -> io::Result<()> {
    let app_layout = match app_layout {
        AppLayoutArg::Auto => AppLayoutChoice::Auto,
        AppLayoutArg::Named(name) => AppLayoutChoice::Named(name),
        AppLayoutArg::List | AppLayoutArg::Help => {
            unreachable!("app-layout list/help is handled by the CLI")
        }
    };
    let (application, side) = bridge();
    let notify_closing = side.closing_notifier();
    let ui_frontend = Frontend {
        keyboard_event: Box::new(side.keyboard_notifier()),
        app_layout_event: Box::new(side.app_layout_notifier()),
        layout_names_event: Box::new(side.layout_names_notifier()),
        app_layout,
        menu_key,
        pointer_event: Box::new(side.pointer_notifier()),
        capture_event: Box::new(side.capture_notifier()),
    };
    let mut worker = control::Worker::spawn(application, control, side.wakeup())?;
    let mut frontend = WaylandBridge {
        side,
        capture_modes,
        pipeline,
        hardware,
        preferred_render_node: None,
        last_compositor_gpu: None,
        stream: None,
        last_status: None,
        last_rectangle: None,
        image_purpose: None,
    };
    let mut connected = false;
    let result = ui::run_with_lifecycle(
        |viewer| {
            if !connected {
                frontend.side.set_wakeup(viewer.wakeup());
                connected = true;
            }
            frontend.report(viewer);
            if worker.poll_finished()? {
                viewer.close();
            }
            frontend.apply(viewer)?;
            Ok(None)
        },
        &notify_closing,
        initial_status,
        ui_frontend,
    );
    // Includes errors before the Wayland window/event loop could be created.
    notify_closing();
    let control_result = worker.join();
    result.and(control_result)
}

struct WaylandBridge {
    side: UiSide,
    capture_modes: Arc<[CaptureModeRule]>,
    pipeline: Arc<[PlaybackPath]>,
    hardware: HardwarePlaybackConfig,
    preferred_render_node: Option<PathBuf>,
    last_compositor_gpu: Option<Option<String>>,
    stream: Option<StreamId>,
    last_status: Option<PlaybackStatus>,
    last_rectangle: Option<Rectangle>,
    image_purpose: Option<ImagePurpose>,
}

impl WaylandBridge {
    fn report(&mut self, viewer: &Viewer<'_>) {
        if let (Some(stream), Some(status)) = (self.stream, viewer.current_status()) {
            let frame_hint = viewer.take_frame_hint();
            let rectangle = viewer.current_video_rectangle();
            if self.last_status.as_ref() != Some(&status)
                || frame_hint
                || self.last_rectangle != rectangle
            {
                self.side.publish(PlaybackUpdate {
                    stream,
                    status: status.clone(),
                    frame_hint,
                    video_rectangle: rectangle,
                });
                self.last_status = Some(status);
                self.last_rectangle = rectangle;
            }
        }
    }

    fn apply(&mut self, viewer: &mut Viewer<'_>) -> io::Result<()> {
        let feedback = viewer.compositor_feedback();
        let advertised_device = feedback.and_then(|feedback| feedback.preferred_device());
        let compositor_formats = feedback.map(|feedback| CompositorDmabufFormats {
            preferred: feedback.preferred_formats(),
            supported: feedback.supported_formats(),
        });
        let resolved = feedback
            .and_then(|feedback| preferred_capability(Some(feedback), &self.hardware.capabilities))
            .and_then(|capability| match &capability.backend {
                wayland_video::HardwarePipelineBackend::VaApi { .. } => Some((
                    capability.device.clone(),
                    capability
                        .label
                        .clone()
                        .unwrap_or_else(|| capability.device.display().to_string()),
                )),
                wayland_video::HardwarePipelineBackend::V4l2Convert { .. } => None,
            });
        self.preferred_render_node = resolved.as_ref().map(|(node, _)| node.clone());
        let compositor_gpu = resolved.as_ref().map(|(_, name)| name.clone());
        if self.last_compositor_gpu.as_ref() != Some(&compositor_gpu) {
            match &resolved {
                Some((node, name)) => log::info!(
                    "Compositor display GPU: {name} ({}, {})",
                    node.display(),
                    advertised_device.map_or_else(
                        || "unknown device number".into(),
                        |device| format!("device 0x{device:x}"),
                    )
                ),
                None => match advertised_device {
                    Some(device) => log::info!(
                        "Compositor display GPU unresolved: advertised device 0x{device:x} is not in the GPU inventory; automatic order uses discovery order"
                    ),
                    None => log::info!(
                        "Compositor display GPU unresolved: no DMA-BUF feedback device; automatic order uses discovery order"
                    ),
                },
            }
            self.side.publish_compositor_gpu(compositor_gpu.clone());
            self.last_compositor_gpu = Some(compositor_gpu);
        }
        if self.side.take_fullscreen_toggle() && !viewer.is_closing() {
            viewer.toggle_fullscreen();
        }
        if let Some(request) = self.side.take_capture_request()
            && !viewer.is_closing()
        {
            viewer.set_input_capture(request);
        }
        if let Some(mode) = self.side.take_clipboard_request()
            && !viewer.is_closing()
        {
            viewer.request_clipboard(mode);
        }
        if let Some(result) = viewer.take_clipboard() {
            self.side.publish_clipboard(result);
        }
        if let Some(directory) = self.side.take_screenshot_request() {
            let result = if viewer.is_closing() {
                Err("UI is closing".to_owned())
            } else {
                viewer.request_screenshot(directory)
            };
            if let Err(error) = result {
                self.side.publish_screenshot(Err(error));
            }
        }
        if let Some(result) = viewer.take_screenshot_result() {
            self.side.publish_screenshot(result);
        }
        if let Some(pending) = self.side.take_image_request() {
            self.image_purpose = Some(pending.purpose);
            let result = if viewer.is_closing() {
                Err("UI is closing".to_owned())
            } else {
                viewer.request_image(pending.request)
            };
            if let Err(error) = result
                && let Some(purpose) = self.image_purpose.take()
            {
                self.side.publish_image_result(purpose, Err(error));
            }
        }
        if let Some(result) = viewer.take_image_result()
            && let Some(purpose) = self.image_purpose.take()
        {
            self.side.publish_image_result(purpose, result);
        }
        if let Some(content) = self.side.take_clipboard_write_request() {
            let kind = content.kind();
            let result = if viewer.is_closing() {
                Err("UI is closing".to_owned())
            } else {
                match content {
                    ClipboardContent::Image(bytes) => viewer.set_clipboard_image(bytes),
                    ClipboardContent::Text(text) => viewer.set_clipboard_text(text),
                }
            };
            self.side.publish_clipboard_write(kind, result);
        }
        // A producer on another thread must not be able to starve Wayland by
        // continuously refilling the bounded request queue while it is drained.
        for _ in 0..REQUEST_CAPACITY {
            let Some(request) = self.side.poll_request() else {
                break;
            };
            match request {
                UiRequest::StartPlayback { stream, device } => {
                    if viewer.is_closing() {
                        continue;
                    }
                    if self.stream.is_some_and(|current| stream <= current) {
                        continue;
                    }
                    if viewer
                        .current_status()
                        .is_some_and(|status| status.state != PlaybackState::Stopped)
                    {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "Cannot replace active playback",
                        ));
                    }
                    let rules = Arc::clone(&self.capture_modes);
                    let pipeline = self.pipeline.to_vec();
                    let hardware = self
                        .hardware
                        .with_preferred_render_node(self.preferred_render_node.as_deref())
                        .with_compositor_formats(compositor_formats.as_ref());
                    viewer.start(pipeline, hardware, move || {
                        capture::query_config_with_rules(device, &rules)
                    })?;
                    self.stream = Some(stream);
                    self.last_status = None;
                }
                UiRequest::StopPlayback { stream } => {
                    if self.stream == Some(stream) {
                        viewer.request_shutdown();
                    }
                }
            }
        }
        self.report(viewer);
        if let Some(update) = self.side.take_update()
            && update
                .stream
                .is_none_or(|stream| self.stream == Some(stream))
        {
            if let Some(geometry) = update.video_geometry {
                viewer.set_video_geometry(geometry);
            }
            viewer.set_status(update.status);
        }
        Ok(())
    }
}
