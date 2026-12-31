# Dependency cleanup

Remove these compatibility paths once the minimum supported versions rise.

## GStreamer

### 1.28 — waylandsink property check

Remove the `force-aspect-ratio` `find_property` fallback in
`src/wayland-video/output.rs`; set the property directly.

### 1.29.2 — waylandsink crop-refresh workaround

Fixed upstream by
[`wayland: window: Pass video information separately`](https://github.com/GStreamer/gstreamer/commit/5d051ec207c11a91ad6d814807696f9825169992).

Remove `CROP_REFRESH_FIX_VERSION`, version/log helpers, blocking-probe
coordination (`BlockingProbe`, timeout, `frame_seen`, `refresh_counter`),
`refresh_sink_caps()`, the synthetic caps field, and version-gate tests. Keep
the `GstVideoCropMeta` sink probe, full-frame reset after Fit, and shallow
buffer-header copy.

## GStreamer PipeWire plugin (`libgstpipewire`)

### 1.6 — pipewiresrc property check

Remove the `on-disconnect` `find_property` fallback and warning; set the
property unconditionally.

### Later release — audio pipeline workarounds (verify first)

Re-test `pulsesink` vs `pipewiresink`, `queue`/buffer settings, and a direct
`dont-reconnect` element property. Keep these until verified on real audio.

## Rust toolchain

### 1.96 — kstring lock pin

Remove the pin comment in `Cargo.toml` and refresh `Cargo.lock`.
