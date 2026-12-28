//! Minimal Wayland capture session for manual hardware integration tests.
//!
//! It uses the real capture recipe, frame tap, screenshot consumer, and
//! `waylandsink` output, without the application window, discovery, input,
//! audio, or recovery. `waylandsink` creates its own temporary surface, so a
//! running Wayland compositor is required.

use crate::{
    CaptureConfig, LOG_TARGET, PipelineRecipe,
    frame_tap::{Frame, FrameSubscription, FrameTap},
    output::add_capture,
    screenshot::{ScreenshotConsumer, ScreenshotRequest},
};
use crossbeam_channel::{Receiver, RecvTimeoutError, bounded};
use gstreamer::{self as gst, prelude::*};
use std::{
    io,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

/// One explicit capture pipeline with a frame tap, real sink, and screenshot consumer.
pub struct CaptureSession {
    pipeline: gst::Pipeline,
    bus: gst::Bus,
    tap: FrameTap,
    subscription: FrameSubscription,
    screenshots: ScreenshotConsumer,
    screenshot_wake: Receiver<()>,
    stopped: bool,
}

impl CaptureSession {
    /// Build and start one explicit capture recipe with a real `waylandsink`.
    pub fn start(capture: &CaptureConfig, recipe: &PipelineRecipe) -> io::Result<Self> {
        gst::init().map_err(io::Error::other)?;
        let pipeline = gst::Pipeline::new();
        let sink = gst::ElementFactory::make("waylandsink")
            .name("capture-session-sink")
            .property("sync", false)
            .property("enable-last-sample", false)
            .build()
            .map_err(io::Error::other)?;
        if sink.find_property("force-aspect-ratio").is_some() {
            sink.set_property("force-aspect-ratio", false);
        }
        pipeline.add(&sink).map_err(io::Error::other)?;
        let bus = pipeline
            .bus()
            .ok_or_else(|| io::Error::other("Capture session pipeline has no bus"))?;
        let tap = FrameTap::new();
        add_capture(&pipeline, &sink, capture, recipe, &tap)?;
        let subscription = tap.subscribe(8);
        let (wake_sender, screenshot_wake) = bounded(4);
        let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_sender.try_send(());
        });
        let screenshots = ScreenshotConsumer::start(tap.clone(), wake)?;
        pipeline
            .set_state(gst::State::Playing)
            .map_err(io::Error::other)?;
        Ok(Self {
            pipeline,
            bus,
            tap,
            subscription,
            screenshots,
            screenshot_wake,
            stopped: false,
        })
    }

    /// Discard queued frames and wait for the next new frame from the live pipeline.
    pub fn wait_for_fresh_frame(&self, timeout: Duration) -> Result<Frame, String> {
        while self.subscription.try_recv().is_ok() {}
        self.wait_for_frame(timeout)
    }

    /// Wait for the next frame from the live capture pipeline.
    pub fn wait_for_frame(&self, timeout: Duration) -> Result<Frame, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(message) = self
                .bus
                .pop_filtered(&[gst::MessageType::Error, gst::MessageType::Eos])
            {
                return Err(match message.view() {
                    gst::MessageView::Error(error) => format!(
                        "Capture pipeline failed: {} ({:?})",
                        error.error(),
                        error.debug()
                    ),
                    gst::MessageView::Eos(_) => {
                        "Capture pipeline reached unexpected EOS".to_owned()
                    }
                    _ => "Unexpected capture pipeline message".to_owned(),
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("Capture pipeline produced no frame before timeout".to_owned());
            }
            match self
                .subscription
                .recv_timeout(remaining.min(Duration::from_millis(100)))
            {
                Ok(frame) => return Ok(frame),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("Capture session frame subscription disconnected".to_owned());
                }
            }
        }
    }

    pub fn request_screenshot(&self, request: ScreenshotRequest) -> io::Result<()> {
        self.screenshots.request(request)
    }

    /// Wait for the screenshot result, returning its path or a descriptive error.
    pub fn wait_for_screenshot(&self, timeout: Duration) -> Result<PathBuf, String> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(result) = self.screenshots.take_result() {
                return result;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("Screenshot request timed out".to_owned());
            }
            match self.screenshot_wake.recv_timeout(remaining) {
                Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    return Err("Screenshot consumer disconnected".to_owned());
                }
            }
        }
    }

    pub fn generation(&self) -> crate::FrameGeneration {
        self.tap.generation()
    }

    pub fn stop(mut self) -> io::Result<()> {
        let result = self.shutdown();
        self.stopped = true;
        result
    }

    fn shutdown(&self) -> io::Result<()> {
        self.tap.advance_generation();
        match self.pipeline.set_state(gst::State::Null) {
            Ok(gst::StateChangeSuccess::Success) => Ok(()),
            Ok(result) => Err(io::Error::other(format!(
                "Capture session did not stop synchronously ({result:?})"
            ))),
            Err(error) => Err(io::Error::other(error)),
        }
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        if !self.stopped
            && let Err(error) = self.shutdown()
        {
            log::warn!(target: LOG_TARGET, "Capture session shutdown failed: {error}");
        }
    }
}
