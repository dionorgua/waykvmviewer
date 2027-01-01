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
      --gpu <GPU>                 Hardware selector, or 'list'/'help' [default: auto]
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

## Device listing

Use `waykvmviewer --list` (`-l`) to list supported devices and their selectors.
Add `--all` (`-a`) to include unsupported devices and all audio sources.
Device-selection options are ignored when listing.

The capture, metadata, HID, and scaler sections show a USB `VID:PID` selector,
a `/dev/...` path, and a device name when available. The audio section normally
shows sources paired with listed capture devices.

`--capture list` and `--metadata list` show the full inventory, like
`--list --all`. Use `--audio list` to see audio sources and `node:NAME` selectors,
including built-in, non-USB, monitor, and virtual sources.

## Device selector syntax

`--capture`, `--metadata`, `--hid`, and `--scaler` share these selectors:

| Selector | Meaning |
| --- | --- |
| `auto` | Require exactly one supported device for the role. |
| `auto-or-none` | Select one supported device if present; disable the role for this session if none is found. Multiple matches are ambiguous. |
| `none` | Disable the role for this session. |
| `VID:PID` | Select exactly one matching endpoint for the role. Hexadecimal, case-insensitive; optional `0x` prefixes are accepted. |
| `/dev/...` | Select a device by path. Symlinks resolve to their current target. Reconnect uses that path. |
| `follow:/dev/...` | Start from a path, then reconnect by USB vendor/product ID even if the device path changes. Requires a USB device and a unique VID:PID match. |
| `list` / `help` | Show available devices or selector help and exit. |

`--follow` applies the `follow:` behavior to all `/dev/...` selectors for these
four roles. It does not affect audio.

Automatic and USB-ID selections reconnect to the same VID:PID, not an individual
unit. If multiple endpoints match, the viewer waits for a unique match.
Selections, protocols, and baud rates stay fixed for the session. An optional
role that starts absent stays disabled even if plugged in later; restart to
select it or a different device type.

Non-USB serial paths such as `/dev/ttyS0` require a HID or scaler protocol
override and are never selected automatically. A device reached through a path
must remain compatible with the selected protocol, even if replaced.

Audio has its own selectors, described below. Use an option's `list` or `help`
value where documented to see available choices and exit.

## Capture and metadata

`--capture` defaults to `auto`. It also accepts `auto-or-none`, `none`, or an
explicit device selector.

`--metadata` defaults to `capture`, which pairs metadata with the selected
capture device by USB ID and requires exactly one supported metadata endpoint.
It also accepts `auto`, `auto-or-none`, `none`, or an explicit device selector.

Disabling or omitting capture also disables capture-paired metadata. Independently
selected metadata can still be used. With metadata disabled, video and HID
continue using unavailable or last-known source timing and geometry.

`--metadata-protocol` accepts `auto` (default), `ms2109`, `ms2109s`, `ms2130`,
`ms2130s`, or `list`/`help`. An override allows an explicitly selected rebranded
or reflashed device; it does not guarantee compatibility or resolve multiple
matches.

```sh
waykvmviewer --capture 0x345f:0x2132 --metadata capture
```

## HID and scaler

`--hid` defaults to `auto`; `--scaler` defaults to `auto-or-none`. Both accept
all shared device selectors. With HID disabled, local menus and shortcuts still
work and the local cursor remains visible; keyboard and mouse forwarding stops.

Explicit serial selections must be supported devices unless a protocol is
specified. A protocol override allows other serial ports, including non-USB
ports, but the device must speak that protocol.

| Option | Accepted values |
| --- | --- |
| `--hid-protocol` | `auto` (default), `kvm-go`, `ch9329`, `list`, `help` |
| `--scaler-protocol` | `auto` (default), `extron-sis`, `list`, `help` |
| `--hid-baudrate` | `auto` (default) or a positive integer |
| `--scaler-baudrate` | `auto` (default) or a positive integer |

An explicit baud rate takes precedence. Otherwise, the forced protocol or
automatically detected device determines the rate: KVM-Go uses `115200`, CH9329
and Extron SIS use `9600`. Protocol and baud options have no effect when the
corresponding role is disabled.

```sh
waykvmviewer --hid /dev/ttyUSB0 --hid-protocol ch9329 --hid-baudrate 9600
waykvmviewer --scaler /dev/ttyACM2 --scaler-protocol extron-sis
```

## Audio

`--audio` accepts:

| Selector | Meaning |
| --- | --- |
| `auto` (default) | Require exactly one audio source belonging to the selected capture device's USB device. No default-source fallback. |
| `auto-or-none` | Use the same pairing, but disable audio if no source is found or audio discovery is unavailable. Multiple matches are an error. |
| `none` | Disable audio for the session. |
| `node:NAME` | Use an exact PipeWire/Pulse source name. It must exist at startup; reconnect uses the same name. |
| `VID:PID` | Require exactly one matching USB audio source. Monitor and virtual sources are excluded. |
| `list` / `help` | List sources and selectors / print selector help, then exit. |

Audio does not accept `/dev/...` or `follow:` selectors. Non-USB sources require
`node:NAME`. Automatic and USB-ID selections reconnect by vendor/product ID;
a renamed explicitly selected node stays unavailable.

If capture is disabled or omitted, unspecified audio defaults to `none`.
Explicit `--audio auto` still requires a pairing and fails without one, including
when capture is non-USB. Missing or ambiguous explicit selections fail startup.

```sh
waykvmviewer --audio list
waykvmviewer --audio node:alsa_input.usb-MACROSILICON_USB_Video-02.analog-stereo
```

See [Audio](AUDIO.md) for audio controls and troubleshooting.

## Capture modes

`--capture-mode` defaults to `auto`. Use `--capture-mode list` or
`--capture-mode help` to query the selected capture device's supported modes
in preference order.

Supply a comma-separated list of rules in order of preference:

```text
FORMAT:WIDTHxHEIGHT@FPS
```

- `FORMAT`: `NV12`, `YUYV`, `MJPEG`, or `*`.
- `WIDTH` and `HEIGHT`: numbers or `*`. Append `+` for an inclusive minimum,
  such as `1200+x*` or `*x1080+`.
- `FPS`: an integer, a two-decimal rate such as `59.94`, or `*`. Append `+`
  for an inclusive minimum, such as `60+`.
- `auto`: alias for `*:*@*`; allow all remaining modes in their default order.

The first matching mode wins. Default ranking tries 1080p raw modes first,
then 1080p MJPEG, then other 1080p modes, then 720p, then remaining modes;
format preference is NV12, YUYV, MJPEG, with larger dimensions and rates preferred.
If no rule matches and `auto` is omitted, the viewer reports
“No matching capture mode” and keeps retrying.

```sh
waykvmviewer --capture-mode "NV12:1920x1080@60,YUYV:1920x1080@30,auto"
waykvmviewer --capture-mode "*:1920x1080@*,NV12:*@60,auto"
waykvmviewer --capture-mode "NV12:1200+x*@25+,auto"
```

## Playback pipeline

`--pipeline` sets the allowed playback paths and their order. The default is
`offload,hardware,software`.

| Path | Meaning |
| --- | --- |
| `offload` | Display captured frames directly through the Wayland compositor. |
| `hardware` | Use hardware-accelerated decoding and/or conversion. |
| `software` | Decode and/or convert in software. |

Paths are tried in the listed order whenever playback starts or restarts.
Omitted paths are excluded. Playback cannot start if none of the allowed paths
supports the capture mode. Empty entries, unknown names, and duplicates are
rejected. `--pipeline list` and `--pipeline help` print syntax and descriptions.

```sh
waykvmviewer --pipeline hardware,software
```

## Hardware selection (`--gpu`)

`--gpu` selects the accelerator for the `hardware` playback path, including
VA-API GPUs and V4L2 converters. The default, `auto`, tries compatible devices in
order. `--gpu list` shows devices and selectors; `--gpu help` shows selector syntax.

An explicit selector restricts hardware playback to that device. Startup fails
if it is unavailable. If it cannot handle the capture mode, the next configured
`--pipeline` path may run.

```sh
waykvmviewer --gpu list
waykvmviewer --gpu /dev/dri/renderD129
waykvmviewer --gpu /dev/video12
```

## Startup discovery

The viewer starts immediately when required devices are found. Otherwise, it
shows a discovery panel and retries every second. A valid selection must remain
stable for two seconds before startup proceeds. Optional `auto-or-none` roles
may remain absent. Device initialization or playback failures are reported in
the running viewer.

`--no-wait` exits with an error if the first discovery attempt cannot start the
viewer. Invalid CLI arguments always exit immediately.

## Menu key and app layout

`-k` / `--menu-key` sets the menu prefix key (default `ScrollLock`). Use
`--menu-key list` or `--menu-key help` for supported names. `Escape` is not
accepted.

A named key such as `F10`, `RAlt`, or `ScrollLock` selects that physical key.
A single character such as `z` selects the key that types it in the app layout;
characters requiring Shift or AltGr are rejected. Single letters and digits
are always interpreted as characters, not physical key names.

The selected key replaces Scroll Lock for local controls: tap to toggle mouse
mode, hold to open the Controls menu, or press it with Escape to pass the next
key or chord to the target. See [UI controls](UI.md) for the full shortcut map.

`--app-layout` selects the layout for local shortcuts, key labels, and
character-form menu keys. It does not change forwarded input or the target's
keyboard layout.

- `auto` (default) prefers configured plain US/QWERTY, then the first configured
  layout supporting all shortcut labels, then built-in US/QWERTY with a warning.
- An explicit value must be an exact configured layout name from
  `--app-layout list`. A missing or unsuitable layout produces a warning and
  falls back to built-in US/QWERTY. `--app-layout help` prints the syntax.
- The chosen layout stays fixed for the session, even if the host's active
  layout changes. Shortcut labels remain logical: on AZERTY, `A` uses the
  physical QWERTY `Q` key.

```sh
waykvmviewer --menu-key F10
waykvmviewer --app-layout German
waykvmviewer --menu-key z
```

## Screenshots

`--screenshot-dir <DIR>` sets the directory for full and area screenshots.
The default is the current directory; the directory is created when needed.
Files are named `waykvmviewer_YYYYMMDD_HHMMSS.png` in UTC, with a numeric suffix
to avoid overwriting existing files.

See [UI controls](UI.md) for capture actions, area selection, and how Scale
settings affect saved images.

## OCR languages

`--ocr-languages` selects the initial languages for Copy text (OCR):

- `auto` (default): start with no languages selected; choose them in the OCR
  dialog. Choices are remembered for the session.
- `LANG[+LANG...]`: preselect languages using Tesseract codes, such as `eng+ukr`.
  Unavailable languages are excluded from recognition; OCR reports an error if
  no selected language is available. Unknown codes are rejected.
- `list` / `help`: show accepted codes and language availability, with languages
  matching configured Wayland layouts first.

See [OCR language packs](OCR.md) for installation, language selection, and
Flatpak limitations.

## Playback diagnostics

For more detailed playback logs, run:

```sh
RUST_LOG=waykvmviewer=debug waykvmviewer
```

Use `RUST_LOG=waykvmviewer=trace` for the most detailed output.
