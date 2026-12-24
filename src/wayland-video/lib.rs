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
mod frames;
mod interop;
mod jpeg;
mod output;
mod recipes;
mod target;
mod worker;

pub use caps::{format_caps, format_structure};
pub use frames::FrameState;
pub use recipes::{
    CaptureFormat, CompositorDmabufFormats, DEFAULT_PLAYBACK_ORDER, DRM_FORMAT_MOD_INVALID,
    DmabufFormat, GpuPipelineCapabilities, GpuPlaybackConfig, HardwareBackend, HardwareOutput,
    HardwarePlayback, PIPELINES, PipelineRecipe, PlaybackPath, PostprocPipelineCapabilities,
    parse_playback_order, recipes,
};
pub use worker::{
    CaptureConfig, Playback, PlaybackFailure, PlaybackState, PlaybackStatus, Rectangle,
    gst_resource_error_kind,
};

const LOG_TARGET: &str = "waykvmviewer::video";
