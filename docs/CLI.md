# Command-line interface

`waykvmviewer` uses automatic discovery and sensible defaults when run without
options. This page documents the option surface, selector syntax, and capture-mode
rules.

## Synopsis

```text
Usage: waykvmviewer [OPTIONS]

Device discovery:
  -l, --list                      List detected devices and exit
  -a, --all                       Include unsupported devices in --list

Device selection:
      --capture <SPEC>            Video capture device [default: auto]
      --metadata <SPEC>           Capture metadata device [default: capture]
      --metadata-protocol <P>     Metadata protocol override [default: auto]
      --hid <SPEC>                HID controller serial device [default: auto]
      --hid-protocol <P>          HID protocol override [default: auto]
      --hid-baudrate <BAUD>       HID serial baud rate [default: auto]
      --scaler <SPEC>             Extron scaler serial device [default: auto-or-none]
      --scaler-protocol <P>       Scaler protocol override [default: auto]
      --scaler-baudrate <BAUD>    Scaler serial baud rate [default: auto]
      --audio <SPEC>              Audio source [default: auto]
      --follow                    Treat all /dev/... specs as follow:/dev/...

Configuration and controls:
      --capture-mode <MODES>      Comma-separated capture mode rules [default: auto]
      --pipeline <ORDER>          Comma-separated playback path order, or 'list'/'help' [default: offload,hardware,software]
      --gpu <GPU>                 GPU selector, or 'list'/'help' [default: auto]
  -k, --menu-key <KEY>            Menu / prefix key [default: ScrollLock]
      --app-layout <LAYOUT>       Local shortcut layout [default: auto]
      --ocr-languages <LANGS>     OCR languages, auto, list/help [default: auto]
      --screenshot-dir <DIR>      Directory for screenshots [default: .]
      --no-wait                   Exit if initial discovery cannot start the viewer

General:
  -h, --help                      Print help
  -V, --version                   Print version
```

## Running with Flatpak

For Flatpak installations, replace `waykvmviewer` in the commands below with
`flatpak run io.github.dionorgua.waykvmviewer`. Pass CLI options directly after
the application ID, without an extra `--` separator. For example:

```sh
flatpak run io.github.dionorgua.waykvmviewer --list
flatpak run io.github.dionorgua.waykvmviewer --hid-baudrate 115200
```

## Device selector syntax

`--capture`, `--metadata`, `--hid`, and `--scaler` share these selectors:

- **`auto`** — select the unique supported device for the role. A missing device
  or more than one match fails startup. At the discovery handoff, bind to its
  VID:PID for the session. Reconnect accepts only that device type, even if its
  device-node path or USB port changes.
- **`auto-or-none`** — select one supported device if present; zero means the role
  is absent for the session; more than one match is ambiguous. A selected role
  binds like `auto` and can reconnect. An absent role stays absent even if a
  matching device appears later. Default for `--scaler`.
- **`none`** — disable the role and its recovery for the session.
- **`VID:PID`** — select the unique matching endpoint in the role's subsystem.
  Hex, case-insensitive, with optional `0x`. Zero or multiple matches fail
  startup; reconnect follows the identity.
- **`/dev/...`** — select a sticky device path. It must exist in the inventory.
  Symlinks are resolved to their current target. Reconnect stays on the path
  unless `follow:` or `--follow` is used.
- **`follow:/dev/...`** or `--follow` — resolve the endpoint's USB identity at
  startup and follow that identity across reconnects. Requires a USB-backed
  endpoint. Uniqueness is checked by VID:PID as soon as the path resolves,
  including the first discovery attempt. Multiple matches keep discovery
  waiting, just like an explicit VID:PID selector (`--no-wait` exits instead).
  `--follow` applies to capture, metadata, HID, and scaler specs.
- **`list` / `help`** — print the relevant inventory, protocols, modes, keys, or
  layouts and exit.

Discovery may revise automatic selections while waiting for a valid result.
Once startup proceeds, enabled roles, device bindings, backend protocols, and
serial baud rates are fixed for the session. Disconnects leave selected roles
waiting for their bound endpoints; they do not enable other roles or select
another device type. Multiple endpoints matching a binding remain ambiguous.
Another unit with the same VID:PID can replace the original; VID:PID does not
identify an individual unit. Restart the application to resolve the original
CLI options again and use a different device type or a previously absent role.

For a bound sticky path, reconnect matches that path without repeating the
discovery support filter, even if its USB identity changes or it is non-USB.
The original backend protocol and baud rate are retained; the replacement must
still pass that backend's connection validation.

Non-USB serial paths such as `/dev/ttyS0` are accepted for HID and scaler only
with a protocol override. They are not selected by `auto`.

`--audio` uses a separate subset: `auto`, `auto-or-none`, `none`, `node:NAME`,
`VID:PID`, and `list`/`help`. It does not accept `/dev/...` or `follow:`.

## Capture

`--capture` accepts `auto` (default), `auto-or-none`, `none`, and explicit
device specs.

- `auto` and explicit specs are required at startup.
- `auto-or-none` with no capture omits capture for the session. Capture-paired
  metadata is also omitted; plugging in a capture later does not enable them.
- `none` disables capture and its recovery. `--metadata capture` resolves to
  `none`; independent metadata selections remain active.

`--capture list` and `--capture help` print the full device inventory and exit.

## Metadata

`--metadata` accepts `capture` (default), `auto`, `auto-or-none`, `none`, and
explicit device specs.

- `capture` uses the selected capture device's USB identity. It requires a
  single supported metadata endpoint with that identity; zero or multiple
  matches fail startup. If `--capture none`, metadata resolves to `none`. If
  `--capture auto-or-none` resolves to no capture, paired metadata is omitted
  for the session.
- `auto-or-none` selects one supported metadata endpoint if present; zero
  disables metadata for the session; more than one is ambiguous.
- `none` disables metadata and its recovery. Video and HID continue; source
  timing and geometry use unavailable or last-known values.

`--metadata-protocol` accepts `auto` (default), `list`/`help`, `ms2109`,
`ms2109s`, `ms2130`, or `ms2130s`. A forced protocol lets an explicit metadata
selector use a matching rebranded or reflashed endpoint. Duplicate endpoints
remain ambiguous, and the override does not guarantee compatibility.

## HID

`--hid` accepts `auto` (default), `auto-or-none`, `none`, and explicit device
specs.

- Without `--hid-protocol`, explicit HID selections are restricted to supported
  controllers. With a forced protocol, any matching tty endpoint may be used,
  including non-USB ports; such selections reconnect by the same sticky path.
- `none` disables HID and its recovery. HOST and TARGET indicators are red,
  local menus and shortcuts remain available, and the local cursor stays
  visible.
- `auto-or-none` selects one supported controller if present; zero disables HID
  for the session; more than one is ambiguous.

`--hid-protocol` accepts `auto` (default), `list`/`help`, `kvm-go`, or `ch9329`.
`--hid-baudrate` accepts `auto` (default) or a positive integer. Explicit baud
wins, then the forced protocol, then the USB identity:

| Source | Baud |
| --- | --- |
| explicit `--hid-baudrate` | that value |
| `--hid-protocol kvm-go` | `115200` |
| `--hid-protocol ch9329` | `9600` |
| `auto` + KVM-Go USB identity | `115200` |
| `auto` + CH9329 USB identity | `9600` |

When HID is `none`, protocol and baud options have no effect.

## Scaler

`--scaler` accepts `auto-or-none` (default), `auto`, `none`, and explicit device
specs.

- `auto` requires exactly one supported scaler at startup.
- `auto-or-none` selects one supported scaler if present; zero disables the
  scaler for the session; more than one is ambiguous.
- `none` disables the scaler and its recovery.
- Explicit specs are restricted to supported Extron control ports unless
  `--scaler-protocol` is provided. With a forced protocol, any matching tty
  endpoint may be used, including non-USB ports; such selections reconnect by
  the same sticky path.

`--scaler-protocol` accepts `auto` (default), `list`/`help`, or `extron-sis`.
`--scaler-baudrate` accepts `auto` (default) or a positive integer. Explicit baud
wins, then the forced protocol, then the USB identity; `extron-sis` uses `9600`.
Recovery never changes the selected backend, protocol, or baud rate.

When the scaler is `none`, protocol and baud options have no effect.

## Audio

`--audio` accepts `auto` (default), `auto-or-none`, `none`, `node:NAME`,
`VID:PID`, and `list`/`help`.

- `auto` selects the unique audio source belonging to the selected video
  device's USB device. Zero or multiple matches fail startup; there is no
  default-source fallback. If capture is disabled, absent, or non-USB, `auto`
  has no pairing. With `--capture none`, or `--capture auto-or-none` resolving
  to no capture, an unspecified `--audio` defaults to `none`; passing
  `--audio auto` explicitly still fails startup.
- `auto-or-none` uses the same matching. Zero matches disables audio for the
  session; unavailable PipeWire discovery also degrades to no audio; more than
  one match is a fatal startup error.
- `none` disables audio discovery, recovery, pipeline, and LED. The pause control
  remains visible but does nothing.
- `node:NAME` selects that exact PipeWire/Pulse source. It must exist at startup;
  a missing source is fatal. Recovery uses the exact node name, so a renamed node
  stays unavailable.
- `VID:PID` selects the unique matching USB audio source. Monitor and virtual
  sources are not eligible. Zero or multiple matches are fatal.
- Audio identity for `auto` and USB selectors is the USB vendor/product ID. Node
  names are runtime values. Non-USB sources are explicit-only.

`--audio list` prints all usable audio sources and selectors, including
unrelated and built-in recording devices for use with explicit `node:NAME`.
`--audio help` prints the selector help.

## Screenshots

`--screenshot-dir <DIR>` selects the directory used by Save screenshot and Save
area screenshot in the Capture menu (Scroll Lock + C, S and C, A by default).
The default is the current directory. The directory is created when needed.

Screenshots are saved as PNG files named
`waykvmviewer_YYYYMMDD_HHMMSS.png` in UTC, with a numeric suffix if that name
already exists. Each image is written to a temporary file in the same directory
and published atomically without overwriting when encoding finishes. Screenshots support NV12,
YUYV/YUY2, and MJPEG capture modes across the playback paths; MJPEG frames are
parsed and decoded before PNG encoding, and Direct DMA-BUF NV12/YUYV frames are
mapped directly. Area actions use the same output pipeline after cropping the
selected aspect-corrected frame region; Copy as image publishes a PNG image on
the Wayland clipboard. Each area workflow remembers its last confirmed rectangle
for the current session using normalized coordinates (currently Capture → Area);
it is not persisted. Future area workflows keep independent remembered selections.
Area selection also works keyboard-only with arrows/HJKL, Tab cycling top-left,
bottom-right, and move handles, Enter to confirm, O to hide the one-line
target-coordinate OSD readout, and modifier speed steps matching video-player
seek tiers (Shift fine, plain normal, Ctrl coarse, Ctrl+Shift very coarse).
Mouse dragging resizes from corners/edges, moves from inside with a 3 px move
threshold, and preserves double-click confirmation.

Because PNG has no display-aspect metadata, the current Scale settings are baked
into the output dimensions. Scale to aspect resamples the whole captured frame
to its displayed aspect without upscaling (for example, a 1920×1080 frame shown
as 4:3 is saved as 1440×1080). Preserve capture aspect keeps the original capture
dimensions, including any embedded bars.

## Device listing

`waykvmviewer --list` (or `-l`) scans the inventory and prints detected
endpoints grouped by role, then exits. Device-selection options such as
`--capture`, `--metadata`, `--hid`, `--scaler`, and `--audio` are ignored by
listing.

- The first column is the `0xVID:0xPID` selector for `--capture`, `--metadata`,
  `--hid`, or `--scaler`.
- The second column is the `/dev/...` path.
- An optional third column is the human-readable device name.
- The `Audio (--audio)` section lists audio sources tied to the listed capture
  devices.
- `--all` (or `-a`) includes other detected endpoints under
  `Other devices (unsupported)` and lists every audio source that `--audio list`
  lists, including non-USB, monitor, and virtual sources. Monitor/virtual
  sources are annotated.
- Non-USB, monitor, and virtual audio sources are shown with their `node:NAME` selector.
- `--capture list` and `--metadata list` print the full inventory and exit; they
  behave like `--list --all`.

Example:

```text
$ waykvmviewer --list
Capture (--capture):
  0x345f:0x2132  /dev/video0  MACROSILICON Openterface

Capture metadata (--metadata):
  0x345f:0x2132  /dev/hidraw0  MACROSILICON Openterface

HID controller (--hid):
  0x1a86:0xfe0c  /dev/ttyACM0  QinHeng Electronics Openterface Host

Audio (--audio):
  0x345f:0x2132  Openterface Analog Stereo

Scaler (--scaler):
  (none detected)

Showing supported devices only. Pass --all to include unsupported devices.
```

## Capture modes

`--capture-mode` defaults to `auto`. `--capture-mode list` and
`--capture-mode help` query the selected capture device and print its supported
modes in preference order:

```text
NV12:1920x1080@60
NV12:1920x1080@59.94
NV12:1920x1080@30
YUYV:1920x1080@60
MJPEG:1920x1080@60
```

The value is a comma-separated, ordered list of rules:

```text
FORMAT:WIDTHxHEIGHT@FPS
```

- `FORMAT`: `NV12`, `YUYV`, `MJPEG`, or `*`
- `WIDTH` and `HEIGHT`: numbers, or `*`; a numeric field may use `+` as an
  inclusive minimum (`1200+x*`, `*x1080+`)
- `FPS`: an integer, a two-decimal rate such as `59.94`, or `*`; `60+` means
  60 fps or higher
- `auto`: alias for `*:*@*`, appending all remaining unmatched modes in their
  ranked order

Rules are evaluated left to right against the device's ranked modes; the first
matching mode wins. The built-in ranking prefers `NV12` over `YUYV` over `MJPEG`,
then larger dimensions and rates. It tries 1080p raw modes first, then 1080p
MJPEG, then other 1080p modes, then 720p, then the remaining modes.

If no rule matches and `auto` is not present, capture fails with
`No supported video modes`; the viewer reports “No matching capture mode” and
recovery keeps retrying.

Examples:

```sh
waykvmviewer --capture-mode "NV12:1920x1080@60,YUYV:1920x1080@30,auto"
waykvmviewer --capture-mode "*:1920x1080@*,NV12:*@60,auto"
waykvmviewer --capture-mode "NV12:1200+x*@25+,auto"
```

## Playback pipeline

`--pipeline` controls which playback paths are eligible and the order in which
they are tried for each playback start or restart. The default is
`offload,hardware,software`. The value is a comma-separated list of:

- `offload` — present captured DMA-BUF frames directly; display is handled by
  the Wayland compositor without decoding or color conversion.
- `hardware` — decode and/or convert using hardware acceleration.
- `software` — decode and/or convert in software.

Paths are tried in the listed order. Omitted paths are not appended implicitly;
a configuration that excludes every path compatible with the selected capture
mode cannot start playback. Empty entries, unknown names, and duplicate paths
are rejected during startup before device discovery.

Both `--pipeline list` and `--pipeline help` print the accepted syntax and path
descriptions.

Example:

```sh
waykvmviewer --pipeline hardware,software
```

## GPU selection

`--gpu` configures GPU selection for the `hardware` playback path. The default
is `auto`.

An explicit selector restricts generated hardware pipelines to that GPU only;
playback never silently falls back to hardware on another GPU. If it does not
match exactly one available GPU, startup fails before device discovery. If the
selected GPU lacks the capabilities required for the capture format, the
`hardware` path is skipped and the next configured `--pipeline` path may run.
Accepted selectors are:

- `renderD128` or `/dev/dri/renderD128` — a DRM render node.
- `0000:00:02.0` — a PCI address.

With `auto`, the viewer requests `zwp_linux_dmabuf_feedback_v1` for the video
surface. If the compositor advertises a preferred display device that matches a
GPU in the discovered inventory, capable hardware candidates for that GPU are
placed first; remaining GPUs keep discovered inventory order. Without usable
feedback, discovered order is used. Explicit `--gpu` selection is never
overridden by compositor feedback.

Hardware candidates are filtered by capture-format capabilities. When
compositor feedback advertises format/modifier pairs, the DMA-BUF/DMA_DRM
candidate is constrained to a pair also supported by the VA postprocessor,
preferring pairs from the compositor's preferred device/tranches. If no
advertised pair is compatible, the DMA-BUF candidate is skipped and system-BGRA
is preferred on the same GPU. Without feedback, the DMA-BUF candidate is tried
unconstrained first, followed by a system-BGRA fallback on the same GPU when
both output modes are supported. The system-BGRA variant adds a memory copy and
is not zero-copy.

`--gpu list` prints the detected DRM render nodes with their PCI addresses,
human-readable names, and discovered VA-API decoder/encoder/postprocessing
capabilities. `--gpu help` prints the selector syntax.

## Playback diagnostics

Normal startup logs at info level show GPU inventory entries, whether GPU
selection is automatic or overridden, the generated playback candidate list,
why a GPU was skipped for a capture format, each Hardware candidate’s factory
names, output memory mode, and matched DRM format/modifier, every attempted
pipeline with its GPU and snippet, and each failed or exhausted attempt.

Set `RUST_LOG=waykvmviewer=debug` to include full decoder/encoder/postprocessor
factory maps, postprocessor output capabilities, compositor DMA-BUF feedback
summaries including tranche targets/flags/format counts, and DMA-BUF format
selection decisions:

```sh
RUST_LOG=waykvmviewer=debug waykvmviewer --gpu /dev/dri/renderD129 --pipeline hardware,software
```

Use `RUST_LOG=waykvmviewer=trace` for the complete compositor format/modifier
lists, full VA postprocessor format lists, and full generated recipe inputs.

## Startup discovery

The first discovery attempt runs before the viewer window is shown. If it
resolves a valid selection, startup proceeds immediately with no discovery
panel. Invalid CLI arguments still exit before discovery.

If discovery cannot start the viewer, the viewer window opens with an
information-only device-discovery panel. Discovery retries every second while
the panel is visible. Once required roles become available, an unchanged result
must remain stable for two seconds before startup proceeds. Optional
`auto-or-none` roles may remain `SKIP`. Discovery only enumerates and matches
devices; it does not open devices or start playback or audio playback.

`--no-wait` disables the discovery wait panel. If the first discovery attempt
cannot start the viewer, the normal CLI error is printed and the process exits
immediately. It does not change runtime Information behavior.

## Menu key

`-k` / `--menu-key` overrides the `ScrollLock` prefix key. The default is
`ScrollLock`. `--menu-key list` and `--menu-key help` print the supported key
names and exit; `Escape` is not accepted. Single-character physical key names
(`A`–`Z`, `0`–`9`) are not listed because a single-character value is always a
logical layout character, not a physical key name.

A named key is used as-is. A single-character value is a logical character and
is resolved through the session app layout (see below), so `--menu-key z` uses
the key that types `z` in that layout. Use a named key such as `RAlt` or
`ScrollLock` when a physical key is wanted. A character that requires Shift or
AltGr in the selected layout cannot be a single-key prefix; startup reports a
configuration error instead. The intended workflow is to press a key, read its
OSD label, and pass that base-level label to `--menu-key`.

When the key is overridden, for example to `F10`:

- `ScrollLock` becomes an ordinary key forwarded to the target.
- Tapping the key toggles absolute/relative mouse mode.
- Holding the key opens the Controls menu (`F10 + F`, `F10 + I`, etc.).
- `F10 + Escape` arms passthrough for the next key or chord, including `F10`
  itself.
- The key or `Escape` cancels an active clipboard paste.
- Prompts and OSD text refer to the prefix as the Menu key, regardless of its
  configured name or character.

## OCR languages

`--ocr-languages` selects Tesseract language data for Capture → Save area
screenshot → `Copy text (OCR)`. It accepts `auto` (default),
`LANG[+LANG...]` (for example `eng+ukr`), or `list`/`help`.

- `list` and `help` produce the same catalog in up to three sections:
  `Wayland layouts:` (including unavailable entries marked `unavailable`),
  `Tesseract languages:` (mapped languages installed in Tesseract but not in
  layouts), and `Other installed Tesseract languages:` (unmapped installed
  languages). Empty sections are omitted, as are mapping-table entries that are
  neither in a layout nor installed. The first column contains the accepted
  language codes. A blank line separates the catalog from the hint linking to
  [docs/OCR.md](OCR.md).
- Non-language models such as `osd` and `equ` are excluded from the catalog.
- `auto` (the default) initially selects no languages; choices are made in the
  OCR dialog and remembered for the current session. Configured Wayland XKB
  layouts still determine catalog filtering and ordering.
- Ordering is shared by `list`/`help` and the UI checklist: languages matching
  Wayland layouts first in Wayland order, then remaining languages in
  `tesseract --list-langs` order.
- Explicit mapped codes are accepted even when their data is unavailable and
  preselect available entries; unavailable languages are excluded from
  recognition and reported clearly if no available language remains. Installed
  non-mapped Tesseract codes are also accepted; unknown codes fail CLI validation
  with a hint to run the list.
- Tesseract and language packs are host or Flatpak-bundled dependencies; see
  [docs/OCR.md](OCR.md) for installation and Flatpak limitations.

## App layout

`--app-layout` selects the local layout used for menu-shortcut matching, OSD key
labels, and character-form `--menu-key`. It never changes forwarded input:
TARGET still receives physical keys and owns its own layout.

- `auto` (default) prefers a configured plain US/QWERTY layout, then the first
  configured layout that can map every required shortcut label, then built-in
  US/QWERTY with a warning.
- An explicit layout uses an exact configured XKB group name, not a number.
  `--app-layout list` prints the names; `--app-layout help` prints the syntax.
  If the named layout is missing or cannot map every label, startup warns and
  falls back to built-in US/QWERTY.
- Wayland supplies only the compiled XKB keymap and its per-group names. It has
  no stable layout-ID field, and the serialized keymap's KcCGST section name is
  compositor-specific, so group names are the portable selector.
- The app layout is fixed once per session after the Wayland keymap arrives.
  Active layout-group changes are ignored.
- Menu labels stay logical (`F`, `I`, `1`, ...). Shortcuts resolve through the
  selected layout, so AZERTY `A` is the physical `Q` key and QWERTZ `Z` is the
  physical `Y` key. The OSD shows the layout's base-level label for held keys.
- Character-form `--menu-key` values are included in the required labels. A
  single-character value that resolves only with modifiers is rejected as a
  prefix after layout selection.

## Examples

```sh
# List supported hardware
waykvmviewer --list

# Select the KVM-Go capture and pair metadata by USB identity
waykvmviewer --capture 0x345f:0x2132 --metadata capture

# Use a genuine CH9329 serial adapter
waykvmviewer --hid /dev/ttyUSB0 --hid-protocol ch9329 --hid-baudrate 9600

# Select an Extron scaler explicitly
waykvmviewer --scaler /dev/ttyACM2 --scaler-protocol extron-sis

# Select a PipeWire audio source
waykvmviewer --audio node:alsa_input.usb-MACROSILICON_USB_Video-02.analog-stereo

# Force a capture-mode preference
waykvmviewer --capture-mode "NV12:1920x1080@60,YUYV:1920x1080@30,auto"

# Prefer hardware playback and exclude offload
waykvmviewer --pipeline hardware,software

# List GPUs and VA-API capabilities
waykvmviewer --gpu list

# Select one GPU strictly by render node
waykvmviewer --gpu /dev/dri/renderD129

# Use F10 instead of ScrollLock as the menu key
waykvmviewer --menu-key F10

# Keep German shortcut matching/OSD labels explicit
waykvmviewer --app-layout German

# Use the layout's base-level z key as the prefix
waykvmviewer --menu-key z
```
