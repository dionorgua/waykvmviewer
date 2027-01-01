//! Wayland target ownership for GStreamer's `waylandsink`.
//!
//! Sink and target handles stay private, including host event dispatch. The only
//! unsafe call is `VideoOverlay::set_window_handle` in `interop.rs`.
//!
//! Cleanup stops the pipeline synchronously in NULL, releases sink references,
//! then destroys the host. A failed or unwinding stop retains the resource group.

#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]

mod caps;
mod capture_format;
mod capture_session;
mod frame_tap;
mod frames;
mod interop;
mod jpeg;
mod output;
mod recipes;
mod screenshot;
mod target;
mod worker;

pub use caps::{format_caps, format_structure};
pub use capture_format::{
    CaptureFormat, FrameFormatProfile, FrameKind, FrameProcessing, FrameStorage, frame_profiles,
};
pub use capture_session::CaptureSession;
pub use frame_tap::{
    Frame, FrameGeneration, FrameSubscription, FrameTap, FrameTapGuard, FrameTapStats,
};
pub use frames::FrameState;
pub use recipes::{
    CompositorDmabufFormats, DEFAULT_PLAYBACK_ORDER, DRM_FORMAT_MOD_INVALID, DmabufFormat,
    HardwareBackend, HardwareOutput, HardwarePipelineBackend, HardwarePipelineCapabilities,
    HardwarePlayback, HardwarePlaybackConfig, PIPELINES, PipelineRecipe, PlaybackPath,
    PostprocPipelineCapabilities, parse_playback_order, recipes,
};
pub use screenshot::{ImageCaptureRequest, ScreenshotRegion, ScreenshotRequest};
pub use worker::{
    CaptureConfig, Playback, PlaybackFailure, PlaybackState, PlaybackStatus, Rectangle, ViewCrop,
    gst_resource_error_kind,
};

const LOG_TARGET: &str = "waykvmviewer::video";
