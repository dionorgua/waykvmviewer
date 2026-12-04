# KVM-Go hardware

This reference describes the KVM-Go hardware: USB identities, topology, power, and
identification. **HOST** is the computer using the KVM-Go to view and control
another computer. **TARGET** is the computer being controlled. The HOST and TARGET
USB connections serve different roles. Chip names follow the USB identities;
descriptors do not establish exact silicon revisions.

## Components and USB identities

| Component                   | USB VID:PID | Function                                                            |
| --------------------------- | ----------- | ------------------------------------------------------------------- |
| Terminus USB 2 hub          | `1a40:0101` | Four downstream ports connecting internal USB 2 devices             |
| WCH controller, HOST side   | `1a86:fe0c` | CDC serial interface for keyboard/mouse commands and device control |
| MS2130S capture device      | `345f:2132` | HDMI video capture, USB audio capture, and capture-control HID      |
| Genesys microSD reader      | `05e3:0751` | Card reader that can appear on the HOST or TARGET side              |
| WCH controller, TARGET side | `1a86:fe00` | USB HID keyboard and mouse functions presented to TARGET            |

Video, audio, and capture-control HID are interfaces of one composite capture
device: 0/1 video, 2/3 audio, and 4 capture-control HID. The capture-control HID
is separate from the controller that generates keyboard and mouse input for
TARGET. Audio behavior is documented in [AUDIO.md](AUDIO.md). The metadata access
protocol is recorded in [MS2130S.md](MS2130S.md); the generic MS2130 dongle has
its own profile in [MS2130.md](MS2130.md).

Multiple USB tree entries with the same bus/device number can represent different
interfaces of one composite device rather than separate physical devices.

## HOST USB topology and speeds

On a USB 2 HOST connection, the capture, controller, and host-routed card reader
share the internal hub's 480 Mbit/s upstream connection:

```text
HOST USB 2 (480 Mbit/s)
└─ Terminus hub
   ├─ Port 1: microSD reader (480 Mbit/s, when routed to HOST)
   ├─ Port 2: WCH serial controller (12 Mbit/s)
   └─ Port 4: MS2130S capture (480 Mbit/s)
```

On a USB 3 HOST connection, the capture enumerates directly on the SuperSpeed
connection at 5 Gbit/s. The hub and serial controller remain on USB 2:

```text
HOST USB connection
├─ SuperSpeed: MS2130S capture (5 Gbit/s)
└─ USB 2: Terminus hub (480 Mbit/s)
   ├─ Port 1: microSD reader (480 Mbit/s, when routed to HOST)
   └─ Port 2: WCH serial controller (12 Mbit/s)
```

No internal USB 3 hub appears in the topology. The controller's 12 Mbit/s
connection is normal in both configurations and does not indicate the capture
connection's speed. USB rates are link rates, not usable video bandwidth or
achieved frame rate.

## TARGET USB topology and input capabilities

The TARGET connection contains a Terminus hub with the HID controller on port 1
and the card reader on port 2 when routed to TARGET:

```text
TARGET USB
└─ Terminus hub
   ├─ Port 1: WCH HID controller
   └─ Port 2: microSD reader (when routed to TARGET)
```

The input functions include a keyboard, a relative mouse, and an absolute mouse.
Both absolute position axes advertise the range 0..32767. System and
consumer-control event nodes are also present. The number of Linux input nodes is
not a count of physical devices and need not match the number of USB interfaces.

## microSD routing

The card reader can appear under the HOST hub or the TARGET hub, depending on
routing. Its absence on one side does not establish that the KVM-Go is absent.

## Power

The unit can power up from either HOST or TARGET USB. TARGET alone can power the
unit and enumerate its HID functions while HOST is disconnected. Both USB
connections can supply power while attached.

Disconnecting only one USB cable therefore does not necessarily power-cycle the
unit.

## Separate CH9329 loopback hardware

A separate genuine CH9329 module and USB-to-serial adapter use these identities,
with both USB connections on the same PC:

| Role | USB VID:PID | Reported product |
| ---- | ----------- | ---------------- |
| HOST USB-to-serial adapter | `1a86:55d3` | `USB Single Serial` |
| TARGET CH9329 module, initial operating mode | `1a86:e129` | `WCH UART TO KB-MS_V1.8` |
| TARGET CH9329 module, compatibility operating mode 2 | `1a86:e329` | `WCH UART TO KB-MS_V1.8` |

The adapter exposes a CDC ACM tty. The TARGET exposes keyboard, system-control,
consumer-control, mouse, and additional HID interfaces. The HOST adapter identity
alone does not prove that CH9329 is attached to its UART. These identities are
discovery candidates alongside KVM-Go; matching does not establish protocol
compatibility or readiness.

HOST discovery also accepts CH340 `1a86:7523` as a genuine CH9329 serial bridge.
The upstream
[Openterface_QT](https://github.com/TechxArtisanStudio/Openterface_QT/tree/0.5.32)
project uses this identity for its original-generation CH9329 products. As with
`1a86:55d3`, the bridge identity does not prove which device is attached to its
UART.

In operating mode 2, the module enumerates as `1a86:e329` with four HID interfaces:

| Interface | Interrupt IN endpoint | Function |
| --------- | --------------------- | -------- |
| 0 | `81` | Keyboard |
| 1 | `83` | System and consumer controls |
| 2 | `82` | Relative mouse |
| 3 | `84` | Absolute mouse, report ID `02` |

Relative and absolute mice enumerate as separate Linux input devices. Both declare
buttons and wheel; absolute axes advertise 0..4095. The previous `e129` layout
combined both mouse reports in one interface/input device and provided a separate
custom HID interface. Mode 2 retains keyboard enumeration and replaces that
combined/custom layout with separate mouse interfaces. The loopback matcher
accepts both TARGET identities; multiple physical TARGET candidates are ambiguous.

The separate CH9329 module is powered only from TARGET USB; the HOST serial
adapter does not supply power. With external OTG power and TARGET USB switched
off, a read-only serial probe returned GetInfo payload
`38 00 00 02 00 00 00 00`; sysfs showed no CH9329 TARGET device. This demonstrates
UART communication and a clear enumeration flag while the LED is off.

## Identification

A KVM-Go exposes several USB devices rather than one combined identity. The
capture's video, audio, and capture-control HID share a USB-device identity, but
the HOST controller is a separate device and can appear on another USB bus. HOST
and TARGET controllers also have different identities.

Identification strings:

| Device                                 | Product string       | VID:PID     | Reported USB serial |
| -------------------------------------- | -------------------- | ----------- | ------------------- |
| KVM-Go capture                         | `Openterface`        | `345f:2132` | `20210623`          |
| Separate generic MS2130 capture dongle | `USB3.0 UHD`         | `345f:2130` | `20210623`          |
| KVM-Go HOST controller                 | `USB Serial`         | `1a86:fe0c` | None                |
| Terminus hub                           | `USB2.0 HUB`         | `1a40:0101` | None                |
| KVM-Go TARGET controller               | `Openterface Target` | `1a86:fe00` | `20250721`          |

The HOST controller can also appear as `Openterface Host`. The capture serial
`20210623` appears on both the KVM-Go capture and the generic MS2130 dongle, so it
is not unique per unit. VID:PID identifies a device type, not an individual unit.

Linux paths such as `/dev/videoN`, `/dev/ttyACMN`, `/dev/hidrawN`, and
`/dev/input/eventN` can change after reconnect. USB bus/device numbers and port
paths describe the current connection rather than an intrinsic unit identity. A
generated `/dev/.../by-id` name is not proof of a unique hardware serial.
