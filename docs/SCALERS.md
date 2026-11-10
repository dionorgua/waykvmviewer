# External scaler hardware reference

This reference covers **DSC 301 HD**. IN1604 material is future reference only;
its features and command behavior must not be assumed to apply to DSC.

## Topology and startup

Support zero or one external scaler between TARGET and KVM capture:

```text
TARGET -> optional scaler -> KVM HDMI input -> capture frames -> viewer
```

Startup modes are no scaler, manual/noncommunicating scaler, or supported
communicating scaler. A communicating scaler must remain usable in manual mode,
which does not open its control port. A noncommunicating scaler cannot be inferred
from capture metadata; manual selection identifies it.

Resolve ambiguity at startup rather than choosing an arbitrary serial endpoint.
Lock the selected topology and backend kinds: reconnect may supply fresh endpoint
paths to the same backends, but must not change the scaler model, add or remove a
stage, or switch capture families. A later serial failure leaves the scaler stage in
best-effort mode. A scaler attached after a no-scaler startup requires restart.

Discovery inspects USB metadata without commands. Validate a selected candidate
through serial identification during initialization. Do not probe unrelated serial
devices. The DSC USB identity is a candidate matcher, not model identification.
Generic USB-to-RS232 adapters require explicit endpoint selection. Reconnection
rejects incompatible identities and reports ambiguous candidates.

## Observation model

Keep four observations distinct:

| Observation | Meaning |
| --- | --- |
| Scaler input | TARGET timing and source signal presence |
| Scaler output | Signal configured or generated toward KVM |
| MS2130S sideband | HDMI timing and signal received by KVM |
| Negotiated capture | Dimensions and cadence delivered as frames |

The goal is equivalent behavior through a supported scaler: actual TARGET
resolution and rate where available, correct signal reporting, correct
presentation, and aligned absolute mouse input. Scaler output timing is never
substituted for fresh TARGET timing. Preserve precision and distinguish
configured from measured timing.

## Required DSC read policy

Connection setup enables notification mode 3. Configuration is cached per
connection; notifications request only affected source observations; idle health
uses one signal query after ten seconds without a command response. Published
state contains only the selected source's signal, with independent freshness.
Command count is kept low because of the intermittent USB reply failure. Geometry
combines XIMG placement with per-side overscan.

Required application observations are the selected source's signal presence,
resolution and refresh rate, and paired normalized full/visible geometry for
absolute mouse positioning. Current input is used to display and to select the
correct signal flag. Output timing and identity are cached. Other inputs' signal
flags are discarded after selecting the relevant one. Raw geometry settings stay
private to the driver. Connection health and source ownership remain separate from
retained fallback values.

### Parameters, commands, and refresh triggers

`ESC` is byte 0x1b and `CR` is byte 0x0d. `<input>` is 1-3; `<format>` is 1 = RGB,
2 = YUV, 3 = composite, 4 = HDMI. Commands are reads unless explicitly identified
as connection setup. `I` supplies input, format, and source refresh together:
issue it once when that group needs refreshing, not once per table row.
Notifications do not require an acknowledgement.

| Parameter / purpose | Command | Read policy | Notification and required action |
| --- | --- | --- | --- |
| Part number / model validation | `N`; derive model from the supported part number | **Once per connection.** | No periodic read. Revalidate on reconnect. |
| Firmware version / diagnostics | `*Q`; accepts the `Bld` tag | **Once per connection.** | No periodic read. Reread on reconnect. |
| Configured output width, height, and refresh / geometry reference and Information | `ESC RATE CR`; decode the output preset | **Initially per connection; targeted rereads after output changes are acceptable. No periodic read.** | `Rate<code>` supplies the same preset code as the RATE query. Invalidate affected geometry; use the existing decoder, or a direct timing read if one exists. |
| Selected input and input format / signal selection and geometry cache keys | `I` | Initially; then only when required source information is invalidated. | `In<input> All` updates the input directly and invalidates the previous source observations. `Reconfig` requires fresh source information. No separate `!` query is needed. |
| Selected source's signal presence / No signal reporting | `ESC 0LS CR` | Initially, on relevant events, and for the idle heartbeat. | `In<input> All` and `Reconfig` request a signal check. Neither message carries a presence flag. An unchanged heartbeat result triggers no other reads. |
| Source sampling width and height / derive source resolution and aspect | `ESC APIX CR` and `ESC ALIN CR`; restore nominal dimensions for recognized overscanned modes | Initially when present; refresh the pair only when affected. | `In<input> All`, `Reconfig`, `Img`, sampling hints, or a relevant `Oscn` change invalidate sampling. Read only while the selected source is present. |
| Source vertical refresh rate / source timing display | `I` | Initially when present; refresh with affected source information. | `In<input> All` or `Reconfig` invalidates the source timing. Zero or unavailable frequency is not a substitute for the signal-presence query. |
| Image position and size / geometry calculation | `ESC XIMG CR` | Initially when present; then only when affected. | `In<input> All`, `Reconfig`, `Img`, or a relevant `Rate`, `Aspr`, or `Oscn` change invalidates geometry. Refresh XIMG as needed; do not refresh unrelated configuration. |
| Fill/Follow / placement change trigger | No query needed: XIMG supplies the resulting placement | **Never queried.** | Relevant `Aspr<input>*<value>` invalidates geometry and requests XIMG. Do not apply a second Fill/Follow fit. |
| Overscan / private geometry dependency | `ESC <format>OSCN CR` | **Once per encountered format per connection**, when geometry first needs it. | `Oscn<format>*<value>` updates that format's cache directly. Refresh APIX, ALIN, and XIMG if it affects the current source; no confirming OSCN read. |
| Notification mode / connection setup | **Set** `ESC 3CV CR`; expect `Vrb3` | **Set once on every connection**, before the initial state read. | Enables unsolicited notifications and tagged query replies. The acknowledgement is sufficient; a separate CV query is not required for normal startup. |

**Once means once per connection, not once per application lifetime.** Output
configuration, identity, and overscan are not included in periodic source
refreshes. Populate overscan caches lazily for the active format; do not query all
formats in advance. If a valid notification already supplies a setting, no initial
query for that setting is needed. A known reset, reconnect, or explicit forced
refresh may require rereading invalidated configuration; an ordinary source change
does not invalidate every cache.

Output timing is the configured preset, not a measurement of HDMI delivery or
actual AFL-adjusted output refresh. Undecodable custom presets remain unavailable.
Output dimensions are needed to interpret image coordinates; negotiated capture
dimensions may differ because capture can resize the image.

Output settings change rarely. Prefer a targeted read of numeric output timing over
adding a large preset lookup table, if such a read is available. The documented
`ESC RATE CR` query returns only the preset code, like `Rate<code>`; rereading it
does not remove the need to decode that code. No direct numeric output-timing query
is documented for DSC 301 HD, so the existing decoder remains necessary.

For DSC 301 HD, no documented command enables automatic reporting of complete input
resolution and refresh rate. The guide documents no subscription or periodic
status-report command. Mode 3 reports source changes as `Reconfig`, which carries
no replacement timing values. Use the event to request `I`, `APIX`, and `ALIN` when
the source is present; those reads occur on change, not periodically. The
`Rate<code>` notification provides the configured output resolution and refresh
through preset decoding.

### Startup, notifications, and idle health

On each connection, validate identity, enable `3CV` and receive `Vrb3`, then obtain
the initial required observations. Identification accepts tagged and untagged
replies because the device may already be in mode 3. Handle notifications during
setup and queries, not only while idle. Enabling notification mode is the only
setting write; input selection, picture settings, output settings, and test
patterns remain untouched.

- Coalesce related notifications into one refresh. `Reconfig` and `Img` carry no
  replacement values; a setting notification carrying its value updates that cache
  directly without rereading.
- Input/source changes invalidate affected in-progress reads. Do not combine
  dimensions or geometry from different source states. Keep refreshes bounded and
  tolerate unavailable observations; SIS reads are not atomic.
- On signal absence, publish absence without querying APIX, ALIN, or XIMG. Retain
  the last usable timing/geometry only as fallback; on return, refresh missing
  dependencies.
- Parse `Test<value>` and `Glok<value>` without treating them as errors. Do not poll
  TEST, GLOK, or AFL status; `Glok` reports the AFL setting, not measured output.
- Ignore `SsavS<value>` for refresh scheduling. Use `Reconfig` and `In<input> All`
  to request `0LS`, with the idle heartbeat as fallback.
- `HplgO1` is an output-link hint, not proof of source presence or a changed RATE
  preset; it must not trigger an unconditional snapshot.
- Accept complete `Ximg`, `Apix`, `Alin`, `Hctr`, `Vctr`, `Hsiz`, or `Vsiz`
  payloads when received; update caches or request missing affected observations.
  Incomplete geometry remains unavailable.

The idle heartbeat is one `ESC 0LS CR` after ten seconds without a command response.
Successful reads and valid SIS rejections postpone it; notifications and no-op
cache work do not. An unchanged signal result updates presence and communication
health only, never timing or geometry freshness. Newly detected absence clears
source data; presence return requests missing data, reusing that signal result
unless selection changes. Stable idle operation uses six commands per minute.

### XIMG and overscan geometry

Overscan removes the selected percentage from each source edge. At 5%, a
1920-pixel source loses 96 pixels per horizontal side; 90% of the width remains.
The remaining source is stretched into XIMG, which may be shifted, stretched,
reduced, or partly/entirely outside output. Fill/Follow generates placement; do not
apply another fit after XIMG.

For normalized XIMG `(x, y, w, h)` and per-side overscan fraction `p`:

```text
visible_area = (x, y, w, h)
full_width  = w / (1 - 2p)
full_height = h / (1 - 2p)
full_area   = (x - p*full_width, y - p*full_height, full_width, full_height)
active_area = full_area intersect visible_area intersect output_frame
```

Use the full area for absolute coordinate mapping and, when viewer aspect
correction is enabled, presentation aspect. Use the active area for pointer
movement, presses, scrolling, drag clamping, and the Scale outline. Keep accepted
releases possible outside it. A small XIMG must not make cropped-away margins
clickable; an entirely offscreen source has no active area or outline. Capture
resizing preserves the normalized rectangles. Explicit aspect overrides bypass
scaler geometry.

A DSC 301 HD trace at firmware `1.28.0001` reports `Apix3*1728`, `Alin3*0972`,
`Oscn4*2`, and full-output XIMG at 1920x1080. APIX/ALIN describe sampling after
the 5% per-side crop, not the original 1920x1080 desktop. The normalized full
projection is `(-1/18, -1/18, 10/9, 10/9)`; the visible area remains the whole
frame, so frame corners map to 5–95% of the full desktop.

The guide limits overscan to SMPTE modes: NTSC/PAL/SECAM, 480p/576p, 720p,
1080i/p, and 2K. The driver recognizes 720x480/576, 1280x720, 1920x1080, and
2048x1080, including 90% or 95% cropped sampling. Recognized cropped counts
restore nominal source dimensions for consumers; matching allows one pixel of
integer rounding per axis. Keep raw sampling separate from restored dimensions so
later XIMG-only refreshes use the same basis. A saved percentage is ignored for
other dimensions, including PC modes such as 1280x1024. Unknown overscan leaves
geometry unavailable for recognized native or cropped modes.

### Centered Follow and aspect correction

A source change from 1920x1080 to 800x600 with a centered Follow output reports:

| Observation | Before | After |
| --- | --- | --- |
| Input dimensions | 1920x1080 | 800x600 |
| Output preset | `Rate84`: configured 1920x1080p60 | Unchanged |
| Aspect setting | `Aspr3*2`: Follow | Cached; no setting change |
| Overscan | `Oscn4*0` | Cached; no setting change |
| XIMG | `+00000*+00000*01920*01080` | `+00240*+00000*01440*01080` |

The new XIMG describes the centered 1440x1080 image with 240-pixel side bars
inside 1920x1080 output. The driver normalizes XIMG directly to
`(0.125, 0, 0.75, 1)` and does not fit the source into that rectangle again. The
shared transform displays the whole output at 16:9 while mapping absolute input to
the inner 4:3 desktop. Switching 16:9 -> 4:3 -> 16:9 preserves output presentation
aspect while updating source dimensions and mouse area.

## DSC 301 HD USB discovery

| Property | Value |
| --- | --- |
| USB VID:PID | `1ce2:0002` |
| Manufacturer | `Extron` |
| Product | `Product` |
| USB serial descriptor | Absent |
| Control endpoint | tty (for example `/dev/ttyACM2`) |
| Interface driver | `cdc_acm` |
| Control interface number | `00` |

The shared device inventory enumerates USB tty endpoints and retains VID/PID,
devnode, and USB ancestor. Match tty plus `1ce2:0002`; do not rely on the node
number, interface number, driver, or generic product string. This is a candidate
identity, not proof of model or communication; SIS part-number validation happens
during connection initialization.

Normal startup reports Extron candidates and accepts zero or one. Multiple
candidates are an ambiguity error. Discovery does not open the port or send SIS
commands. The selected scaler stage and backend remain fixed until restart; a
failed validation preserves usable video and HID and is retried through shared
recovery.

## Geometry model

Geometry uses two normalized rectangles relative to scaler output:

- `full_area` is the projection of the entire TARGET desktop, including
  cropped-away edges. `(0,0,1,1)` means full output; inset rectangles represent
  bars, offsets represent placement, and negative origins or edges beyond 1
  preserve cropped target regions. Do not clip this coordinate-mapping rectangle.
- `visible_area` is the source image footprint after upstream cropping and
  placement. It may extend outside output or be entirely offscreen.

Use `full_area` for absolute coordinate mapping and presentation aspect. Use the
intersection of both rectangles with the capture frame for pointer bounds and the
Scale outline. Preset IDs, Fill/Follow, XIMG, overscan, and the raw SIS format code
remain private to the driver. Auto-switch, screen-saver, and frame-lock status are
not queried. For DSC, input labels are `VIDEO`, `RGB/R-Y,Y,B-Y`, and `HDMI`.

## Synchronous DSC 301 HD driver

`ExtronScaler` owns one serial connection and exposes synchronous open, identity,
refresh, cached status, signal checks, idle change reception, and close operations.
Run it on a hardware owner thread, never on the Wayland/input thread. The shared
serial byte-I/O adapter also serves HID controllers at the baud rate selected by
their backend. DSC opens at 9600 baud, 8N1, without flow control or intentional
DTR/RTS changes.

Opening writes one CR as an experimental command boundary, drains input to a
100 ms quiet interval within an overall deadline, then sends `N` and `*Q`. Only
part `60-1253-01` is supported. Identification accepts untagged replies and
`Pno`/`Bld` tags, so an already verbose device can be reopened. The driver then
sends `ESC 3CV CR` and requires `Vrb3` before initialization succeeds. A failed
part or mode setup closes the connection.

Each status query has one deadline covering all partial writes and reads. Lines
are CRLF-framed and bounded to 512 bytes, with 8192 received bytes and 64 lines
permitted before a reply. Known notifications become bounded refresh hints.
Transaction timeouts, malformed replies, and I/O failures close the session; no
query is automatically replayed. Valid SIS rejections leave communication usable.

Status includes selected input, its signal observation, source dimensions
(restored to nominal size for recognized cropped sampling), vertical refresh,
decoded output timing, and normalized target geometry when resolvable. Output
timing describes configuration, not measured output; frame lock can affect actual
refresh. Input signal absence is a successful observation with unavailable source
timing and geometry, not a transport failure. Inapplicable sampling, image, or
overscan queries (E14/E17) leave the corresponding fields unavailable.

General information is read once per source refresh. Relevant notifications
interrupt affected in-progress reads; the current reply is consumed, then remaining
dependent reads stop. There is no second `I` consistency query. SIS queries remain
non-atomic: a lost or late notification can leave source timing stale, and an
unchanged heartbeat cannot detect a resolution-only change.

### Notifications and example replies

Notification values are coalesced into refresh hints. The first number in `Oscn` is
the input **format**, not the selected input: 1 = RGB, 2 = YUV, 3 = composite,
4 = HDMI. The second number is the overscan setting: 0 = 0%, 1 = 2.5%, 2 = 5%.
`Rate` reports the configured output preset, not HDMI color encoding or measured
output refresh. `Glok` reports the AFL setting, not proof of actual lock.
`HplgO1` is a hotplug event on HDMI output 1; the `1` identifies the connector,
not a connected/disconnected flag.

| Action | Notification |
| --- | --- |
| Select input from the front panel | `In1 All`, `In2 All`, `In3 All` immediately |
| Execute Auto-Image | `Img` |
| Change output resolution/rate in the OSD | `Rate92`, `Rate66`, `Rate84` |
| Change test pattern | `Test<value>`; `Test0` disables the pattern |
| Unplug/plug an input or change source resolution | `Reconfig` |
| Enter screen-saver mode | `SsavS2` |
| Wake the target from sleep | `SsavS0`, then `HplgO1`, then `Reconfig` |
| Change input AFL setting | `Glok0`, `Glok1` |
| Change HDMI input aspect | `Aspr3*1` (Fill), `Aspr3*2` (Follow) |
| Change overscan | `Oscn1*2`, `Oscn1*1`, `Oscn1*0`, `Oscn4*0`, `Oscn4*1` |

Coalesce the `Reconfig` burst and refresh source observations; do not add a
separate full refresh for each other message or assume the RATE preset changed.

Example replies from a DSC 301 HD:

| Query | Reply / meaning |
| --- | --- |
| `N` | `60-1253-01` |
| `Q` | `1.28` |
| `I` | `Vid3 Typ4 Std- Blk0 Hrt067.4 Vrt059.9` |
| `ESC 0LS CR` | `0*0*1`: HDMI input 3 present |
| `ESC APIX CR`, `ESC ALIN CR` | `1920`, `1080` |
| `ESC RATE CR` | `84`: configured 1920x1080 progressive, 60 Hz |
| `ESC 3ASPR CR` | `2`: Follow |
| `ESC XIMG CR` | `+00000*+00000*01920*01080` |
| `ESC 4OSCN CR` | `0`: no overscan |

ESC is byte 0x1b and CR is 0x0d. Replies end in CRLF. The 59.9 Hz value does not
imply 59.94 Hz.

CV mode 3 enables unsolicited notifications and tagged query replies. The supplied
DSC guide omits the CV command; mode 3 is used on DSC.

### Intermittent USB reply failure

The DSC can stop returning SIS replies after an unpredictable number of queries.
Writes complete successfully, but no reply arrives; reopening or re-enumerating
the device can restore communication temporarily. No specific trigger is known.
Command pacing, queue depth, `cdc_acm` reload, USB reset, DTR/RTS, BREAK, and USB
unconfigure/reconfigure do not reliably recover it. Command count is therefore
kept low, and a timed-out session is retired rather than retried in place.

## Worker

One backend is owned by a dedicated thread outside the Wayland/input thread. A
nonblocking handle provides open, close, refresh, cached status, notifications,
wakeup registration, and shutdown. Lifecycle requests use a bounded FIFO; no device
I/O runs on the calling thread. Refresh hints coalesce and are connection-generation
aware; notifications are coalesced snapshots, not an ordered event history.
Retained status survives failure and reopen, while consumers own fallback policy.
Shutdown is bounded and reports Stopped only after resources are released.

## Application integration

Only the startup-selected scaler owner participates in recovery scans. Fresh
endpoint paths come from the same Extron matcher and ambiguity checks. Finding a
new scaler during another role's recovery cannot change a direct-capture setup.
Open attempts remain generation-scoped, so a retained failure cannot trigger
duplicate opens.

Upstream TARGET observations stay separate from downstream MS2130S metadata.
Capture stall and restore hints request downstream metadata work only; they do not
cause scaler commands. Source timing comes from scaler input; capture and
scaler-output dimensions are not substituted in the OSD. Fresh absence drives the
no-signal overlay without stopping live scaler video. Known source presence plus
downstream absence displays No video signal from scaler. Actual capture failures
remain distinct.

Source timing and normalized geometry are retained as fallback through
communication failure and unavailable readings. Auto uses the scaler's target
rectangle; explicit 16:9, 4:3, or 5:4 bypasses scaler mapping and applies the Scale
checkbox to the whole capture, including after serial failure. The SCALER
indicator is green for validated communication, red for an expected or discovered
communicating scaler that is disconnected or failed, and is not shown as a failed
serial device in manual mode. An open port alone does not justify green.

Manual mode cannot recover true source timing or signal presence hidden by a
scaler. Input switching, EDID, output-timing writes, picture-setting writes, mute,
freeze, and HDCP are out of scope.
