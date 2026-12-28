# Application design

This document defines the intended application behavior and responsibility
boundaries. It does not prescribe Rust modules, traits, or thread counts.
Implementation constraints are in [AGENTS.md](../AGENTS.md). Hardware and
protocol facts belong in [HARDWARE.md](HARDWARE.md),
[FIRMWARE_BUGS.md](FIRMWARE_BUGS.md), and [HID.md](HID.md).
Local controls are described in [UI.md](UI.md); deferred work is in
[ROADMAP.md](ROADMAP.md).

## Scope and responsibilities

The application uses Linux/Wayland native windowing, GStreamer video processing,
and DMA-BUF where supported. KVM-Go is the initial hardware target. Similar
USB-KVM devices can use different capture, HID, and metadata backends.

Responsibilities are logical boundaries, not mandatory services or crates:

- Discovery enumerates device metadata; backend matchers identify compatible roles.
- UI owns the Wayland user window, decorations, surfaces, OSD overlays, and
  platform input capture.
- Input policy owns held state, ordering, merging, bounded queues, and releases.
- The controller owner serializes protocol transactions on one connection.
- Player reports capture capabilities and owns the GStreamer pipeline, playback
  errors, and frame stall/restore detection. GStreamer accesses V4L2 on its behalf.
- The metadata owner reports video metadata through bounded device operations;
  consumers decide how to use the metadata and retain fallback metadata.
- Application control selects capture modes, routes state changes, and coordinates
  connection recovery.

Wayland callbacks capture/normalize events and apply requested presentation or
capture changes. Shortcut meaning, input policy, device selection, and recovery
live outside the platform adapter so they can be tested independently.
Device owners and Player report connection/playback errors to application control;
device code does not manipulate UI. Player owns frame monitoring and reports
stall/restore transitions to application control as described below.

## Discovery and startup

Shared enumeration reports device metadata. Each backend implementation provides
compatibility matching before a live connection exists. Matching uses metadata,
not device commands, resets, or protocol initialization. Application control asks
matchers about the inventory and selects the backends to create.

Startup selects each enabled role from the current inventory. An explicitly
disabled role is omitted rather than treated as missing, and a role selected with
its optional auto-or-none policy may start without an endpoint. HID, video
metadata, video capture, and audio can currently be disabled or optional;
disabling capture also omits capture-paired metadata. Enabled roles that require
a single endpoint, including an explicitly selected capture, fail startup when
candidates are missing, incompletely inspected, or ambiguous. Multiple interfaces
on one device are classified by role, not counted as duplicate whole devices.

Audio is resolved after video capture. The default audio policy requires the
audio source belonging to the selected capture device; a missing or ambiguous
match is a fatal startup error. The optional auto-or-none policy instead falls
back to no audio for the session, and audio can be explicitly disabled. An
explicitly selected audio source must resolve before startup.

Startup discovery fixes the enabled roles, device bindings, backend protocols,
and serial baud rates for the session. Automatic and follow selections bind to
the selected USB vendor/product identity; explicit paths retain their path
binding. Optional roles that resolve to none remain absent for the session.
Selected roles can disconnect and reconnect using their existing bindings.
Restarting the application resolves the original CLI options again.

Detection is enough to create the backends and start UI. Opening,
initialization, and media validation happen afterward. Failed initialization or
playback is reported in the running UI while usable functions continue and
application control coordinates recovery. Detection or successful opening alone
must never be reported as readiness.

An unsupported initial capture configuration is a fatal error when a capture is
selected, as specified below; this is separate from recoverable playback or
connection failures.

Identify candidates using USB ancestry, interfaces, and capabilities rather than
node suffixes or enumeration order. Initial KVM-Go matching uses:

- Capture: `345f:2132`, with actual video-capture capability; exclude metadata nodes.
- Metadata: `hidraw` endpoint on `345f:2132`; validate report compatibility when
  opening. Interface 4 is an observed hardware fact, not an initial match filter.
- HID controller: `tty` endpoint on HOST `1a86:fe0c`, without additional driver
  or interface-class match filters. TARGET `1a86:fe00` is not a viewer startup
  endpoint, but its input event endpoints are useful for hardware loopback tests.

## Connection lifecycle and recovery

Distinguish absent, connecting, communicating, waiting for target, ready, failed,
retrying, and stopping where applicable. Unknown signal/target status is distinct
from disconnected. Only validated readiness permits target input.

Application control owns one recovery coordinator. It tracks failed/missing roles,
schedules bounded, cancellable inventory scans, asks backend matchers for
candidates, and supplies selected endpoints to their owners. Backends own
teardown, opening, validation, and initialization, without independent discovery
loops. Use fresh locators: `/dev/ttyACM1` may return as `/dev/ttyACM3`.

Coalesce scans across roles and allow at most one connection attempt per role.
Use bounded backoff and cancellation. Healthy roles remain open. Stop scanning
when no roles are missing. A media failure or HDMI loss alone does not imply USB
rediscovery. Multiple replacement candidates report ambiguity rather than being
selected by enumeration order.

When a connection fails:

1. Invalidate its generation, stop dependent submissions, and discard transient
   work. Retire conflicting resources/callbacks before opening a replacement.
2. HID failure clears queued input and held-state bookkeeping while preserving
   the selected input mode and local capture. Neutralization is best effort when
   transport is unavailable; do not claim target delivery.
3. The coordinator supplies a matched replacement. Its backend validates and
   initializes it on the owning thread. HID initialization sends neutral input
   before enabling fresh forwarding.
4. Accept only current-generation results. Preserve settings, but never replay
   stale input or operations with uncertain side effects.

Continue functions whose dependencies remain usable:

- HID loss leaves working video streaming.
- Video loss leaves ready HID usable, including pointer lock and keyboard
  inhibition. A fallback image does not end forwarding or release held input.
- Metadata loss leaves working video and HID usable. Retain the last usable
  geometry metadata rather than treating missing information as zero.

A non-video endpoint failure must not hide working video. The window, local
controls, and OSD survive endpoint failure. Compositor disconnection terminates
the application after orderly teardown.

KVM-GO-001 means GetInfo's TARGET-presence flag can latch true after TARGET unplug.
HOST transport readiness and that flag do not prove live TARGET presence or input
delivery. The application cannot promise automatic TARGET-only unplug detection.
Firmware queue clearing and keyboard deduplication after TARGET loss remain
unverified; do not assume that reopening the HOST port resets the flag.

## Playback fallback and notifications

Playback configuration, frame availability, and HDMI signal presence are separate
states. A configured pipeline may wait for input while TARGET is disconnected.
Missing frames alone do not fail startup or trigger another processing path.
Frame monitoring reports availability; metadata supplies separate signal status.
An explicit path error can trigger fallback when video returns or later during
playback.

Player owns playback availability and frame stall/restore detection. The per-frame
GStreamer callback only records a monotonic arrival timestamp; it does not perform
UI work, recovery, logging, buffer mapping, or application notification. Player
checks deadlines outside that callback, since no callback may arrive during a
stall. Keep monitoring bounded and account for stream generation, first-frame
grace, and planned playback gaps.

Player reports stall/restore transitions with the current stream generation to
application control, outside the per-frame callback. UI does not run a second
frame monitor. Application logic can use these hints to request metadata polling
bursts; Player does not perform metadata I/O or choose its polling rate.
Frame gaps alone do not establish HDMI loss, USB removal, or successful display.
Player handles eligible processing-path failures through the ordered fallback
policy below. It reports the selected path and preceding failures to application
control. Capture access errors and device transport failures reach application
control for connection recovery and detailed status.

A sustained frame stall with no confirmed HDMI absence is a recoverable playback
condition. Application control may restart playback a bounded number of times,
refreshing capture discovery and allowing the device to settle between attempts.
A confirmed absence vetoes that recovery. A fresh HID TARGET-presence loss adds a
bounded allowance before restarting, allowing a TARGET reboot to clear the video
signal first; a confirmed absence during that allowance cancels the restart.
Only the negative transition counts; an already-missing HID or stale TARGET
report does not extend recovery. If a restart ends in a normal connection or
startup failure, stall recovery ends and ordinary capture recovery takes over
with its fixed retry delay and unlimited attempts. After the bounded stall
attempts are exhausted, playback remains running even while stalled. The
recovery budget is renewed after sustained good frames, signal return, or a
capture identity or link change. Frame availability and signal presence remain
separate presentation states, so missing frames are not reported as confirmed
signal loss.

UI owns a shared “No video” background independent of the pipeline. Player's
playback availability controls live-output/fallback presentation through the
output adapter, without waiting for application control. UI applies surface
changes on its Wayland owner thread and hides stale sink output so it cannot cover
the fallback. Restore live output only when the current stream supplies video.
Local controls and OSD remain responsive. Fallback timing and a possible temporary
“stuck” OSD are UI decisions described in [UI.md](UI.md).

## Input modes and forwarding

Absolute is the default. The pointer is unlocked, keyboard shortcut inhibition is
inactive, and host shortcuts work normally. Forward fresh focused input when HID
is ready. Input mode selection and local capture are independent of TARGET state
and HID readiness: switching modes remains available while HID is disabled,
disconnected, opening, or waiting for TARGET enumeration. Discard input while HID
is unavailable. After HID recovers, forward only fresh input in the selected mode;
never replay the previous held state.

Relative captures keyboard and mouse together: request pointer locking and
keyboard shortcut inhibition, hide the local cursor, and use compositor-accelerated
relative motion. Relative motion is normalized by the displayed target geometry
and a user sensitivity multiplier to approximate absolute pointer behavior.
Menus do not gate mouse forwarding. The compositor can retain reserved
system/escape shortcuts. Track requested and confirmed capture separately. If
either capability is unavailable or revoked, release both and return to absolute.

Tapping Scroll Lock switches modes. Returning to absolute releases both local
grabs without waiting for device communication, while focused keyboard forwarding
continues when HID is ready. Absolute and relative mouse interfaces maintain
independent button state. Each forwarded mouse event explicitly selects its
interface; changing local capture does not automatically transfer held buttons
between interfaces.
Neutralization releases both interfaces.

Focus loss ends forwarding, neutralizes held input where possible, releases both
grabs, and returns to absolute. Regaining focus does not automatically restore
relative capture. HID loss and recovery preserve the selected mode and local
capture; they do not initiate a new grab. Playback loss alone does not change
input mode.

## Input policy and device driver

The device-specific driver has one owner and executes synchronous, serialized
operations: protocol encoding/parsing, validation, transactions,
readiness checks, and firmware requirements. It does not merge motion, delay
keys, or choose optimization policies. Protocol-required waiting is separate
from intentional input delay. Blocking operations stay off the Wayland/input
thread.

Device-independent policy owns relative motion scaling, motion merging, key
overflow, key delay for host shortcuts, held keys/buttons, event ordering,
fractional motion/wheel accumulation, splitting large movements and wheel deltas
into reports within the backend's limits, session validity, and queue limits. The
driver receives complete reports. Local shortcut recognition is outside the
device driver.

Track physical usages, including distinct left/right modifiers. TARGET owns
layout and typematic repeat. Forward duplicate presses and unmatched releases;
held-state bookkeeping supports delay and neutralization without filtering these
events. Local shortcuts must still preserve releases for presses already accepted
for forwarding.

Keep forwarding-session identity separate from compositor lock/inhibition.
Ending forwarding stops new input and discards uncommitted delayed keys. On focus
loss, preserve input already accepted by the output queue and append releases
after it, even if the hardware has not received those presses yet. Release must
remain possible when the ordinary queue is full. A full mouse queue rejects
new events that cannot be merged rather than disabling all forwarding. Do not
silently discard a release for an already-forwarded button press: provide a
release path outside ordinary capacity. If ordered button transitions cannot be
preserved, clear pending mouse work and request neutral mouse state rather than
leave a button stuck. Resume fresh mouse input when dispatch capacity is available;
do not replay rejected events. An in-flight transaction cannot be recalled;
failed releases are not blindly retried.

HID disconnect is separate from queue saturation. Immediately stop forwarding,
clear all pending input, delayed keys, and held-state bookkeeping. Attempt
neutral keyboard/modifier/button reports only when the transport is usable;
a disconnected device cannot receive them. Reinitialize with neutral input before
forwarding fresh events after reconnect. HID disconnect must preserve
absolute/relative capture mode. 

Keep the output event queue reasonably bounded before consumer-side merging;
the exact limit is an implementation choice. Keep delayed keys in separate
storage, naturally bounded by the configured ordered prefixes. A repeated press
cannot extend a prefix; it flushes pending keys before being forwarded. Delayed
storage needs no additional capacity limit.
Preserve key/button transitions and keep the emergency release path available.
Use reasonable backlog-age and accumulated-motion limits to prevent stale input
or unbounded motion even when few entries are pending.

### Motion and ordering

Adjacent-motion merging keeps the newest absolute position or sums relative
movement without crossing key, button, scroll, mode, geometry, session, or release
boundaries. A click keeps its associated position. Merge compatible pending motion
that accumulates while the controller owner sends a HID message. Dispatch as soon
as that owner is available; do not intentionally wait to collect more events.

Fractional remainders survive ordinary motion but clear on release, disconnect,
mode change, or geometry change. Normalize companion Wayland axis events into
one wheel delta before queueing. Merging adds no deliberate delay and is separate
from protocol packet splitting or firmware-required pacing.

### Key delay

Key prefixes and their delay are hardcoded initially, rather than exposed as user
settings. Preserve left/right identity. Uncommitted keys remain separate from the
output queue so their intentional delay cannot block mouse motion. Committing
preserves every event individually and in order; delayed events are not merged.
Existing committed holds make new key presses immediate. Extending an accepted
prefix may restart the delay; duplicate presses and repeats must not extend it.
Expiry commits without needing a new event.

Pure mouse motion continues without waiting for or committing delayed keys.
Any release, mouse button press, or nonzero wheel input commits pending keys
before its own event enters the output queue. Both use the same serialized
controller connection; independent progress does not imply parallel device I/O.
Cancellation, focus loss, disconnect, overload, and shutdown discard uncommitted
events. A full mouse queue does not by itself discard delayed keys or end keyboard
forwarding. Intentional key delay is separate from dispatch backlog age. Disabling
delay commits pending presses without resetting held state or the forwarding
session.

This cannot recognize every host shortcut or retract keys already committed to
the output queue. Delayed taps still require hardware delivery verification.

### Key-slot overflow

When ordinary key slots are full, drop the extra press and preserve existing
holds. Do not retain rejected presses or replay them when a slot becomes
available. A later press can use a free slot; a release for a key that was not
held is harmless. Modifiers are separate from ordinary key slots.

Choose concrete key prefixes, delay, and other tuning constants during
implementation. Key delay serves host shortcuts in absolute mode and is
disabled in relative mode. Entering relative mode commits pending key
presses before subsequent forwarded input, without resetting held state.

## Geometry and presentation

Capture dimensions and actual TARGET resolution are independent. V4L2 capture
mode dimensions do not supply the target aspect information for this hardware.
The separate metadata channel supplies HDMI input resolution. Auto aspect uses
that information; users can override the content aspect at runtime. This does
not change the capture mode.

If video metadata is unavailable, Auto retains the latest usable metadata. If
none has been received, Auto uses capture aspect. Preserve runtime settings and
the latest usable geometry through connection loss.
Video signal loss does not disable absolute positioning: use the same geometry
rules and display rectangle over the fallback image.

With Scale to aspect enabled, content fills the frame and the viewer corrects
its aspect. With it disabled, video keeps capture aspect and the desktop is
assumed to fit centrally with preserved aspect. The viewer resizes the whole
frame without cropping. Controls are described in [UI.md](UI.md).

Application logic decides the intended aspect. UI calculates the display
rectangle from that aspect and window size, then applies its size/position to the
video output through the Wayland/GStreamer adapter. With `waylandsink`, use its
render-rectangle API and the required parent-surface commits; resizing an
application-owned parent surface alone does not resize the sink's internal video
subsurfaces. Do not manipulate those GStreamer-owned surfaces directly.
Player does not choose aspect policy or resize the user window, and aspect changes
do not restart capture. UI and input share a resolution-independent description
of content aspect and the full TARGET ABS area within the captured frame.
Relative motion normalization uses the same committed layout snapshot.

Keep source metadata, capture geometry, intended aspect, Wayland logical layout,
physical scale, and geometry revision distinct. The ABS area may differ from the
displayed frame or extend beyond it to represent upstream cropping. New presses
and scrolling require their visible intersection; drags clamp there and releases
remain possible outside it. Handle empty/tiny areas safely and serialize geometry
changes with input using matching layout snapshots.

The OSD and fallback image remain available through pipeline restart/teardown.
OSD overlays have transparent input regions; popup input behavior is specified
separately in [UI.md](UI.md). Requested/confirmed lock and inhibition are separate
observations, with unsupported capabilities reported honestly.

## Capture selection and output

The capture backend reports supported format/dimension/frame-interval
combinations. Application control chooses; Player executes and reports
the actual negotiated result. Keep frame rates rational and capabilities bounded
and cached per connection.

Capture policy prefers 1920×1080 with format priorities NV12, then YUYV, then
MJPEG. Within 1920×1080, prefer interactive frame rates (25 fps and above),
choosing the highest advertised rate per format. Only combinations reported for
the active connection are eligible. When no supported 1920×1080 combination
exists, fall back to 1280×720 and then to other advertised resolutions, keeping
the same format priorities and choosing the highest rate within each format.
Report a fatal configuration error only when no supported mode exists. Player
trusts the selected mode's eligibility and checks the negotiated result when
available. Window resize changes layout, not capture mode.

Capture encoding and buffer sharing are separate choices. DMA-BUF is an optional
optimization, independent of the selected encoding, dimensions, and frame rate.
USB 2 connections are valid configurations; select from their advertised modes
using the same capture policy.

Use `waylandsink`, with capture, conversion/decoding, and presentation owned by
GStreamer through Player. UI supplies its display/surfaces and applies the render
rectangle through a safe, lifetime-aware output adapter. Negotiated DMA-BUF does
not alone prove zero copy or direct scanout.

Player chooses a compatible processing path while preserving the selected capture
mode. The default order is direct presentation, decoding or conversion in
hardware, then decoding or conversion in software. Direct presentation adds no
decoder or color conversion before the compositor. One ordered configuration
override controls both eligible paths and their order, allowing paths to be
forced or excluded. Only compatible listed paths are tried; omitted paths are
not appended implicitly.

Try each eligible candidate at most once, fully stopping and releasing a failed
candidate before starting its replacement. Explicit support failures or unavailable
processing resources permit the next path. Capture access failures, including
permission denial, a busy device, or loss of the capture connection, stop the
sequence. Unclassified failures and uncertain cleanup also stop it.
Every playback restart tries the full configured order without caching
previous path failures. If no candidate works, report the attempt reasons without
treating every failure as an unsupported capture format.

Serialize reconfiguration and recovery through the single capture owner. Coalesce
requests, mark planned frame gaps, check the negotiated capture mode, and bound
fallback/rollback. Report frame availability independently of configuration
success. Pipeline selection belongs to Player; connection recovery belongs to
application control. Preserve usable HID, metadata, OSD, and local controls.

## Frame capture and screenshots

Player exposes one shared, non-blocking frame tap after capture validation and
corruption rejection and before per-path decoding or conversion. The tap does no
frame mapping, copying, conversion, or encoding itself; consumers process frames
off the playback thread, and playback topology and path priority stay unchanged.

Screenshots are a one-shot consumer of that tap. They support the selected
capture formats and publish PNG files atomically without overwriting existing
files. Because PNG has no display-aspect metadata, screenshots bake the resolved
display aspect into their pixel dimensions. Future recording and monitoring
should reuse the same tap and format knowledge while owning their own pipelines.

## Video metadata and monitoring

The metadata owner reports the latest successfully obtained video metadata
separately from its connection state. Before the first successful query, no metadata is available;
this does not mean the source signal is absent. Distinguish reported signal
presence, reported absence, and unsupported signal detection. Preserve sample
times and raw values alongside interpreted dimensions, rate, pixel clock, and
signal validity. Zero indicates unavailable or invalid dimensions, frame rate,
or pixel clock; consumers must not interpret it as usable source geometry.
Device-specific geometry corrections belong to verified backend profiles, not
universal rules.

All video metadata is best effort. Report available values without requiring them
to be mutually consistent or stabilizing successive metadata updates. Consumers
must choose sensible values for their purpose and handle missing or implausible
data. Keep the latest successfully obtained metadata across query failures,
disconnects, and reconnects until a newer successful query replaces it. Its timestamp records
when the hardware query completed successfully. Connection loss does not prevent
consumers from continuing to use the latest data. Application control owns
fallback geometry for presentation and absolute input mapping.

Keep the normal metadata polling rate slow to avoid unnecessary device work.
Application logic may request a temporary burst at a faster rate. A capture gap
detected by Player can indicate a TARGET mode change; use its stall/restore hint
to request a burst and obtain fresh source metadata sooner. This is a reason
for Player's frame monitoring, not proof that every stall is a mode change.
Updated metadata can correct aspect and absolute mapping without changing the
capture mode; automatic capture-mode selection remains deferred.

Application control supplies the burst deadline. The longest requested deadline
wins; repeated requests do not accumulate. A bounded maximum continuous burst
prevents permanent fast polling, after which slow polling resumes. Allow one
query in flight and one coalesced request. Keep slow polling because black/frozen
frames can still arrive at normal cadence. Planned capture changes must not
trigger competing recovery, and known HDMI absence must not cause restart storms.

## Ownership and shutdown

Start with synchronous device operations on ordinary owned threads. Thread counts
are implementation choices. Keep input quick, queues/notifications bounded, and
worker results generation-aware. Use readiness and one-shot deadlines rather than
a permanent fast UI tick.

Keep display/surfaces alive through sink shutdown. Reject new work, cancel
forwarding/timers/retries, attempt neutral input where usable, stop pipelines and
workers, quiesce callbacks, then destroy surfaces/display. Continue Wayland
dispatch needed during teardown; never block its thread waiting for a worker
that needs that thread to progress.

Timeouts do not forcibly cancel kernel ioctls or plugin teardown. Do not detach
workers retaining destroyed resources or spawn unlimited replacements.

## Verification

Use independent packet vectors, fake transports, and controllable clocks for
protocol, input policy, geometry, and recovery tests. Ordinary tests require
neither hardware nor arbitrary sleeps; Cargo checks exclude reference projects.
Verify fallback with application error handling delayed and test partial loss
without a compositor. Test discovery ambiguity, renumbering, queue overload,
stale events, focus/mode transitions, and orderly output teardown.

Hardware checks separately establish input delivery, readiness/reconnect behavior,
metadata interpretation, capture import, and latency. Compilation, protocol ACKs,
buffer arrival, and target input observation establish different things. Do not
claim end-to-end correctness from one alone. Follow the explicit hardware-test
opt-in and verification requirements in AGENTS.md and HID.md.
