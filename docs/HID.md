# KVM-Go target HID protocol

This document describes the KVM-Go target HID protocol over the CH9329 serial
interface. HOST is the computer running the viewer; TARGET is the computer being
controlled. The input scope is keyboard, absolute mouse, and relative mouse.
Consumer controls, media keys, stylus, firmware flashing, and SD switching are
separate features.

## Serial connection

KVM-Go HOST `1a86:fe0c` uses 115200 baud. Genuine CH9329 adapters `1a86:55d3` and
CH340 `1a86:7523` use 9600 baud, the chip's factory default. Both use raw 8 data
bits, no parity, one stop bit, and no flow control.

Communication requires read/write access; writing bytes alone does not establish
protocol acceptance. A tty read need not contain exactly one packet, so the host
parser must be incremental. Serial transmission completion is not target input
delivery.

## Framing and replies

```text
57 AB address command payload_length payload... checksum
```

Commands use address `00`. Total frame length is payload length + 6.
The checksum is the sum of every preceding byte modulo 256. The one-byte payload
length bounds a frame to 261 bytes.

Normal replies use `command | 0x80`; error replies use `command | 0xC0`. Input
success replies contain one status byte `00`. Error values include `E3`
(unsupported command) and `E5` (invalid parameter). Address, command, length,
checksum, and status all matter; a nonempty reply is not necessarily success.
There is no transaction sequence identifier.

GetInfo replies may be unsolicited; requested and unsolicited `81` frames are
indistinguishable. A host waiting for another command must skip validated `81`
frames without treating them as the requested reply.

## Input commands

All values in packet examples and command IDs are hexadecimal.

| Command             | Request payload                              | Normal reply              |
| ------------------- | -------------------------------------------- | ------------------------- |
| `01` GetInfo        | Empty                                        | `81`, eight payload bytes |
| `02` Keyboard       | Modifier, reserved, six ordinary usages      | `82`, one status byte     |
| `04` Absolute mouse | `02`, buttons, X low/high, Y low/high, wheel | `84`, one status byte     |
| `05` Relative mouse | `01`, buttons, dx, dy, wheel                 | `85`, one status byte     |

The absolute and relative payloads are seven and five bytes. The firmware
handlers ignore rather than validate their leading `02` and `01` byte.

### GetInfo

| Payload byte | Meaning |
| ------------ | ------- |
| 0 | Controller/board selector |
| 1 | Target enumeration observation from `USBFS_Connect` |
| 2 | Keyboard LEDs, low three bits |
| 3..7 | Fixed `06 00 00 00 00`; not a firmware version |

KVM-Go payload byte 0 is a board selector: 1 KVM-Go, 2 MiniKVM, 3 KeyMod. The
genuine CH9329 first byte is a chip-version byte per WCH's specification: `30`
V1.0, `31` V1.1; KVM-Go returns `01`. The `38` value is also accepted.

The LED bits are Num Lock, Caps Lock, and Scroll Lock; higher bits are ignored.
These are the firmware's last known values, not predictions from input keys or
proof of a live target connection. The target flag is set by SET_CONFIGURATION
and cleared by USB bus reset; it can remain set after TARGET unplug on the
affected firmware (KVM-GO-001). It is not independent proof of current cable
presence, an awake target, or input delivery.

### Keyboard

The eight-byte payload is a complete held-key state: eight modifier bits, one
reserved byte, and six ordinary usage slots. An all-zero report releases all keys.
Left and right modifiers are distinct; the conventional bit order is left Ctrl,
Shift, Alt, Meta, then right Ctrl, Shift, Alt, Meta.

The firmware folds modifier usages `E0`–`E7` found in ordinary slots into modifier
bits, but normal host encoding keeps modifiers in their dedicated byte. Unused
ordinary slots are zero; duplicated usages and rollover/error usages are not
ordinary keys. Six slots cannot represent arbitrary larger held-key combinations;
overflow selection is host policy. Identical keyboard reports are suppressed. The
handler does not implicitly release keys and updates its remembered report state
without a target-delivery acknowledgement.

### Absolute mouse

X and Y are little-endian. The firmware shifts each coordinate left by three
before reporting it to TARGET. Both target axes advertise 0..32767. Serial
coordinates 0..4095 fit that range: 4095 becomes 32760, while 4096 becomes 32768
and exceeds the descriptor maximum.

The mouse build provides three buttons and a signed wheel. The stylus build uses
tip/in-range semantics and omits ordinary wheel/right/middle behavior; absolute
axes alone do not establish the capability set. A normal absolute release keeps
the last valid position and clears buttons/wheel. The origin-neutral vector below
is an encoding example, not a requirement to move to the origin on release.

### Relative mouse

Movement and wheel are signed bytes; the descriptor range is -127..127. Wider
movement requires multiple reports. Neutral relative reports clear buttons and use
zero dx, dy, and wheel. Both mouse interfaces need neutralization when ending
forwarding or recovering a connection.

### Windows 98 absolute HID workaround

Windows 98's HID driver interprets each absolute axis as 0..65535 instead of the
descriptor's 0..32767. Normal serial coordinates 0..4095, shifted left three by
the firmware, reach only 0..32760, so the target sees the upper-left quarter of
the screen. Doubling the serial coordinate before that shift reaches 0..65520.
The viewer doubles only the wire coordinate, after the shared logical 0..4095
range has been validated; this is opt-in because it overflows the descriptor
maximum on a normally behaved target.

Windows 98's absolute parser also ignores the wheel, so absolute-mode scrolling is
routed through the relative interface, whose reports carry no position. Windows 98
latches the last nonzero relative wheel value and reapplies it to every following
report until a wheel=0 report arrives; the viewer therefore follows every relative
wheel with a clear wheel=0 report so later motion cannot scroll.

One opt-in toggle, "Win98 absolute HID fix" in the Relative Mouse panel (off by
default), enables all three behaviors: wire-coordinate doubling, absolute wheel
routed as relative, and the wheel=0 follow-up.

### Complete packet vectors

```text
GetInfo:                     57 AB 00 01 00 03
Keyboard neutral:            57 AB 00 02 08 00 00 00 00 00 00 00 00 0C
Keyboard A down:             57 AB 00 02 08 00 00 04 00 00 00 00 00 10
Relative neutral:            57 AB 00 05 05 01 00 00 00 00 0D
Absolute neutral at origin:  57 AB 00 04 07 02 00 00 00 00 00 00 0F
SD route query:              57 AB 00 17 05 00 00 00 00 03 21
Reboot, empty payload:       57 AB 00 31 00 33
```

## ACKs, queues, and delivery

An input handler queues its serial success reply without waiting for TARGET to
consume the HID event. Keyboard success can also mean an unchanged report was
suppressed. ACKs establish protocol handling, not target OS delivery.

The firmware has separate FIFOs for keyboard, relative mouse, absolute mouse,
media, and serial responses, with sizes 512, 64, 64, 16, and 28 and one ring slot
unused. A full-queue push discards the oldest entry. A report stays queued until
its USB upload succeeds.

Separate queues and endpoints do not establish a total order across keyboard and
mouse, or between the two mouse interfaces. The protocol exposes no
delivery sequence, queue depth, or target-completion ACK. One outstanding serial
command is a conservative host policy but does not prove the target queues cannot
overflow.

Reports with uncertain effects must not be replayed; retrying relative movement or
wheel can duplicate input. A partial outgoing frame cannot be interrupted by
inserting a neutral packet into its byte stream; finish the frame within its bound
or retire and recover the stream.

## Operating mode and reset

Genuine CH9329 mode 2 is keyboard plus mouse without custom HID; the V1.1 datasheet
and Qt UI recommend it for Linux/Android/macOS. Some V1.2/V1.3 manuals list only
mouse for mode 2. GetParameterConfig (`08`, 50-byte payload) and SetParameterConfig
(`09`) select the operating mode. Modes `02` and `82` are software- and
hardware-selected; hardware-selected UART protocol mode `80` is normalized to `00`
when writing. The remaining configuration is preserved.

Genuine CH9329 reset is empty-payload `0F` (`57 AB 00 0F 00 11`), with normal reply
`8F`. KVM-Go uses `31` instead. Empty payload avoids the branch that resets the
persistent BLE name; payload `00` can enter that branch when BLE is enabled. The
no-BLE build resets immediately after queuing its reply; the BLE build schedules
reset after 500 ms. A missing ACK can accompany a reboot.

On KVM-Go, legacy reset `0F` and defaults `0C` return unsupported-command
errors. Closing/reopening a serial port does not
establish an MCU restart. The CDC control-line handler accepts RTS requests without
a reset action, so RTS behavior is not proof of a physical reset.

`SD route query` uses command `17` with payload `00 00 00 00 03`; a validated `97`
reply carries one status byte (0 or 1). It reports SD routing, not target
enumeration. GetParameterConfig `08` is unsuitable as a startup barrier because its
oversized CDC response blocks the queue (KVM-GO-002); the USB-mode query `30` has
the same size mismatch.

## References

- [Framing, commands, and replies](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/usbd_compostie_km.c)
  and [command definitions](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/include/usbd_composite_km.h).
- [Keyboard handling](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/keyboard_handler.c),
  [mouse handling](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/mouse_handler.c), and
  [target descriptors](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/usbd_desc.c).
- [Firmware queues](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/km_ring.c) and
  [build selections](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/include/Version_selection.h).
- [SD query handling](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/sd_switch.c) and
  [CDC control requests](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/USBLIB/CONFIG/usb_prop.c).
