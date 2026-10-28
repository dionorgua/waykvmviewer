//! The complete approved native-handle exception; no handwritten FFI.

use crate::target::Target;
use gstreamer::{self as gst, prelude::*};
use gstreamer_video::{VideoOverlay, prelude::*};
use wayland_client::Proxy;

// GLib's context stores a pointer value without owning the display. This typed
// input borrows our connection owner and can be used with Structure's SendValue
// conversion without declaring arbitrary raw pointers Send or Sync.
struct DisplayHandle<'a>(&'a Target);

impl From<DisplayHandle<'_>> for gst::glib::Value {
    fn from(handle: DisplayHandle<'_>) -> Self {
        Self::from(
            handle
                .0
                .connection
                .backend()
                .display_ptr()
                .cast::<std::ffi::c_void>(),
        )
    }
}

pub(crate) fn set_display(sink: &gst::Element, target: &Target) {
    let mut context = gst::Context::new("GstWlDisplayHandleContextType", true);
    context
        .make_mut()
        .structure_mut()
        .set("display", DisplayHandle(target));
    sink.set_context(&context);
}

#[allow(unsafe_code)]
pub(crate) fn attach_surface(overlay: &VideoOverlay, target: &Target) {
    // SAFETY: the only caller creates waylandsink explicitly and supplies this
    // target's exact display first. The live host proxy is private even to
    // application Dispatch callbacks. Output owns the pipeline and every
    // sink/overlay reference, retaining Target until synchronous NULL and release
    // of those references. Construction errors and unwinds use the same guard;
    // failed/unwinding cleanup retains the complete group. No handle escapes.
    unsafe {
        overlay.set_window_handle(target.surface.id().as_ptr() as usize);
    }
}
