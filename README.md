# waykvmviewer

A lightweight Linux/Wayland viewer for viewing and controlling another computer
through a USB KVM device. The initial hardware target is KVM-Go: HDMI video
capture, USB audio capture, and serial-controlled keyboard/mouse output.

The project is being implemented in Rust. The application currently reports startup
device candidates. The library includes HID control and synchronous MS2130S video
metadata access with a shared background monitoring wrapper. Viewer/window/video
integration is still pending; the behavior below describes the intended viewer.

## Goals

- Linux and Wayland only, with native windowing and input handling.
- A minimal interface based on an on-screen display (OSD) and keyboard shortcuts,
  inspired by Looking Glass.
- Scroll Lock reserved for local controls: tap to switch input mode, hold for a
  popup menu and status OSD, or combine with another key for a shortcut. See the
  [UI documentation](docs/UI.md).
- Low-latency video with DMA-BUF preferred where supported.
- Responsive input and local controls while device operations or media recovery
  are in progress.
- GStreamer for video processing, conversion, and playback.
- Independent operation of video, input, and metadata when another function is
  unavailable.

## Input behavior

Absolute mode is the default, with the pointer unlocked and all host shortcuts
working normally. Mouse input maps positions over the displayed video rectangle.
New presses in surrounding black bars are ignored; releases use the last valid
position so a drag can end outside the image.

Relative mode grabs keyboard and mouse together, using Wayland pointer locking
and unaccelerated relative motion with the local cursor hidden. Keyboard shortcut
inhibition depends on compositor support; the compositor may retain reserved
system or escape shortcuts.
One local key or shortcut releases both grabs and returns to absolute mode while
focused keyboard forwarding continues. Focus loss also returns to absolute mode
and ends forwarding. When focus returns or HID recovers, fresh input resumes in
absolute mode once HID is ready; relative mode needs an explicit request.
Local release must remain responsive without waiting for device communication.

Keyboard forwarding uses physical keys rather than host-generated text. TARGET
handles its keyboard layout and repeat behavior. Left and right modifiers remain
distinct. Target input must not depend on video being available, including when
HDMI stops during target sleep or display power saving.

Looking Glass has guest-side cursor feedback. This HDMI/USB connection does not
provide that feedback, so seamless ungrabbed relative-pointer behavior cannot be
assumed.

## Video geometry

HDMI input dimensions, capture dimensions, and window dimensions are independent.
The capture device can resample or stretch its input into the requested capture
format. Capture modes are discrete combinations of format, dimensions, and frame
rate; an HDMI resolution is not automatically an available capture mode.

Video metadata supplies actual TARGET resolution independently of V4L2 capture
dimensions. If metadata is unavailable, keep the latest usable metadata; without
any metadata, use capture geometry as-is without aspect correction. These mapping
rules remain available when video is absent.

Display aspect correction fits the captured image into a centered rectangle,
without requiring capture to restart. For example, a 1920×1080 capture displayed
as 4:3 occupies a 1440×1080 rectangle inside a 1920×1080 window, leaving 240-pixel
bars on each side. Absolute mouse mapping uses that same rectangle.

Aspect correction cannot recover detail lost to device resampling or undo cropping
or embedded black bars. Wayland logical sizes and physical display pixels also
need to be treated separately, especially with fractional desktop scaling.

Screenshots and other deferred features are tracked in the
[roadmap](docs/ROADMAP.md).

## Media considerations

DMA-BUF support depends on the capture format, buffer layout, driver, GPU, and
compositor. Negotiated DMA-BUF buffers alone do not establish an end-to-end
zero-copy path or direct scanout. Frame export also needs actual plane offsets,
strides, modifiers, and color information rather than an assumed packed layout.

Frame arrival monitoring can detect interrupted buffer delivery, but cannot prove
that an image was presented or that HDMI is valid. A capture device may continue
sending black or frozen frames. HDMI signal information and incoming geometry
are separate observations from the capture stream.

Audio playback and PipeWire discovery are implemented. Startup selects and
reconciles an audio source, starts the independent playback pipeline, and shows
an `[AUDIO]` status LED. Source loss and node changes restart playback; playback
failure and buffer stalls use bounded recovery, and audio can be paused with
Scroll Lock + P. Source-selection rules, verified setup, and current behavior are
documented in [AUDIO.md](docs/AUDIO.md).

## Hardware documentation

- [KVM-Go hardware](docs/HARDWARE.md): components, USB topology, input capabilities,
  power behavior, and identification limits.
- [Firmware bugs](docs/FIRMWARE_BUGS.md): recorded firmware limitations and their
  implications for controller status and communication.
- [MS2130S metadata](docs/MS2130S.md): register protocol, hardware observations,
  and verification limits.
- [Audio capture and playback](docs/AUDIO.md): verified USB audio behavior,
  GStreamer recipes, and device quirks.
