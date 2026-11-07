//! Pure text-to-HID planning from a supplied Wayland/evdev XKB keymap.
//!
//! The caller selects the matching TARGET layout. Lock LEDs are ignored; the
//! conversion assumes Caps Lock is off. This module never sends input. Direct printable
//! characters and newlines are supported; Compose, dead-key sequences, IMEs, other controls, and
//! automatic layout switching are deliberately outside this initial scope.

use crate::{
    hid_input::{ButtonState, InputEvent},
    hid_key::{HidKey, from_linux_keycode},
};
use std::{collections::BTreeMap, error::Error, fmt};
use xkbcommon::xkb;

pub const MAX_TEXT_BYTES: usize = 16 * 1024;
const MAX_KEYMAP_BYTES: usize = 4 * 1024 * 1024;
const MAX_LAYOUTS: u32 = 32;
const MAX_KEYCODE: u32 = 4096;

#[derive(Debug, PartialEq, Eq)]
pub enum ParseError {
    TooLarge,
    InvalidKeymap,
    TooManyLayouts,
    KeycodeOutOfRange,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "XKB keymap exceeds 4 MiB",
            Self::InvalidKeymap => "Cannot parse XKB keymap",
            Self::TooManyLayouts => "XKB keymap exceeds 32 layout groups",
            Self::KeycodeOutOfRange => "XKB keymap exceeds the supported evdev keycode range",
        })
    }
}

impl Error for ParseError {}

#[derive(Debug, PartialEq, Eq)]
pub enum TextError {
    TooLong,
    UnsupportedCharacter { character: char, byte_index: usize },
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => write!(f, "Text exceeds {MAX_TEXT_BYTES} bytes"),
            Self::UnsupportedCharacter {
                character,
                byte_index,
            } => write!(f, "Cannot type {character:?} at UTF-8 byte {byte_index}"),
        }
    }
}

impl Error for TextError {}

pub struct TextKeymap {
    layouts: Vec<Layout>,
}

pub struct Layout {
    index: u32,
    name: String,
    characters: BTreeMap<char, Stroke>,
}

// Ordered by preference: fewer modifiers, then left Shift before right Shift.
const CHORDS: &[&[(u32, HidKey)]] = &[
    &[],
    &[(42, HidKey::LeftShift)],
    &[(54, HidKey::RightShift)],
    &[(100, HidKey::RightAlt)],
    &[(42, HidKey::LeftShift), (100, HidKey::RightAlt)],
    &[(54, HidKey::RightShift), (100, HidKey::RightAlt)],
];

#[derive(Clone, Copy)]
struct Stroke {
    key: HidKey,
    modifiers: &'static [(u32, HidKey)],
}

impl Stroke {
    fn preference(self) -> (bool, usize, bool) {
        // XKB's common pc105 map assigns '<' to the extra ISO key even in
        // US/UA groups. TARGET may interpret that usage differently. Prefer
        // standard positions (e.g. Shift+Comma in US) before minimizing mods;
        // retain the ISO key for layouts such as German that require it.
        (
            self.key == HidKey::NonUsBackslash,
            self.modifiers.len(),
            self.modifiers
                .iter()
                .any(|(_, key)| *key == HidKey::RightShift),
        )
    }
}

impl TextKeymap {
    /// Parse a complete serialized keymap, such as Wayland's `xkb_v1` data.
    /// No filesystem includes or layout-database discovery are performed.
    pub fn parse(text: &str) -> Result<Self, ParseError> {
        if text.len() > MAX_KEYMAP_BYTES {
            return Err(ParseError::TooLarge);
        }
        let context = xkb::Context::new(xkb::CONTEXT_NO_DEFAULT_INCLUDES);
        let keymap = xkb::Keymap::new_from_string(
            &context,
            text.to_owned(),
            xkb::KEYMAP_FORMAT_TEXT_V1,
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .ok_or(ParseError::InvalidKeymap)?;
        if keymap.num_layouts() > MAX_LAYOUTS {
            return Err(ParseError::TooManyLayouts);
        }
        if keymap.max_keycode().raw() > MAX_KEYCODE {
            return Err(ParseError::KeycodeOutOfRange);
        }
        let layouts = (0..keymap.num_layouts())
            .map(|index| Layout {
                index,
                name: keymap.layout_get_name(index).to_owned(),
                characters: character_map(&keymap, index),
            })
            .collect();
        Ok(Self { layouts })
    }

    pub fn layouts(&self) -> &[Layout] {
        &self.layouts
    }

    /// Only groups that can type the entire text qualify. This never combines
    /// characters from separate layouts. An empty result means none qualify.
    pub fn matching_layouts(&self, text: &str) -> Result<Vec<&Layout>, TextError> {
        validate_length(text)?;
        Ok(self
            .layouts
            .iter()
            .filter(|layout| layout.validate(text).is_ok())
            .collect())
    }
}

impl Layout {
    /// Zero-based XKB group index; names need not be unique.
    pub fn index(&self) -> u32 {
        self.index
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Return a complete sequence or an error, never a partial paste. Assumes
    /// no other keys are held on TARGET. Each character releases its key and
    /// modifiers, including between repeated characters. Dispatch/pacing and
    /// cancellation remain the caller's responsibility.
    pub fn events(&self, text: &str) -> Result<Vec<InputEvent>, TextError> {
        validate_length(text)?;
        self.validate(text)?;
        let mut events = Vec::new();
        for (_, character) in paste_characters(text) {
            // Validated above against this exact immutable character map.
            let stroke = self.stroke(character).expect("Character validated above");
            for &(_, key) in stroke.modifiers {
                events.push(key_event(key, ButtonState::Pressed));
            }
            events.push(key_event(stroke.key, ButtonState::Pressed));
            events.push(key_event(stroke.key, ButtonState::Released));
            for &(_, key) in stroke.modifiers.iter().rev() {
                events.push(key_event(key, ButtonState::Released));
            }
        }
        Ok(events)
    }

    fn validate(&self, text: &str) -> Result<(), TextError> {
        for (byte_index, character) in paste_characters(text) {
            if self.stroke(character).is_none() {
                return Err(TextError::UnsupportedCharacter {
                    character,
                    byte_index,
                });
            }
        }
        Ok(())
    }

    fn stroke(&self, character: char) -> Option<Stroke> {
        if character == '\n' {
            Some(Stroke {
                key: HidKey::Enter,
                modifiers: &[],
            })
        } else {
            self.characters.get(&character).copied()
        }
    }
}

/// Normalize CRLF and standalone CR to one newline, retaining original UTF-8
/// byte offsets for errors. Shared with paste progress so one Enter counts once.
pub(crate) fn paste_characters(text: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let mut characters = text.char_indices().peekable();
    std::iter::from_fn(move || {
        let (index, character) = characters.next()?;
        if character == '\r' {
            if characters.peek().is_some_and(|(_, next)| *next == '\n') {
                characters.next();
            }
            Some((index, '\n'))
        } else {
            Some((index, character))
        }
    })
}

fn validate_length(text: &str) -> Result<(), TextError> {
    if text.len() > MAX_TEXT_BYTES {
        Err(TextError::TooLong)
    } else {
        Ok(())
    }
}

fn key_event(key: HidKey, state: ButtonState) -> InputEvent {
    InputEvent::Key { key, state }
}

fn character_map(keymap: &xkb::Keymap, group: u32) -> BTreeMap<char, Stroke> {
    let mut characters = BTreeMap::new();
    for &modifiers in CHORDS {
        let mut state = xkb::State::new(keymap);
        state.update_mask(0, 0, 0, 0, 0, group);
        for &(code, _) in modifiers {
            state.update_key(xkb::Keycode::new(code + 8), xkb::KeyDirection::Down);
        }
        // A remapped modifier must not toggle or latch a persistent lock.
        if state.serialize_mods(xkb::STATE_MODS_LOCKED | xkb::STATE_MODS_LATCHED) != 0 {
            continue;
        }
        // A modifier remapped to a layout switch must not enter another group.
        if state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE) != group {
            continue;
        }
        keymap.key_for_each(|_, code| {
            let Some(key) = code.raw().checked_sub(8).and_then(from_linux_keycode) else {
                return;
            };
            // Avoid keypad/Num Lock dependence, control keys, and modifiers.
            if !matches!(key as u8, 0x04..=0x27 | 0x2c..=0x38 | 0x64) {
                return;
            }
            if state.key_get_syms(code).len() != 1 {
                return;
            }
            // Do not turn unconsumed Ctrl/Alt/GUI modifiers into app shortcuts.
            let unconsumed = state.serialize_mods(xkb::STATE_MODS_EFFECTIVE)
                & !state.key_get_consumed_mods(code);
            if unconsumed != 0 {
                return;
            }
            if let Some(character) = char::from_u32(state.key_get_utf32(code))
                && character != '\0'
                && !character.is_control()
            {
                let candidate = Stroke { key, modifiers };
                characters
                    .entry(character)
                    .and_modify(|existing: &mut Stroke| {
                        if candidate.preference() < existing.preference() {
                            *existing = candidate;
                        }
                    })
                    .or_insert(candidate);
            }
        });
    }
    characters
}

// This standalone fixture also works without /usr/share/X11/xkb installed.
#[cfg(test)]
pub(crate) const TEST_KEYMAP: &str = r#"
xkb_keymap {
    xkb_keycodes "test" { minimum = 8; maximum = 255; <AC01> = 38; };
    xkb_types "test" {
        type "ONE_LEVEL" { modifiers = None; map[None] = Level1; };
    };
    xkb_compatibility "test" {};
    xkb_symbols "test" {
        name[Group1] = "English";
        name[Group2] = "Ukrainian";
        key <AC01> { type = "ONE_LEVEL", [ a ], [ Cyrillic_ef ] };
    };
};
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use ButtonState::{Pressed, Released};

    /// Compile the named layouts from the installed /usr/share/X11/xkb data,
    /// then pass serialized XKB to the helper just as a future caller would.
    fn local_keymap(layouts: &str, variant: &str, options: &str) -> TextKeymap {
        let context = xkb::Context::new(xkb::CONTEXT_NO_ENVIRONMENT_NAMES);
        let keymap = xkb::Keymap::new_from_names(
            &context,
            "evdev",
            "pc105",
            layouts,
            variant,
            Some(options.to_owned()),
            xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
        .expect("Install xkeyboard-config (/usr/share/X11/xkb) for local-layout tests");
        TextKeymap::parse(&keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1)).unwrap()
    }

    fn tap(key: HidKey) -> [InputEvent; 2] {
        [key_event(key, Pressed), key_event(key, Released)]
    }

    fn modified_tap(modifier: HidKey, key: HidKey) -> [InputEvent; 4] {
        [
            key_event(modifier, Pressed),
            key_event(key, Pressed),
            key_event(key, Released),
            key_event(modifier, Released),
        ]
    }

    #[test]
    fn parses_groups_and_converts_without_compositor_or_language_detection() {
        let keymap = TextKeymap::parse(TEST_KEYMAP).unwrap();
        let layouts = keymap.layouts();
        assert_eq!((layouts[0].index(), layouts[0].name()), (0, "English"));
        assert_eq!((layouts[1].index(), layouts[1].name()), (1, "Ukrainian"));
        for (text, expected) in [("a", 0), ("ф", 1)] {
            let candidates = keymap.matching_layouts(text).unwrap();
            assert_eq!(candidates.len(), 1);
            assert_eq!(candidates[0].index(), expected);
            assert_eq!(candidates[0].events(text).unwrap(), tap(HidKey::A));
        }
        assert!(keymap.matching_layouts("aф").unwrap().is_empty());
    }

    #[test]
    fn case_changes_generate_balanced_key_and_shift_events() {
        let keymap = local_keymap("us", "", "");
        assert_eq!(
            keymap.layouts()[0].events("aBc").unwrap(),
            [
                key_event(HidKey::A, Pressed),
                key_event(HidKey::A, Released),
                key_event(HidKey::LeftShift, Pressed),
                key_event(HidKey::B, Pressed),
                key_event(HidKey::B, Released),
                key_event(HidKey::LeftShift, Released),
                key_event(HidKey::C, Pressed),
                key_event(HidKey::C, Released),
            ]
        );
    }

    #[test]
    fn us_angle_brackets_use_standard_comma_and_period_keys() {
        let keymap = local_keymap("us,ua", "", "");
        let events = keymap.layouts()[0].events("<>").unwrap();
        assert_eq!(
            events,
            [
                modified_tap(HidKey::LeftShift, HidKey::Comma),
                modified_tap(HidKey::LeftShift, HidKey::Period),
            ]
            .concat()
        );
        // Ukrainian's configured Unicode variant exposes '<' via AltGr+6.
        // Prefer that over the inherited ISO key too.
        assert_eq!(
            keymap.layouts()[1].events("<").unwrap(),
            modified_tap(HidKey::RightAlt, HidKey::Digit6)
        );
        // Do not break layouts where the ISO position is the actual '<' key.
        let german = local_keymap("de", "", "");
        assert_eq!(
            german.layouts()[0].events("<").unwrap(),
            tap(HidKey::NonUsBackslash)
        );
    }

    #[test]
    fn repeated_keys_have_a_release_between_each_press() {
        let keymap = local_keymap("us", "", "");
        assert_eq!(
            keymap.layouts()[0].events("aa").unwrap(),
            [tap(HidKey::A), tap(HidKey::A)].concat()
        );
    }

    #[test]
    fn whole_text_filtering_checks_only_supplied_layouts_and_allows_shared_text() {
        let keymap = local_keymap("us,ua", "", "");
        let candidates = keymap.matching_layouts("Привіт").unwrap();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].index(), 1);
        assert!(!candidates[0].events("Привіт").unwrap().is_empty());
        assert!(keymap.matching_layouts("aі").unwrap().is_empty());
        assert_eq!(keymap.matching_layouts("123 456").unwrap().len(), 2);
    }

    #[test]
    fn target_layout_changes_physical_positions_without_hardcoded_language_tables() {
        let keymap = local_keymap("us,de", "", "");
        assert_eq!(keymap.layouts()[0].events("y").unwrap(), tap(HidKey::Y));
        assert_eq!(keymap.layouts()[1].events("y").unwrap(), tap(HidKey::Z));
    }

    #[test]
    fn altgr_and_shift_altgr_use_the_real_modifier_mapping() {
        let keymap = local_keymap("de", "", "");
        let events = keymap.layouts()[0].events("€").unwrap();
        assert_eq!(events, modified_tap(HidKey::RightAlt, HidKey::E));
        // German level four has an inverted question mark on Shift+AltGr+ß.
        let events = keymap.layouts()[0].events("¿").unwrap();
        assert_eq!(events.first(), Some(&key_event(HidKey::LeftShift, Pressed)));
        assert_eq!(events[1], key_event(HidKey::RightAlt, Pressed));
        assert_eq!(events.last(), Some(&key_event(HidKey::LeftShift, Released)));
    }

    #[test]
    fn unsupported_text_returns_the_unicode_character_and_byte_offset() {
        let keymap = TextKeymap::parse(TEST_KEYMAP).unwrap();
        assert_eq!(
            keymap.layouts()[1].events("ф🙂"),
            Err(TextError::UnsupportedCharacter {
                character: '🙂',
                byte_index: 2,
            })
        );
        for text in ["\t", "\0", "🙂"] {
            assert!(keymap.matching_layouts(text).unwrap().is_empty());
        }
    }

    #[test]
    fn newline_forms_each_generate_one_enter_and_work_in_every_layout() {
        let keymap = TextKeymap::parse(TEST_KEYMAP).unwrap();
        for text in ["\n", "\r", "\r\n"] {
            let layouts = keymap.matching_layouts(text).unwrap();
            assert_eq!(layouts.len(), 2);
            for layout in layouts {
                assert_eq!(layout.events(text).unwrap(), tap(HidKey::Enter));
            }
        }
        assert_eq!(
            keymap.layouts()[0].events("a\r\na\ra\n").unwrap(),
            [
                tap(HidKey::A),
                tap(HidKey::Enter),
                tap(HidKey::A),
                tap(HidKey::Enter),
                tap(HidKey::A),
                tap(HidKey::Enter)
            ]
            .concat()
        );
        assert_eq!(
            keymap.layouts()[1].events("ф\r\n🙂"),
            Err(TextError::UnsupportedCharacter {
                character: '🙂',
                byte_index: 4
            })
        );
        assert!(keymap.matching_layouts("a\r\nф").unwrap().is_empty());
    }

    #[test]
    fn dead_keys_are_not_treated_as_direct_characters() {
        let fixture = TEST_KEYMAP.replace("[ a ]", "[ dead_acute ]");
        let keymap = TextKeymap::parse(&fixture).unwrap();
        assert!(keymap.matching_layouts("á").unwrap().is_empty());
        assert!(keymap.matching_layouts("´").unwrap().is_empty());
    }

    #[test]
    fn modifiers_that_switch_layouts_or_become_shortcuts_are_not_used() {
        let keymap = local_keymap("us,ua", "", "grp:toggle");
        assert!(keymap.layouts()[0].events("ф").is_err());
        let keymap = local_keymap("de", "", "lv3:ralt_alt");
        assert!(keymap.layouts()[0].events("€").is_err());
    }

    #[test]
    fn empty_text_and_size_bounds_are_explicit() {
        let keymap = TextKeymap::parse(TEST_KEYMAP).unwrap();
        assert!(keymap.layouts()[0].events("").unwrap().is_empty());
        assert_eq!(keymap.matching_layouts("").unwrap().len(), 2);
        let text = "a".repeat(MAX_TEXT_BYTES + 1);
        assert_eq!(keymap.layouts()[0].events(&text), Err(TextError::TooLong));
        assert!(matches!(
            keymap.matching_layouts(&text),
            Err(TextError::TooLong)
        ));
        assert!(matches!(
            TextKeymap::parse(&" ".repeat(MAX_KEYMAP_BYTES + 1)),
            Err(ParseError::TooLarge)
        ));
        assert!(matches!(
            TextKeymap::parse("invalid"),
            Err(ParseError::InvalidKeymap)
        ));
    }
}
