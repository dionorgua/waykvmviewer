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

Fixed upstream by
[`gst: pipewiresink: activate the pool before clock sync`](https://gitlab.freedesktop.org/pipewire/pipewire/-/commit/3181412573359289be7f18a160dc1e702095608a)
([MR !3293](https://gitlab.freedesktop.org/pipewire/pipewire/-/merge_requests/3293))
in `master`, after PipeWire 1.6.12. See also issues
[#5123](https://gitlab.freedesktop.org/pipewire/pipewire/-/work_items/5123)
and
[#5171](https://gitlab.freedesktop.org/pipewire/pipewire/-/work_items/5171).

`build_pipeline()` sets `use-bufferpool=true` on `pipewiresink` so its buffer
pool is activated during allocation instead of blocking the format callback on
the shared PipeWire loop; remove it once the minimum `libgstpipewire` includes
the upstream fix and real-audio start/stop stress passes with the default pool.
`sync=false` avoids sink clock-sync playback stalls observed with PipeWire
1.4.2 / GStreamer 1.26.2; re-test `sync=true` before removing it. Re-test the
`queue`/buffer settings, `pulsesink` vs `pipewiresink`, and a direct
`dont-reconnect` element property, and keep these until verified on real audio.

## Rust toolchain

### 1.96 — kstring lock pin

Remove the pin comment in `Cargo.toml` and refresh `Cargo.lock`.
