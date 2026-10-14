# KVM-Go firmware bugs

This document records two KVM-Go firmware issues. HOST is the computer running
the viewer; TARGET is the computer being controlled. Both issues are present in
firmware 0.0.5.

## KVM-GO-001: Stale target enumeration after unplug

**Affected firmware:** 0.0.5.

With both USB ends connected to the same Linux PC, GetInfo over the HOST serial
interface reports TARGET as enumerated. After TARGET is unplugged, Linux removes
the target USB device, but GetInfo continues to report `Enumerated`; the expected
result is `NotEnumerated`. The HOST controller remains accessible. The cached
GetInfo result remained `Enumerated` while sysfs showed TARGET was absent.

**Source references:**

- [GetInfo reply](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/usbd_compostie_km.c):
  `CH9329_Cmd_GetInfo_Reply` derives payload byte 1 from `USBFS_Connect`.
- [Target USB request and interrupt handling](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/ch32v20x_usbfs_device.c):
  SET_CONFIGURATION sets `USBFS_Connect = 1`; USB bus reset clears it. The suspend
  handler does not clear it.

This is consistent with an enumeration flag that remains stale after physical
unplug. USB bus reset and cable removal are different transitions.

**Implication:** GetInfo's enumeration flag alone cannot establish live TARGET
cable presence, readiness, or input delivery. Independent Linux discovery can
establish absence in the same-PC fixture; it is generally unavailable when TARGET
is another computer.

**Reproduction:** The interactive Rust test is ignored by default:

```sh
cargo test --test known_firmware_bugs known_firmware_bugs::interactive::ch9329_target_unplug_and_replug_changes_enumeration -- --ignored --test-threads=1 --nocapture
```

The scenario: connect both ends to the test PC, establish GetInfo and discover
TARGET, unplug TARGET while leaving HOST connected, verify Linux USB disappearance
and check for `NotEnumerated`, then reconnect TARGET and rediscover the keyboard,
absolute-mouse, and relative-mouse interfaces. The test keeps the HOST session
open and observes TARGET USB disappearance and GetInfo, but does not verify
individual evdev interfaces or target input delivery.

**Reboot behavior:** With TARGET unplugged, the empty-payload reboot frame
`57 AB 00 31 00 33` removes and returns HOST USB; fresh GetInfo then reports
`NotEnumerated`. TARGET reconnect is rediscovered. Reboot is a separate
device-control operation, not ordinary startup. Live unplug without reboot still
shows the stale flag.

## KVM-GO-002: Oversized CDC replies block the response queue

**Affected firmware:** 0.0.5.

An empty-payload GetParameterConfig request (`57 AB 00 08 00 0A`) times out within
three seconds; GetInfo succeeds before and after. The handler requires no
additional parameters.

**Source references:**

- [Command handler](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/usbd_compostie_km.c):
  `CMD_GET_PARA_CFG` queues 50 payload bytes, producing a 56-byte response frame.
- [USB configuration](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/USBLIB/CONFIG/usb_desc.h):
  `DEF_USBD_MAX_PACK_SIZE` is 16.
- [Endpoint upload](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/USBLIB/CONFIG/usb_endp.c):
  `USBD_ENDPx_DataUp` rejects EP3 transfers larger than 16 bytes outside ECM
  bridge mode.
- [Response queue draining](https://github.com/TechxArtisanStudio/Openterface_KM/blob/v0.0.5/APP/km_ring.c):
  `USB_SendFromQueues` submits the whole response without splitting it. A failed
  upload leaves the entry at the head and stops that drain pass.

In the CDC path, the 56-byte reply cannot upload and prevents later queued replies
from draining while it remains at the head. Increasing host-side timeouts cannot
repair this size mismatch.

The USB-mode command `0x30` also produces an 18-byte frame and is subject to the
same mismatch in this source path. The ECM bridge exception means this finding
does not apply to every USB mode.

**Implication:** For the affected CDC profile, GetParameterConfig and the oversized
USB-mode query are unsuitable startup probes or synchronization barriers.
Retrying such a query cannot fix the firmware upload path. No firmware fix is
recorded.
