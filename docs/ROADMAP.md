# Implementation roadmap

Implementation milestones and sequencing are maintained separately from the
application behavior in [DESIGN.md](DESIGN.md). Priorities below remain for
discussion; no implementation order is selected yet.

## First milestone

Earlier direction: read-only discovery and reliable HID before complete viewer integration.

Open decision: confirm priority relative to a synthetic-video Wayland milestone.

## Candidate implementation sequence

A candidate vertical sequence is discovery/controller protocol, input policy and
hardware delivery, then Wayland with synthetic and real video, followed by metadata
and recovery integration. The alternative is to establish safe Wayland/video
embedding first. This priority is for discussion, not an adopted roadmap.

## Startup without hardware

Initial startup requires exactly one detected HID controller, video capture device,
and video metadata device. Detection selects the backends; readiness is validated
after UI startup. A later extension can allow startup in a disconnected state,
show a placeholder and status message, and connect automatically when supported
hardware appears.

Before implementing this extension, choose whether absent-hardware startup uses a
configured backend family or waits for detection before creating matching backends.
Do not fabricate endpoint paths. Reuse shared enumeration, backend matching rules,
and connection initialization instead of creating a separate startup-only path.

This is different from automatic reconnect after removal: recovery of a running
session is part of the initial design even though hardware-free startup is deferred.

## Source-aware capture selection

Keep the planned smart selection behavior as a later extension. The backend
reports supported capture modes; application control chooses an initial mode.
Once source-resolution metadata becomes available, application policy can choose
a better supported mode and ask Player to reopen capture.

Develop heuristics using stable source geometry, available format/dimension/frame
interval combinations, and usable playback paths. Earlier candidates included
source-sized capture, a suitable integer multiple, and a supported 1080p fallback;
these are proposals to evaluate, not established quality rankings. Decide format
priorities, fallback permissions, and refresh-rate policy before enabling automatic
selection. Avoid repeated reopening on transient metadata or cadence changes.

Reconfiguration must preserve usable HID, audio, OSD, and local controls, mark
planned frame gaps, and bound recovery/rollback if a selected mode fails. Initially
the application prefers 1920×1080 NV12 with hardcoded format priorities, as
described in [DESIGN.md](DESIGN.md).

A possible one-shot Auto-adjust action could refresh signal information and
reassess the mode without enabling continuous adaptation. Coalesce it with
ordinary recovery rather than creating another opener/retry loop.

## YUYV capture and playback

Investigate YUYV after the initial `waylandsink` playback path is established.
The earlier notes recorded a user-reported working YUYV DMA-BUF/GL experiment,
but neither saved prototype contains that pipeline. BGR already uses `waylandsink`
and does not justify introducing a GL sink.

Check the device's supported modes, negotiated format names, DMA-BUF layout/import,
and whether YUYV can use `waylandsink` directly or through a suitable GStreamer
conversion path. If GL output provides a concrete benefit, evaluate it separately
for safe embedding, OSD/input behavior, fallback presentation, color, screenshots,
latency, and resource use before extending the initial output design.

## Warning about UVC capture over USB 2 

KVM-Go works better over USB 3 connection. It still can work over USB 2 but with worse
capture quality. User should be notified that connection speed may limit video quality

## Audio

## Screenshots

## SD control

## Power saving

## Mouse jiggler

## Windows 98 compatibility

The earlier Windows 98 notes reported absolute-coordinate scaling problems with
zero physical-size descriptors and ineffective absolute wheel input. Doubling
coordinates and routing wheel through zero-motion relative reports were suggested
workarounds, without sufficient recorded validation to adopt them. Reconcile any
coordinate workaround with the device's advertised range before enabling it.

## External video scalers

External video scalers can add bars or alter geometry before capture, so metadata
resolution may describe scaler output rather than the target image. Manual mapping
areas/aspect may be useful. Serial metadata from a scaler such as DSC301HD was an
idea requiring device evidence, not an initial dependency or implemented feature.

## Explicit HID restart shortcut

Implemented as Reset > Reset HID: one explicit controller reboot followed by a
fresh open, without automatic retry when reboot acceptance is uncertain. This
addresses the TARGET presence flag that can latch true after unplug
(KVM-GO-001). Reopening the serial port alone does not reset that flag. The
reported TARGET-unplugged reboot case cleared it, but this does not fix
live-unplug detection. Post-reboot input delivery and the restart procedure's
hardware behavior still require explicit hardware verification. See
[FIRMWARE_BUGS.md](FIRMWARE_BUGS.md).

## Windows 11 'fake' resolution

Windows 11 can use 'fake' resolution like 1280x1024 where image is stretched by GPU or OS to 
preserve aspect ratio. This causes wrong aspect ratio to be used by HID. So absolute cursor is off.
