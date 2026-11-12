use std::{fmt, str::FromStr};

macro_rules! define_hid_keys {
    ($(($variant:ident, $code:literal, $name:literal)),* $(,)?) => {
        /// Physical key from the USB HID Keyboard/Keypad page (0x07), independent of Wayland.
        /// Values follow the USB HID Usage Tables; Meta is the HID GUI/Windows key.
        /// Add named variants as input mapping expands, rather than accepting arbitrary bytes.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
        #[repr(u8)]
        pub enum HidKey {
            $($variant = $code,)*
        }

        impl HidKey {
            pub const ALL: &'static [Self] = &[$(Self::$variant),*];

            /// Display and CLI token for this physical key.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }
        }
    };
}

define_hid_keys! {
    (A, 0x04, "A"),
    (B, 0x05, "B"),
    (C, 0x06, "C"),
    (D, 0x07, "D"),
    (E, 0x08, "E"),
    (F, 0x09, "F"),
    (G, 0x0a, "G"),
    (H, 0x0b, "H"),
    (I, 0x0c, "I"),
    (J, 0x0d, "J"),
    (K, 0x0e, "K"),
    (L, 0x0f, "L"),
    (M, 0x10, "M"),
    (N, 0x11, "N"),
    (O, 0x12, "O"),
    (P, 0x13, "P"),
    (Q, 0x14, "Q"),
    (R, 0x15, "R"),
    (S, 0x16, "S"),
    (T, 0x17, "T"),
    (U, 0x18, "U"),
    (V, 0x19, "V"),
    (W, 0x1a, "W"),
    (X, 0x1b, "X"),
    (Y, 0x1c, "Y"),
    (Z, 0x1d, "Z"),
    (Digit1, 0x1e, "1"),
    (Digit2, 0x1f, "2"),
    (Digit3, 0x20, "3"),
    (Digit4, 0x21, "4"),
    (Digit5, 0x22, "5"),
    (Digit6, 0x23, "6"),
    (Digit7, 0x24, "7"),
    (Digit8, 0x25, "8"),
    (Digit9, 0x26, "9"),
    (Digit0, 0x27, "0"),
    (Enter, 0x28, "Enter"),
    (Escape, 0x29, "Esc"),
    (Backspace, 0x2a, "Backspace"),
    (Tab, 0x2b, "Tab"),
    (Space, 0x2c, "Space"),
    (Minus, 0x2d, "Minus"),
    (Equal, 0x2e, "Equal"),
    (LeftBracket, 0x2f, "LeftBracket"),
    (RightBracket, 0x30, "RightBracket"),
    (Backslash, 0x31, "Backslash"),
    (Semicolon, 0x33, "Semicolon"),
    (Apostrophe, 0x34, "Apostrophe"),
    (Grave, 0x35, "Grave"),
    (Comma, 0x36, "Comma"),
    (Period, 0x37, "Period"),
    (Slash, 0x38, "Slash"),
    (CapsLock, 0x39, "CapsLock"),
    (F1, 0x3a, "F1"),
    (F2, 0x3b, "F2"),
    (F3, 0x3c, "F3"),
    (F4, 0x3d, "F4"),
    (F5, 0x3e, "F5"),
    (F6, 0x3f, "F6"),
    (F7, 0x40, "F7"),
    (F8, 0x41, "F8"),
    (F9, 0x42, "F9"),
    (F10, 0x43, "F10"),
    (F11, 0x44, "F11"),
    (F12, 0x45, "F12"),
    (PrintScreen, 0x46, "PrintScreen"),
    (ScrollLock, 0x47, "ScrollLock"),
    (Pause, 0x48, "Pause"),
    (Insert, 0x49, "Insert"),
    (Home, 0x4a, "Home"),
    (PageUp, 0x4b, "PageUp"),
    (Delete, 0x4c, "Delete"),
    (End, 0x4d, "End"),
    (PageDown, 0x4e, "PageDown"),
    (Right, 0x4f, "Right"),
    (Left, 0x50, "Left"),
    (Down, 0x51, "Down"),
    (Up, 0x52, "Up"),
    (NumLock, 0x53, "NumLock"),
    (KeypadDivide, 0x54, "KeypadDivide"),
    (KeypadMultiply, 0x55, "KeypadMultiply"),
    (KeypadSubtract, 0x56, "KeypadSubtract"),
    (KeypadAdd, 0x57, "KeypadAdd"),
    (KeypadEnter, 0x58, "KeypadEnter"),
    (Keypad1, 0x59, "Keypad1"),
    (Keypad2, 0x5a, "Keypad2"),
    (Keypad3, 0x5b, "Keypad3"),
    (Keypad4, 0x5c, "Keypad4"),
    (Keypad5, 0x5d, "Keypad5"),
    (Keypad6, 0x5e, "Keypad6"),
    (Keypad7, 0x5f, "Keypad7"),
    (Keypad8, 0x60, "Keypad8"),
    (Keypad9, 0x61, "Keypad9"),
    (Keypad0, 0x62, "Keypad0"),
    (KeypadPeriod, 0x63, "KeypadPeriod"),
    (NonUsBackslash, 0x64, "NonUsBackslash"),
    (Application, 0x65, "Application"),
    (KeypadEqual, 0x67, "KeypadEqual"),
    (LeftCtrl, 0xe0, "LCtrl"),
    (LeftShift, 0xe1, "LShift"),
    (LeftAlt, 0xe2, "LAlt"),
    (LeftMeta, 0xe3, "LMeta"),
    (RightCtrl, 0xe4, "RCtrl"),
    (RightShift, 0xe5, "RShift"),
    (RightAlt, 0xe6, "RAlt"),
    (RightMeta, 0xe7, "RMeta"),
}

impl fmt::Display for HidKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

impl FromStr for HidKey {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        Self::ALL
            .iter()
            .copied()
            .find(|key| key.name().eq_ignore_ascii_case(trimmed))
            .ok_or_else(|| {
                format!("Unknown key {raw:?}; use '--menu-key list' to see supported key names")
            })
    }
}

/// Formats a set of keys in canonical display order (modifiers first, then usage code).
pub(crate) fn key_names(keys: impl IntoIterator<Item = HidKey>, separator: &str) -> String {
    let mut keys: Vec<_> = keys.into_iter().collect();
    keys.sort_by_key(|key| ((*key as u8) < 0xe0, *key));
    keys.into_iter()
        .map(HidKey::name)
        .collect::<Vec<_>>()
        .join(separator)
}

/// Linux input-event codes supplied by wl_keyboard, without XKB's +8 offset.
pub(crate) fn from_linux_keycode(code: u32) -> Option<HidKey> {
    use HidKey::*;
    Some(match code {
        1 => Escape,
        2 => Digit1,
        3 => Digit2,
        4 => Digit3,
        5 => Digit4,
        6 => Digit5,
        7 => Digit6,
        8 => Digit7,
        9 => Digit8,
        10 => Digit9,
        11 => Digit0,
        12 => Minus,
        13 => Equal,
        14 => Backspace,
        15 => Tab,
        16 => Q,
        17 => W,
        18 => E,
        19 => R,
        20 => T,
        21 => Y,
        22 => U,
        23 => I,
        24 => O,
        25 => P,
        26 => LeftBracket,
        27 => RightBracket,
        28 => Enter,
        29 => LeftCtrl,
        30 => A,
        31 => S,
        32 => D,
        33 => F,
        34 => G,
        35 => H,
        36 => J,
        37 => K,
        38 => L,
        39 => Semicolon,
        40 => Apostrophe,
        41 => Grave,
        42 => LeftShift,
        43 => Backslash,
        44 => Z,
        45 => X,
        46 => C,
        47 => V,
        48 => B,
        49 => N,
        50 => M,
        51 => Comma,
        52 => Period,
        53 => Slash,
        54 => RightShift,
        55 => KeypadMultiply,
        56 => LeftAlt,
        57 => Space,
        58 => CapsLock,
        59 => F1,
        60 => F2,
        61 => F3,
        62 => F4,
        63 => F5,
        64 => F6,
        65 => F7,
        66 => F8,
        67 => F9,
        68 => F10,
        69 => NumLock,
        70 => ScrollLock,
        71 => Keypad7,
        72 => Keypad8,
        73 => Keypad9,
        74 => KeypadSubtract,
        75 => Keypad4,
        76 => Keypad5,
        77 => Keypad6,
        78 => KeypadAdd,
        79 => Keypad1,
        80 => Keypad2,
        81 => Keypad3,
        82 => Keypad0,
        83 => KeypadPeriod,
        86 => NonUsBackslash,
        87 => F11,
        88 => F12,
        96 => KeypadEnter,
        97 => RightCtrl,
        98 => KeypadDivide,
        99 => PrintScreen,
        100 => RightAlt,
        102 => Home,
        103 => Up,
        104 => PageUp,
        105 => Left,
        106 => Right,
        107 => End,
        108 => Down,
        109 => PageDown,
        110 => Insert,
        111 => Delete,
        117 => KeypadEqual,
        119 => Pause,
        125 => LeftMeta,
        126 => RightMeta,
        127 => Application,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use evdev::KeyCode;

    #[test]
    fn maps_physical_positions_without_xkb_offset_or_host_layout() {
        for (code, key, usage) in [
            (KeyCode::KEY_A, HidKey::A, 0x04),
            (KeyCode::KEY_Q, HidKey::Q, 0x14),
            (KeyCode::KEY_1, HidKey::Digit1, 0x1e),
            (KeyCode::KEY_F12, HidKey::F12, 0x45),
            (KeyCode::KEY_SCROLLLOCK, HidKey::ScrollLock, 0x47),
            (KeyCode::KEY_KPENTER, HidKey::KeypadEnter, 0x58),
            (KeyCode::KEY_102ND, HidKey::NonUsBackslash, 0x64),
            (KeyCode::KEY_LEFTCTRL, HidKey::LeftCtrl, 0xe0),
            (KeyCode::KEY_RIGHTCTRL, HidKey::RightCtrl, 0xe4),
            (KeyCode::KEY_RIGHTALT, HidKey::RightAlt, 0xe6),
        ] {
            assert_eq!(from_linux_keycode(u32::from(code.code())), Some(key));
            assert_eq!(key as u8, usage);
        }
        assert_eq!(
            from_linux_keycode(u32::from(KeyCode::KEY_VOLUMEUP.code())),
            None
        );
        assert_eq!(from_linux_keycode(u32::MAX), None);
    }

    #[test]
    fn every_hid_key_roundtrips_through_its_ui_name_case_insensitively() {
        for &key in HidKey::ALL {
            let name = key.name();
            assert!(!name.is_empty());
            assert_eq!(key.to_string(), name);
            assert_eq!(name.parse::<HidKey>(), Ok(key));
            assert_eq!(name.to_ascii_lowercase().parse::<HidKey>(), Ok(key));
            assert_eq!(name.to_ascii_uppercase().parse::<HidKey>(), Ok(key));
        }
        assert_eq!(HidKey::Escape.name(), "Esc");
        assert_eq!(HidKey::LeftCtrl.name(), "LCtrl");
        assert_eq!(HidKey::RightShift.name(), "RShift");
        assert_eq!(HidKey::Digit0.name(), "0");
        assert_eq!(HidKey::ScrollLock.name(), "ScrollLock");
        assert!("UnknownKey".parse::<HidKey>().is_err());
    }
}
