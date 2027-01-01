# waykvmviewer

Linux/Wayland USB KVM viewer: HDMI capture, audio, and serial keyboard/mouse
control. It forwards keyboard and mouse input over the device's serial HID
interface and can play the target's USB audio.

Supported hardware includes [DIY setups](#diy) built from an HDMI-to-USB capture
dongle (MS2109, MS2109S, MS2130, or MS2130S) and a CH9329-based HID controller,
as well as [commercial ready-to-use hardware](#ready-to-use). An
[Extron DSC 301 HD scaler](#scalers) can also be used.

The application is written in Rust and uses native Wayland windowing, GStreamer
for video, and PipeWire for audio.

<p align="center">
  <a href="docs/images/screenshot_main.png"><img src="docs/images/screenshot_main.png" width="48%" alt="Viewer with the Controls menu open"></a>
  <a href="docs/images/screenshot_scaler.png"><img src="docs/images/screenshot_scaler.png" width="48%" alt="Viewer with the Scale menu and Extron DSC 301 HD details"></a>
</p>

## Contents

- [Status](#status)
- [Hardware](#hardware)
- [Quick start](#quick-start)
  - [Flatpak](#flatpak)
  - [Prerequisites (source builds)](#prerequisites-source-builds)
  - [Ubuntu / Debian](#ubuntu--debian)
  - [Fedora](#fedora)
  - [Device permissions](#device-permissions)
  - [Build and run](#build-and-run)
  - [Discover devices](#discover-devices)
  - [Examples](#examples)
- [Hardware details](#hardware-details)
  - [DIY](#diy)
    - [USB HDMI capture dongle](#usb-hdmi-capture-dongle)
    - [CH9329-based HID](#ch9329-based-hid)
  - [Ready to use](#ready-to-use)
  - [VGA capture](#vga-capture)
  - [Scalers](#scalers)
    - [Extron DSC 301 HD](#extron-dsc-301-hd)
- [Documentation](#documentation)
- [Acknowledgements](#acknowledgements)
- [License](#license)
- [AI usage](#ai-usage)

## Status

waykvmviewer is already usable as a USB KVM. The current implementation provides:

- Device discovery and explicit selection of capture, metadata, HID, scaler, and
  audio endpoints ([CLI](docs/CLI.md)).
- Video capture through V4L2 and a Wayland viewer window, with source-resolution
  metadata and aspect handling.
- PNG screenshots and rectangular region screenshots across NV12, YUYV/YUY2, and MJPEG capture paths.
- Keyboard and mouse forwarding in absolute and relative modes, clipboard paste,
  and local OSD controls ([UI](docs/UI.md)).
- Fullscreen mode fills the display; menus and status are overlays, not reserved
  space.
- Relative mode grabs keyboard and mouse together and forwards all input,
  including Ctrl+Alt+Del where the compositor supports shortcut inhibition.
- USB audio capture and playback through PipeWire and GStreamer
  ([Audio](docs/AUDIO.md)).
- Extron DSC 301 HD scaler observation and control ([Scalers](docs/SCALERS.md)).
- Connection and playback recovery while the viewer stays responsive.

Deferred work is tracked in the [roadmap](docs/ROADMAP.md).

## Hardware

The viewer works with either a [DIY](#diy) combination of a
[USB HDMI capture dongle](#usb-hdmi-capture-dongle) and a
[CH9329-based HID controller](#ch9329-based-hid), or a
[ready-to-use USB KVM device](#ready-to-use).
Audio normally travels from the target's HDMI output to the capture dongle,
which exposes it as a USB audio interface. For custom setups, you can explicitly
select another audio capture source available through PipeWire
([Audio](docs/AUDIO.md)).

## Quick start

Download a prebuilt [Flatpak bundle](#flatpak), or [build from source](#prerequisites-source-builds).

### Flatpak

Prebuilt bundles are available for **x86_64 Linux with Wayland and PipeWire**.
The application is not published on Flathub; builds are distributed through
[GitHub Actions](https://github.com/dionorgua/waykvmviewer/actions/workflows/flatpak.yml?query=branch%3Amain).

1. Install Flatpak using your distribution's package manager.
2. Open the latest successful [**Flatpak** run on `main`](https://github.com/dionorgua/waykvmviewer/actions/workflows/flatpak.yml?query=branch%3Amain). Under **Artifacts**,
   download `waykvmviewer-x86_64-<version>.<build>.flatpak`. GitHub requires
   signing in to download artifacts; these builds expire after seven days.
3. Extract the downloaded ZIP, open a terminal in the extracted directory, and run:

```sh
flatpak install --user --or-update ./waykvmviewer-x86_64-*.flatpak
flatpak run io.github.dionorgua.waykvmviewer
```

Flatpak obtains the required runtime from Flathub. To update the application,
download a newer bundle and repeat the install command.

Host [device permissions](#device-permissions) still apply. For the discovery
commands and examples below, replace `waykvmviewer` with
`flatpak run io.github.dionorgua.waykvmviewer`.

Pass [CLI options](docs/CLI.md) directly after the application ID, without an
extra `--` separator. For example:

```sh
flatpak run io.github.dionorgua.waykvmviewer --list
flatpak run io.github.dionorgua.waykvmviewer --hid-baudrate 115200
```

### Prerequisites (source builds)

- Linux with a Wayland compositor.
- Rust 1.92 or newer with edition 2024 support.
- GStreamer 1.28 or newer, PipeWire, Wayland, and their development headers.
  GStreamer 1.26 may still run, but with degraded behavior: `waylandsink` lacks
  `force-aspect-ratio`, so intended aspect-ratio correction is disabled. PipeWire
  GStreamer plugins older than 1.6 also lack `pipewiresrc::on-disconnect`, so
  disconnect handling falls back to source-presence and buffer-timeout recovery.
  The application logs warnings when these features are unavailable.

### Ubuntu / Debian

**(K)Ubuntu 26.04 or newer is supported.**

Install Rust if it is not already present:

```sh
sudo apt install rustc cargo
```

Install the build dependencies:

```sh
sudo apt install build-essential pkg-config clang libclang-dev \
  libglib2.0-dev libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
  libpipewire-0.3-dev libwayland-dev libxkbcommon-dev libudev-dev
```

Install the GStreamer runtime plugins:

```sh
sudo apt install gstreamer1.0-plugins-base gstreamer1.0-plugins-good \
  gstreamer1.0-plugins-bad gstreamer1.0-libav gstreamer1.0-pipewire \
  gstreamer1.0-gl gstreamer1.0-tools
```

If your distribution's packaged Rust is older than 1.92, install it with
[rustup](https://rustup.rs/) instead.

### Fedora

**Fedora 45 or newer is supported.**

Install Rust if it is not already present:

```sh
sudo dnf install rust cargo
```

Install the build dependencies:

```sh
sudo dnf install gcc gcc-c++ make pkgconf-pkg-config clang clang-devel \
  glib2-devel gstreamer1-devel gstreamer1-plugins-base-devel \
  pipewire-devel wayland-devel libxkbcommon-devel systemd-devel
```

Install the GStreamer runtime plugins:

```sh
sudo dnf install gstreamer1-plugins-base gstreamer1-plugins-good \
  gstreamer1-plugins-bad-free pipewire-gstreamer
```

The software MJPEG path uses `jpegdec` from `gstreamer1-plugins-good`.
`gstreamer1-libav` (`avdec_mjpeg`) is optional for decoder comparisons or a
future fallback and may come from RPM Fusion.

### Device permissions

See [Device permissions](docs/PERMISSIONS.md) for checking access to your device
nodes, installing the provided udev rules, and distribution-specific group or
ACL setup, then reconnect the devices.

### Build and run

**With no options, the viewer detects supported devices automatically.**

```sh
cargo build --release
./target/release/waykvmviewer
```

To install the binary into `~/.cargo/bin`:

```sh
cargo install --path .
```

The release binary is at `./target/release/waykvmviewer`. `cargo install --path .`
installs it as `~/.cargo/bin/waykvmviewer`. The commands below assume
`waykvmviewer` is in `PATH`; if you are using the build output directly, prefix
them with `./target/release/`.

### Discover devices

```sh
waykvmviewer --list
```

Pass `--all` to include unsupported devices.

### Examples

```sh
# Select a capture device and pair its metadata by USB identity
waykvmviewer --capture 0x345f:0x2132 --metadata capture

# Use a genuine CH9329 serial adapter
waykvmviewer --hid /dev/ttyUSB0 --hid-protocol ch9329 --hid-baudrate 9600

# Select an Extron scaler explicitly
waykvmviewer --scaler /dev/ttyACM2 --scaler-protocol extron-sis

# Select a PipeWire audio source (list names with --audio list)
waykvmviewer --audio node:<source-name>
```

The full option reference — selector syntax, capture-mode rules, and more
examples — is in [CLI.md](docs/CLI.md).

## Hardware details

### DIY

A DIY setup needs two independent USB devices: an HDMI capture dongle for video
and a CH9329-based controller for keyboard and mouse.

![DIY video and HID connections](docs/images/diy.png)
*DIY setup: a USB HDMI capture dongle for video and a USB-to-serial adapter
with a CH9329 board for HID.*

#### USB HDMI capture dongle

Dongles built on these chips are matched by USB ID. The listed modes may depend
on the dongle's firmware version.

| Chip | USB ID | USB 3.0 | USB 2.0 | Notes |
| --- | --- | --- | --- | --- |
| MS2130S | `345f:2132` | `NV12:1920x1080@60`<br>`YUYV:1920x1080@60`<br>`MJPEG:3840x2160@60` | `MJPEG:1920x1080@60` | |
| MS2130 | `345f:2130` | `YUYV:1920x1080@60` | `MJPEG:1920x1080@50` | Different firmware may expose MJPEG over USB 3.0 |
| MS2109S | `345f:2109` | — | `MJPEG:1920x1080@60`<br>`YUYV:1920x1080@10` | USB 2 only |
| MS2109 | `534d:2109` | — | `MJPEG:1920x1080@60`<br>`YUYV:1920x1080@5` | USB 2 only; [may have audio bug](docs/AUDIO.md#ms2109-stereo-quirks) |

The same chips are sold under many brands.

![MS2130S (Openterface KVM-GO), MS2130, MS2109S, and MS2109 capture dongles](docs/images/dongles.png)
*Capture dongles, best first. Openterface KVM-GO is shown as the MS2130S example.*

#### CH9329-based HID

A CH9329 presents a USB keyboard and mouse to the target. Two forms are
available.

**Ready-to-use cable.** A pre-assembled CH9329 cable carries USB-A on both ends,
with the controller built into the cable. Search for "CH9329 cable" on AliExpress
or similar marketplaces, and confirm the listing names CH9329.

> A plain USB-A-to-USB-A cable is not the same thing and must not be used.

**DIY module.** A CH9329 breakout board connected to a USB-to-serial adapter
(CH340 or similar) works as well. The viewer recognizes the CH340 `1a86:7523`
and `1a86:55d3` serial bridges.

### Ready to use

| Name | Capture modes | Notes |
| --- | --- | --- |
| [Openterface KVM-GO](https://openterface.com/kvmgo/)<br><img src="docs/images/openterface_kvmgo.png" width="160" alt="Openterface KVM-GO HDMI"> | **USB 3.0**<br>`NV12:1920x1080@60`<br>`YUYV:1920x1080@60`<br>`MJPEG:3840x2160@60`<br>**USB 2.0**<br>`NV12:1280x720@30`<br>`YUYV:1280x720@25`<br>`MJPEG:1920x1080@60` | Only HDMI variant has been tested.<br><br>+ Small enough for everyday carry<br>+ USB 3.0, MS2130S<br>+ HDMI male (no HDMI cable needed)<br>+ Built-in microSD card reader (USB 2.0 speeds; switchable between host and target)<br>+ Open hardware<br>+ CH32V20x with open, mostly CH9329-compatible firmware (allows software fixes to emulated HID behavior)<br><br>- Card reader powered from target slot (disconnects from host if target is turned off)<br>- Sometimes connects as USB 2.0 to Host if target is plugged first<br>- Price |
| [DezKVM-Go](https://kvm.aroz.org/)<br><img src="docs/images/dezkvm-go.png" width="160" alt="DezKVM-Go"> | **USB 2.0 only**<br>`MJPEG:1920x1080@60`<br>`YUYV:1920x1080@10` | MS2109S + CH9329 + CH340C — nicely packaged DIY.<br>CH9329 is preconfigured to 115200 baud; requires `--hid-baudrate 115200`.<br><br>+ Cheapest device listed<br>+ Very DIY friendly (3D-printed case, reuses a standard commercial MS2109S dongle inside; no microsoldering required)<br>+ Small and slim (a bit smaller than a credit card)<br>+ Open hardware<br><br>- MS2109S: MJPEG needed for smooth 1080p capture; YUYV limited to 10 fps at 1080p |

See [Hardware](docs/HARDWARE.md) for the full USB topology, identification
strings, and CH9329 loopback details, and [Firmware bugs](docs/FIRMWARE_BUGS.md)
for known KVM-GO firmware limitations.

Other similar ready-to-use USB KVM devices may also work. If you have a device
that works, please open a pull request.

*This project is not affiliated with any hardware vendor.*

### VGA capture

The capture dongles listed above have HDMI inputs, so a VGA source needs a
VGA-to-HDMI converter. A [scaler](#scalers) is a more robust way to capture VGA
if size does not matter.

**Direction matters:** many cheap adapters are HDMI-to-VGA (HDMI in, VGA out) for
connecting a modern source to a VGA monitor. Those cannot be used for capture;
the adapter must accept VGA and output HDMI.

VGA-to-HDMI converters vary widely. Most do not work with BIOS/UEFI screens or
retro machines, and some lack an EDID chip, which can leave the source without a
detected display or at an incorrect resolution. More expensive converters are
not always better.

**All dongles listed below work in BIOS.**

| Name | Resolution | EDID | Audio | Power | Notes |
| --- | --- | --- | --- | --- | --- |
| [Lindy 38284](https://www.lindy.eu/Audio-Video/VGA-Audio-to-HDMI-Converter-1)<br><img src="docs/images/vga_lindy.png" width="160" alt="Lindy 38284"> | 1920x1080 | Yes | Yes (built-in cable) | USB-A (built-in cable) | + Works in BIOS<br>- Bulky (non-detachable cables) |
| Noname<br><img src="docs/images/vga_noname.png" width="160" alt="Unbranded VGA-to-HDMI converter"> | — | No* | Yes (3.5 mm jack) | Micro USB connector | + Works in BIOS<br>- Unbranded; many custom-brand variants may work differently<br>- Poor picture quality in BIOS, but acceptable<br>* Some units have an EDID chip; others do not. |

### Scalers

Any scaler with an HDMI output should work between the target and the capture
device; the viewer captures its HDMI output like any other HDMI source and does
not need to communicate with it. The Scale controls can override the assumed
aspect ratio so absolute mouse mapping stays aligned with the displayed target
area.

With a generic (unsupported) scaler, the viewer only sees the scaler's HDMI
output. It may therefore not report a lost target signal, because the scaler may
generate its own "no signal" banner. The resolution it shows may also be the
scaler's output rather than the target's.

#### Extron DSC 301 HD

<img src="docs/images/scaler_dsc301hd.png" width="900" alt="Extron DSC 301 HD front and rear panels">

The Extron DSC 301 HD (`1ce2:0002`) is supported over its `extron-sis` serial
control protocol. That means the viewer can communicate with the scaler, not just
capture its output: it can read the selected input, signal presence, timing, and
geometry, and use that mapping for presentation and absolute mouse positioning.
The DSC 301 HD is discontinued, but used units are available on eBay.

**Specs**

- 1080p at 60 Hz
- Three inputs: HDMI, VGA, and composite, with automatic switching
- 3.5 mm audio embedding
- Custom EDID and EDID cloning
- Aspect ratio control
- Configurable via PC software

**Pros**

- Much better VGA-to-HDMI conversion quality

**Cons**

- Vendor-locked: no public tools or firmware

**Control connection**

The scaler can be connected over the mini-USB `CONFIG` port on the front panel,
but that connection sometimes gets stuck; unplugging and replugging the cable is
the only way to recover it.

Alternatively, use the RS-232 port on the back. This is real RS-232, not TTL, so
a plain USB-to-TTL serial adapter will not work; use a USB-to-RS232 adapter.

<img src="docs/images/scaler_dsc301hd_cable.png" width="320" alt="USB-to-RS232/485 adapter">

See [Scalers](docs/SCALERS.md) for the control model and [UI](docs/UI.md) for the
Scale controls.

## Documentation

| Document | Contents |
| --- | --- |
| [CLI](docs/CLI.md) | Options, device selectors, capture modes |
| [UI](docs/UI.md) | Controls, menus, OSD |
| [Design](docs/DESIGN.md) | Application behavior and architecture |
| [Permissions](docs/PERMISSIONS.md) | Device access checks, udev rules, and distro-specific setup |
| [OCR](docs/OCR.md) | Tesseract dependencies and OCR language packs |
| [Hardware](docs/HARDWARE.md) | USB topology and device identities |
| [HID](docs/HID.md) | Target HID serial protocol |
| [Audio](docs/AUDIO.md) | Audio selection, playback, pipeline |
| [Scalers](docs/SCALERS.md) | Extron DSC 301 HD support |
| [MS2109](docs/MS2109.md), [MS2109S](docs/MS2109S.md), [MS2130](docs/MS2130.md), [MS2130S](docs/MS2130S.md) | Capture metadata protocols |
| [Firmware bugs](docs/FIRMWARE_BUGS.md) | Known target firmware limitations |
| [Roadmap](docs/ROADMAP.md) | Deferred work |
| [Dependency cleanup](docs/DEPENDENCY_CLEANUP.md) | Compatibility code to remove after dependency upgrades |
| [Contributing](CONTRIBUTING.md) | Build, checks, pull requests |

## Acknowledgements

Protocol behavior and hardware documentation were studied using these upstream
projects. The UI is inspired by Looking Glass. No code was copied; this
implementation is original.

- [Openterface_QT](https://github.com/TechxArtisanStudio/Openterface_QT/tree/0.5.32) — MS2109/MS2109S/MS2130S capture metadata and HID references
- [Openterface_KM](https://github.com/TechxArtisanStudio/Openterface_KM/tree/v0.0.5) — HID protocol and KVM-GO firmware behavior
- [Openterface_MacOS](https://github.com/TechxArtisanStudio/Openterface_MacOS/tree/1ea76e27e16a515e5a00247e7600d9f2790b894d) — MS2109 register access
- [ms2109_stereo_patch](https://github.com/A-Dunstan/ms2109_stereo_patch) — MS2109 register and audio notes
- [macrosilicon_firmware](https://github.com/kraln/macrosilicon_firmware) — MS2109S register behavior
- [ms213x-status](https://github.com/gerryd/ms213x-status) — MS2130 register notes
- [Looking Glass](https://github.com/gnif/LookingGlass) — UI inspiration

## License

Licensed under either of

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT License ([LICENSE-MIT](LICENSE-MIT))

at your option.

## AI usage

AI coding tools were used during development, including code and documentation.
All changes are reviewed and tested; AI-generated output is not accepted without
verification.
