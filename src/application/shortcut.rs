//! Logical application shortcut keys, independent of physical HID usages.

use crate::hid_key::HidKey;

macro_rules! define_app_keys {
    (
        chars: $(($key:ident, $character:literal, $name:literal, $physical:ident)),+ $(,)?;
        named: $(($named:ident, $named_name:literal, $named_physical:ident)),+ $(,)?
    ) => {
        /// A local menu shortcut. Physical resolution is applied separately.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub(crate) enum AppKey {
            $($key,)+
            $($named,)+
        }

        impl AppKey {
            #[allow(dead_code, reason = "consumed by app-layout selection in the next step")]
            pub(crate) const ALL: &'static [Self] = &[
                $(Self::$key,)+
                $(Self::$named,)+
            ];

            /// Stable logical label used by menus.
            pub(crate) const fn name(self) -> &'static str {
                match self {
                    $(Self::$key => $name,)+
                    $(Self::$named => $named_name,)+
                }
            }

            /// Character used to look the shortcut up in an app layout.
            #[allow(dead_code, reason = "consumed by app-layout selection in the next step")]
            pub(crate) const fn character(self) -> Option<char> {
                match self {
                    $(Self::$key => Some($character),)+
                    $(Self::$named => None,)+
                }
            }

            /// Temporary US/QWERTY physical mapping, used until layout resolution.
            pub(crate) const fn physical_us(self) -> HidKey {
                match self {
                    $(Self::$key => HidKey::$physical,)+
                    $(Self::$named => HidKey::$named_physical,)+
                }
            }
        }
    };
}

define_app_keys! {
    chars:
        (Digit0, '0', "0", Digit0),
        (Digit1, '1', "1", Digit1),
        (Digit2, '2', "2", Digit2),
        (Digit3, '3', "3", Digit3),
        (Digit4, '4', "4", Digit4),
        (Digit5, '5', "5", Digit5),
        (Digit6, '6', "6", Digit6),
        (Digit7, '7', "7", Digit7),
        (Digit8, '8', "8", Digit8),
        (Digit9, '9', "9", Digit9),
        (A, 'a', "A", A),
        (B, 'b', "B", B),
        (C, 'c', "C", C),
        (D, 'd', "D", D),
        (E, 'e', "E", E),
        (F, 'f', "F", F),
        (G, 'g', "G", G),
        (H, 'h', "H", H),
        (I, 'i', "I", I),
        (J, 'j', "J", J),
        (K, 'k', "K", K),
        (L, 'l', "L", L),
        (M, 'm', "M", M),
        (N, 'n', "N", N),
        (O, 'o', "O", O),
        (P, 'p', "P", P),
        (Q, 'q', "Q", Q),
        (R, 'r', "R", R),
        (S, 's', "S", S),
        (T, 't', "T", T),
        (U, 'u', "U", U),
        (V, 'v', "V", V),
        (W, 'w', "W", W),
        (Z, 'z', "Z", Z);
    named:
        (Escape, "Esc", Escape),
        (LeftShift, "LShift", LeftShift),
        (RightShift, "RShift", RightShift),
        (LeftCtrl, "LCtrl", LeftCtrl),
        (RightCtrl, "RCtrl", RightCtrl),
        (Enter, "Enter", Enter),
        (Minus, "-", Minus),
        (Equal, "=", Equal),
        (Left, "Left", Left),
        (Right, "Right", Right),
        (Up, "Up", Up),
        (Down, "Down", Down)
}

/// Formats a logical chord in canonical display order (modifiers first).
pub(crate) fn key_names(keys: impl IntoIterator<Item = AppKey>, separator: &str) -> String {
    let mut keys: Vec<_> = keys.into_iter().collect();
    keys.sort_by_key(|key| {
        let physical = key.physical_us() as u8;
        (physical < 0xe0, physical)
    });
    keys.into_iter()
        .map(AppKey::name)
        .collect::<Vec<_>>()
        .join(separator)
}

#[cfg(test)]
mod tests {
    use super::{AppKey, key_names};
    use crate::hid_key::HidKey;
    use std::collections::BTreeSet;

    #[test]
    fn registry_is_unique_and_characters_are_layout_lookup_keys() {
        let mut names = BTreeSet::new();
        let mut characters = BTreeSet::new();
        for &key in AppKey::ALL {
            assert!(names.insert(key.name()), "duplicate label {}", key.name());
            if let Some(character) = key.character() {
                assert!(
                    characters.insert(character),
                    "duplicate character {character:?}"
                );
                assert!(character.is_ascii_lowercase() || character.is_ascii_digit());
            }
        }
        assert_eq!(AppKey::Z.name(), "Z");
        assert_eq!(AppKey::Z.character(), Some('z'));
        assert_eq!(AppKey::Digit1.character(), Some('1'));
        assert_eq!(AppKey::Escape.character(), None);
        assert_eq!(AppKey::Escape.physical_us(), HidKey::Escape);
        assert_eq!(AppKey::LeftShift.physical_us(), HidKey::LeftShift);
    }

    #[test]
    fn chord_labels_keep_modifiers_first_and_resolution_independent_of_input_order() {
        for keys in [
            [AppKey::LeftShift, AppKey::V],
            [AppKey::V, AppKey::LeftShift],
        ] {
            assert_eq!(key_names(keys, "+"), "LShift+V");
        }
        assert_eq!(
            key_names([AppKey::Digit1, AppKey::Digit0, AppKey::A], " "),
            "A 1 0"
        );
    }
}
