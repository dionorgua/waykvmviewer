# Audio capture and playback

Audio is a separate USB Audio Class function, independent of the V4L2 video stream.
The viewer resolves an audio source by USB identity, runs a separate GStreamer
playback pipeline, and reports source presence, pause, and buffer flow through the
`[AUDIO]` LED. The default is `--audio auto`: audio is a startup requirement, and a
missing, non-unique, or invalid source is a fatal startup error. This rule is
recorded in [DESIGN.md](DESIGN.md).

## Device model

Audio appears as an ALSA capture PCM and, on PipeWire, as an `Audio/Source` node.
Do not infer the usable format from the USB descriptors. On the MS2109 the
descriptor advertises 96 kHz mono, while Linux ALSA and PipeWire expose `S16_LE`,
2 channels, 48 kHz. This is a known MS2109 descriptor bug; Linux presents the
corrected format. Do not hardcode 96 kHz or mono.

USB identity is `534d:2109` (`USB Video`), ALSA card `MS2109`, and the PipeWire
source is `alsa_input.usb-MACROSILICON_USB_Video-02.analog-stereo`. Names, card
numbers, and node serials can change after reconnect. Select audio by USB
identity, not by a remembered node name or index. `pactl list short sources` is
sufficient for interactive checks.

## Selection contract

Audio is resolved after video capture. `--audio auto` is the default.

| Value | Behavior |
| --- | --- |
| `auto` | Unique audio source belonging to the selected video device's USB device. Zero or multiple matches is fatal. No default-source fallback. |
| `auto-or-none` | Same matching; zero matches degrades to `none` for the session. PipeWire discovery unavailable also degrades to no audio. More than one match is fatal. |
| `none` | Disable audio entirely. The pause control stays visible but does nothing. |
| `list` / `help` | List usable audio sources and selectors. |
| `node:<name>` | Select that exact PipeWire/Pulse source. Missing at startup is fatal. No fallback. |
| `VID:PID` | Select the unique matching USB audio source. Monitor and virtual sources are not eligible. Zero or multiple matches are fatal. |

- Video is resolved first. If capture is disabled, absent, or non-USB, `auto` has
  no pairing.
- The scaler is not part of audio resolution; embedded HDMI audio comes through
  the selected video device's audio interface. Other non-USB sources need an
  explicit selector.
- `auto` never selects the default, a monitor, or an unrelated source.
- A source that disappears after startup is a runtime disconnect, not a startup
  failure. `auto-or-none` that falls back to `none` never starts discovery later.
- Identity for `auto` and USB selectors is VID:PID; node name and bus path are
  runtime values, so the device can reconnect on a different port. Duplicate
  VID:PIDs fail as ambiguous.
- Non-USB sources are explicit-only. For `node:<name>`, the exact node name is the
  selector and recovery identity; a renamed node leaves audio red.

### Discovery provider

Discovery uses a direct PipeWire registry client through the `pipewire` crate, not
udev, `pactl`, or GStreamer properties. `--audio list` joins each `Audio/Source`
to its `Audio/Device` via `device.id` and prints `node:NAME` with description,
channels, vendor/product, serial, bus, and bus path. PCI sources are explicit-only;
virtual and monitor sources are excluded from `auto` and `VID:PID`.

The persistent inventory owner watches the registry and publishes coalesced
snapshots after node/device events, with no periodic polling. A watcher disconnect
triggers fresh discovery and capped-backoff reconnection, so a PipeWire restart
does not leave stale inventory. Reconnection bumps a generation, forcing
publication and resetting playback recovery even when the source list is unchanged.

## Source selection and fallback

`target-object` and the deprecated `path` property are preferences, not strict
selectors. If the target is absent, `pipewiresrc` with the default
`autoconnect=true` connects to the default source. `autoconnect=false` prevents
that fallback but can also prevent connecting to a valid target, so it is not a
strict selector by itself. `pulsesrc device=...` also falls back when the named
device is absent.

`pipewiresrc` has no element property that forbids fallback. The supported strict
mechanism is `node.dont-fallback=true` via `stream-properties`; WirePlumber then
destroys or errors the stream instead of linking the default source. The same
structure sets `node.dont-reconnect=true`. `on-disconnect=error` makes target
disappearance observable; startup absence is fatal, and post-start absence is a
runtime disconnect. Ignore the error caused by intentional teardown.

## Status, pause, and recovery

`[AUDIO]` is a color-only indicator. Source presence and pause are independent:

| Source | Paused | Buffer flow | Color |
| --- | --- | --- | --- |
| Absent | either | irrelevant | Red |
| Present | Yes | irrelevant | Gray |
| Present | No | No buffers | Yellow |
| Present | No | Buffers arriving | Green |

Yellow means the source exists and the pipeline is running but no buffers have
arrived for one second. Green means buffers are flowing; silent buffers count.
After five seconds without buffers, stop the pipeline, enter red, and start
recovery. A buffer resets the deadlines.

### Pause

Pause is a separate intentional state, controlled by Scroll Lock + O, P (Options
→ "Pause audio"). The menu entry is always present; when audio is disabled it
does nothing.
Stop the pipeline and cancel the buffer deadlines, ignore teardown errors, and
keep discovery active so device loss can turn the LED red. Show gray with a source
present and red with the source absent.

The paused intent survives a disconnect: when the device returns, the LED is gray
and audio stays stopped until unpaused. Pausing while absent records the intent;
unpausing clears it. The control stays visible when audio is disabled; the LED is
hidden for `none` or an `auto-or-none` fallback. Unpause starts a fresh pipeline
and goes yellow, then green on the first buffer.

### Recovery

Source loss stops playback; a source return or node-name change starts a fresh
pipeline for the current match. Playback failure, five seconds without buffers,
or two buffer gaps of at least 750 ms within five seconds schedules a restart
after one second. At most three attempts are made; a
two-second sustained buffer period or a source change resets the budget. A single
buffer does not reset it. Playback stays red after the budget is exhausted until a
source change or successful recovery. Recovery does not depend on video frames or
metadata. A successful inventory reconnection resets the retry budget even when
the returning source is identical.

Do not use buffer content to decide health; only buffer arrival matters. The
application does not poll: buffer probes record timestamps and state in atomics,
the GStreamer bus reports state and errors, PipeWire/device events report
add/remove, and the control loop waits on the nearest deadline. A stopped or
replaced pipeline has its own status instance; inventory results are
generation-checked before reconciliation.

## GStreamer pipeline

The settings below remove the crackle on the MS2109. The queue decouples the
PipeWire source and sink threads and only fills under backpressure, so it does
not add latency in the normal case. The native sink uses `sync=false` to let
the PipeWire graph pace playback and `use-bufferpool=true` to avoid the
startup deadlock described below.

```sh
gst-launch-1.0 -v \
  pipewiresrc \
    target-object=<resolved-node-name> \
    on-disconnect=error \
    stream-properties="props,node.dont-fallback=true,node.dont-reconnect=true" \
    min-buffers=4 max-buffers=8 blocksize=1024 \
  ! audio/x-raw,format=S16LE,rate=48000,channels=2 \
  ! queue max-size-time=250000000 max-size-buffers=0 max-size-bytes=0 \
  ! audioconvert ! audioresample \
  ! pipewiresink sync=false use-bufferpool=true
```

`target-object` accepts the node name or its object serial; the serial is less
stable across reconnects. `stream-properties` makes the target strict at
connection time and produces a stream error instead of a default-source link.
`pipewiresink` uses the default output; use `target-object=<sink-name>` for
another sink.

`on-disconnect=error` turns removal of the target's buffers into a
`RESOURCE/NOT_FOUND` error. The default `none` leaves the pipeline running with no
buffers. The same error can occur during intentional teardown, so ignore it after
requesting shutdown.

`libgstpipewire` 1.6.12 has no `dont-reconnect` element property; use the stream
properties above. Do not use `gst-launch -e` for a live pipeline: it sends EOS and
waits, but a live source may never produce EOS. Without `-e`, Ctrl-C transitions to
NULL. The application must also set NULL directly.

The explicit caps matter: without a channel constraint, `pipewiresrc` negotiates
mono `F64LE`; `S16LE`, 48 kHz, 2 channels matches the native MS2109 stream. The
KVM-Go/MS2130S exposes a 96 kHz 2-channel source, so the fixed 48 kHz caps make
PipeWire resample it and keep one playback path across devices.

### Buffer settings

Default `pipewiresrc` settings (`min-buffers=1`, `blocksize=4096`, about 21 ms per
buffer at 48 kHz stereo S16) produce periodic audible crackle. Raising the buffer
depth removes it. Over a 5-second null-sink monitor with S16/48k/2ch caps: default
53 inner zero gaps, `min-buffers=4`/`blocksize=1024` 1,
`min-buffers=8`/`blocksize=1024` 1, and the `pulsesrc` path 3. A single residual
gap was present in all captures.

If more margin is needed, use a larger block or more buffers at the cost of
latency:

```sh
pipewiresrc ... blocksize=2048 min-buffers=4 max-buffers=8
# or
pipewiresrc ... min-buffers=8 max-buffers=16
```

A GStreamer `queue` also removes the periodic dropouts. It absorbs a stall on
either side up to `max-size-time`; it does not hide a sink that is not consuming.

### Synchronized-sink underrun

The earlier `pulsesink sync=true` pipeline could emit about 0.2 seconds of audio
followed by repeating digital silence. The pitches were correct, the video and
captured audio were unaffected, and the state could persist for the session. The
gaps were whole PipeWire graph quanta, pointing at playback-stream starvation.
The queue does not hide a stalled sink. The current native `pipewiresink`
with `sync=false` avoids this consumption stall; re-test for it if reintroducing
sink clock synchronisation or a PulseAudio fallback.

### PipeWire element combination caveat

`pipewiresrc` and `pipewiresink` in one pipeline share a GStreamer PipeWire core
and its thread loop. With `libgstpipewire` 1.6.12, `pipewiresink`'s format
callback waits for its buffer pool to become active while holding that loop; if
the first buffer has not activated the pool yet, playback reaches `PLAYING` with
no buffers and shutdown blocks on the same lock. The failure is intermittent and
affects `sync=true` and `sync=false`.

`use-bufferpool=true` makes the sink advertise its pool during allocation so it
is active before the format callback waits. Keep it until the minimum supported
plugin contains the upstream fix (see [DEPENDENCY_CLEANUP.md](DEPENDENCY_CLEANUP.md)).
The upstream reports are PipeWire issues
[#5123](https://gitlab.freedesktop.org/pipewire/pipewire/-/work_items/5123) and
[#5171](https://gitlab.freedesktop.org/pipewire/pipewire/-/work_items/5171),
fixed on `master` by
[MR !3293](https://gitlab.freedesktop.org/pipewire/pipewire/-/merge_requests/3293).

With `sync=true`, both `pulsesink` and `pipewiresink` showed periodic
consumption stalls on PipeWire 1.4.2 / GStreamer 1.26.2; `pulsesink sync=false`
also stalled, while `pipewiresink sync=false` sustained the expected buffer rate.
Keep `sync=false` until re-tested on the supported stack.

### PulseAudio fallback

`pulsesrc` with explicit S16LE/48k/2ch caps into `pulsesink` needs no
`pipewiresrc` tuning; its larger server-side buffer (`actual-buffer-time` around
200 ms) absorbs scheduling jitter. Other notes: `provide-clock=false` produces no
audio, `pipewiresink slave-method=resample` does not remove the dropouts, and
`pulsesrc` without explicit caps negotiates 44.1 kHz.

## MS2109 stereo quirks

Upstream notes describe a possible stereo-channel reversal and one-sample offset.
The capture shows positive left/right correlation (about 0.5), best integer
correlation lag at zero, and no phase inversion. Channel ordering and the
one-sample offset require a known left/right test signal.

Some MS2109 units or older kernels may still expose the uncorrected 96 kHz mono
format. Let `audioconvert` and `audioresample` handle mono, rate, and format
differences rather than assuming the corrected layout.

## Integration constraints

- Use a separate audio pipeline and owner; video fallback and stall restarts must
  not tear down audio.
- `AudioPlayback` starts from the selected node, reports buffer arrivals/errors in
  a status snapshot, and stops through an explicit NULL transition.
- Keep virtual and monitor sources explicit-only.
- Resolve audio after capture; validate the source and its uniqueness before
  starting.
- Report audio availability and failure separately from `PlaybackStatus`.
- Keep pause separate from source presence.
- Do not poll in the UI; use buffer probes, bus messages, and device events.
- Never send EOS for live audio. Set the pipeline to NULL on the worker, reap it
  from a teardown thread with a bounded wait, and keep the control/UI thread from
  joining it.
- Set `on-disconnect=error` and stop audio when the bus reports target loss;
  ignore that error after shutdown. Validate the source again before restarting.

The video sink uses `sync=false` for low latency and the audio sink also uses
`sync=false`, leaving pacing to PipeWire. Add a fixed audio delay only if
required.
