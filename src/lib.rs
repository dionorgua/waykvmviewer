#![forbid(unsafe_code)]

pub mod application;
pub mod audio;
pub mod cli;
mod compositor;
pub mod device;
pub mod discovery;
pub mod gpu;
pub mod hardware;
pub mod hid_input;
pub mod hid_key;
pub mod hid_manager;
pub mod hid_output_queue;
pub mod ocr;
pub mod selection;
pub mod text_input;
pub mod ui;
pub mod video_geometry;

pub use compositor::query_compositor_dmabuf_formats;
