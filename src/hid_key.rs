/// Physical key from the USB HID Keyboard/Keypad page (0x07), independent of Wayland.
/// This initial subset covers policy prefixes and a few ordinary keys.
/// Values follow the USB HID Usage Tables; Meta is the HID GUI/Windows key.
/// Add named variants as input mapping expands, rather than accepting arbitrary bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
pub enum HidKey {
    A = 0x04,
    B = 0x05,
    C = 0x06,
    D = 0x07,
    Enter = 0x28,
    Escape = 0x29,
    ScrollLock = 0x47,
    LeftCtrl = 0xe0,
    LeftShift = 0xe1,
    LeftAlt = 0xe2,
    LeftMeta = 0xe3,
    RightCtrl = 0xe4,
    RightShift = 0xe5,
    RightAlt = 0xe6,
    RightMeta = 0xe7,
}
