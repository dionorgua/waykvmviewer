//! Pure text-to-HID planning from a supplied Wayland/evdev XKB keymap.
//!
//! The caller selects the matching TARGET layout. Lock LEDs are ignored; the
//! conversion assumes Caps Lock is off. This module never sends input. Direct
//! printable characters, newlines, canonical dead-key compositions, and a
//! small cross-OS-safe spacing-accent whitelist (dead key + Space) are
//! supported. Compose sequences, IMEs, and other controls are outside scope.

use crate::{
    hid_input::{ButtonState, InputEvent},
    hid_key::{HidKey, from_linux_keycode},
};
use std::{collections::BTreeMap, error::Error, fmt};
use unicode_normalization::UnicodeNormalization;
use xkbcommon::xkb;

pub const MAX_TEXT_BYTES: usize = 64 * 1024;
/// Expanded/substituted text can be larger than the clipboard snapshot. The
/// markers expand each character by only a few bytes, so 1 MiB is above the
/// theoretical worst case for a 64 KiB snapshot while still bounding the work.
const MAX_CONVERTED_BYTES: usize = 1024 * 1024;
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
    ConvertedTooLong,
    UnsupportedCharacter { character: char, byte_index: usize },
    UnsupportedReplacement { character: char },
}

impl fmt::Display for TextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLong => write!(f, "Text exceeds {MAX_TEXT_BYTES} bytes"),
            Self::ConvertedTooLong => {
                write!(f, "Substituted text exceeds {MAX_CONVERTED_BYTES} bytes")
            }
            Self::UnsupportedCharacter {
                character,
                byte_index,
            } => write!(f, "Cannot type {character:?} at UTF-8 byte {byte_index}"),
            Self::UnsupportedReplacement { character } => write!(
                f,
                "Cannot type replacement marker {character:?} in the selected layout"
            ),
        }
    }
}

impl Error for TextError {}

/// Explicit lossy-paste substitution for characters the selected layout cannot
/// type. Markers are plain text, not a Unicode-input feature.
///
/// `<U+12E3F>` is standard Unicode code-point notation. It is offered as an
/// extra mode but is Latin-only in practice: it needs `<`, `>`, Latin `U` and
/// hex `A-F`, which default Cyrillic layouts do not expose, so the layout
/// filter hides those layouts for this mode. `(?<decimal>?)` is the universal
/// variant.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Replacement {
    Underscore,
    Asterisk,
    Codepoint,
    UnicodeHex,
}

impl Replacement {
    pub fn label(self) -> &'static str {
        match self {
            Self::Underscore => "_",
            Self::Asterisk => "*",
            Self::Codepoint => "(?12345?)",
            Self::UnicodeHex => "<U+XXXX>",
        }
    }

    /// Every character a marker can contain. Used to reject a mode that the
    /// selected layout itself cannot type.
    fn marker_characters(self) -> &'static str {
        match self {
            Self::Underscore => "_",
            Self::Asterisk => "*",
            Self::Codepoint => "(?0123456789)",
            Self::UnicodeHex => "<U+0123456789ABCDEF>",
        }
    }

    fn marker(self, character: char) -> String {
        match self {
            Self::Underscore => "_".into(),
            Self::Asterisk => "*".into(),
            Self::Codepoint => format!("(?{}?)", character as u32),
            Self::UnicodeHex => format!("<U+{:04X}>", character as u32),
        }
    }
}

pub struct TextKeymap {
    layouts: Vec<Layout>,
}

pub struct Layout {
    index: u32,
    name: String,
    characters: BTreeMap<char, Stroke>,
    /// Every direct physical chord that produces a character, in preference
    /// order. The first entry matches `direct_key()`; the rest are equivalent
    /// alternatives used by local shortcut matching.
    direct: BTreeMap<char, Vec<Tap>>,
    /// Character produced by each physical key at the unshifted level. Used for
    /// app-layout labels (OSD) and layout selection.
    base_labels: BTreeMap<HidKey, char>,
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
struct Tap {
    key: HidKey,
    modifiers: &'static [(u32, HidKey)],
}

/// One character's key sequence. A direct character is one tap; a dead-key
/// composition is a dead-key tap followed by a base-key tap.
#[derive(Clone, Copy)]
struct Stroke {
    first: Tap,
    second: Option<Tap>,
}

impl Stroke {
    fn direct(key: HidKey, modifiers: &'static [(u32, HidKey)]) -> Self {
        Self {
            first: Tap { key, modifiers },
            second: None,
        }
    }

    fn composed(dead: Tap, base: Tap) -> Self {
        Self {
            first: dead,
            second: Some(base),
        }
    }

    fn taps(self) -> impl Iterator<Item = Tap> {
        std::iter::once(self.first).chain(self.second)
    }

    fn preference(self) -> (bool, bool, usize, bool) {
        // Direct strokes beat composed ones. Then avoid the ISO extra key
        // (XKB assigns '<' to it even in US/UA groups, and TARGET may interpret
        // that usage differently), then minimize modifiers, then prefer the
        // left Shift. The ISO key is still used where a layout requires it.
        let mut modifiers = 0;
        let mut non_us = false;
        let mut right_shift = false;
        for tap in self.taps() {
            modifiers += tap.modifiers.len();
            non_us |= tap.key == HidKey::NonUsBackslash;
            right_shift |= tap
                .modifiers
                .iter()
                .any(|(_, key)| *key == HidKey::RightShift);
        }
        (self.second.is_some(), non_us, modifiers, right_shift)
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
            .map(|index| {
                let CharacterMap {
                    characters,
                    direct,
                    base_labels,
                } = character_map(&keymap, index);
                Layout {
                    index,
                    name: keymap.layout_get_name(index).to_owned(),
                    characters,
                    direct,
                    base_labels,
                }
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

    /// Base-level (unshifted) character produced by a physical key, if it is a
    /// printable character. Used for app-layout labels and selection.
    pub fn base_label(&self, key: HidKey) -> Option<char> {
        self.base_labels.get(&key).copied()
    }

    /// Resolve a character through this layout's direct map. Dead-key
    /// compositions are rejected; shortcuts must be single-key chords.
    pub fn direct_key(&self, character: char) -> Option<(HidKey, &'static [(u32, HidKey)])> {
        let tap = self.direct.get(&character)?.first()?;
        Some((tap.key, tap.modifiers))
    }

    /// Every direct physical chord for a character, in preference order.
    /// Equivalent alternatives differ, for example, in left/right Shift.
    pub fn direct_keys(
        &self,
        character: char,
    ) -> impl Iterator<Item = (HidKey, &'static [(u32, HidKey)])> + '_ {
        self.direct
            .get(&character)
            .into_iter()
            .flatten()
            .map(|tap| (tap.key, tap.modifiers))
    }

    /// Return one event group per text character, or an error, never a partial
    /// paste. Each group releases its key and modifiers before the next
    /// character, including between repeated characters. Groups are the
    /// cancellation unit: a caller must not split one. Assumes no other keys are
    /// held on TARGET. Dispatch/pacing remain the caller's responsibility.
    pub fn character_events(&self, text: &str) -> Result<Vec<Vec<InputEvent>>, TextError> {
        validate_converted_length(text)?;
        self.validate(text)?;
        let mut groups = Vec::new();
        for (_, character) in paste_characters(text) {
            // Validated above against this exact immutable character map.
            let stroke = self.stroke(character).expect("Character validated above");
            let mut events = Vec::new();
            for tap in stroke.taps() {
                for &(_, key) in tap.modifiers {
                    events.push(key_event(key, ButtonState::Pressed));
                }
                events.push(key_event(tap.key, ButtonState::Pressed));
                events.push(key_event(tap.key, ButtonState::Released));
                for &(_, key) in tap.modifiers.iter().rev() {
                    events.push(key_event(key, ButtonState::Released));
                }
            }
            groups.push(events);
        }
        Ok(groups)
    }

    /// Flattened form of [`Self::character_events`], for callers that do not
    /// need character boundaries.
    pub fn events(&self, text: &str) -> Result<Vec<InputEvent>, TextError> {
        validate_length(text)?;
        Ok(self.character_events(text)?.into_iter().flatten().collect())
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
            Some(Stroke::direct(HidKey::Enter, &[]))
        } else {
            self.characters.get(&character).copied()
        }
    }

    /// Characters this layout cannot type, in text order. Newline is always
    /// representable. Used for lossy-paste substitution.
    pub fn missing(&self, text: &str) -> Result<Vec<char>, TextError> {
        validate_length(text)?;
        Ok(paste_characters(text)
            .filter_map(|(_, character)| self.stroke(character).is_none().then_some(character))
            .collect())
    }

    /// Count unsupported characters as `(occurrences, distinct)`. The layout
    /// menu reports distinct characters; the paste result reports occurrences.
    pub fn missing_counts(&self, text: &str) -> Result<(usize, usize), TextError> {
        validate_length(text)?;
        let mut occurrences = 0;
        let mut distinct = std::collections::BTreeSet::new();
        for (_, character) in paste_characters(text) {
            if self.stroke(character).is_none() {
                occurrences += 1;
                distinct.insert(character);
            }
        }
        Ok((occurrences, distinct.len()))
    }

    /// Whether every character used by the replacement marker is typeable here.
    pub fn supports_replacement(&self, replacement: Replacement) -> bool {
        replacement
            .marker_characters()
            .chars()
            .all(|character| self.stroke(character).is_some())
    }

    /// Replace every character this layout cannot type with `replacement`.
    /// CRLF/CR are normalized to newline, matching `character_events`.
    pub fn converted(&self, text: &str, replacement: Replacement) -> Result<String, TextError> {
        validate_length(text)?;
        if let Some(character) = replacement
            .marker_characters()
            .chars()
            .find(|character| self.stroke(*character).is_none())
        {
            return Err(TextError::UnsupportedReplacement { character });
        }
        let mut converted = String::with_capacity(text.len());
        for (_, character) in paste_characters(text) {
            if self.stroke(character).is_some() {
                converted.push(character);
            } else {
                converted.push_str(&replacement.marker(character));
            }
        }
        if converted.len() > MAX_CONVERTED_BYTES {
            return Err(TextError::ConvertedTooLong);
        }
        Ok(converted)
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

fn validate_converted_length(text: &str) -> Result<(), TextError> {
    if text.len() > MAX_CONVERTED_BYTES {
        Err(TextError::ConvertedTooLong)
    } else {
        Ok(())
    }
}

fn key_event(key: HidKey, state: ButtonState) -> InputEvent {
    InputEvent::Key { key, state }
}

struct CharacterMap {
    characters: BTreeMap<char, Stroke>,
    direct: BTreeMap<char, Vec<Tap>>,
    base_labels: BTreeMap<HidKey, char>,
}

fn character_map(keymap: &xkb::Keymap, group: u32) -> CharacterMap {
    let mut characters = BTreeMap::new();
    let mut direct: BTreeMap<char, Vec<Tap>> = BTreeMap::new();
    let mut base_labels = BTreeMap::new();
    let mut dead_keys = Vec::new();
    for &modifiers in CHORDS {
        let base_chord = modifiers.is_empty();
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
            let syms = state.key_get_syms(code);
            if syms.len() != 1 {
                return;
            }
            // Do not turn unconsumed Ctrl/Alt/GUI modifiers into app shortcuts.
            let unconsumed = state.serialize_mods(xkb::STATE_MODS_EFFECTIVE)
                & !state.key_get_consumed_mods(code);
            if unconsumed != 0 {
                return;
            }
            if let Some(mark) = combining_mark(syms[0]) {
                dead_keys.push((Tap { key, modifiers }, mark, spacing_character(syms[0])));
                return;
            }
            // Other dead/functional keysyms are not text characters.
            if (0xfe00..=0xfeff).contains(&syms[0].raw()) {
                return;
            }
            let character = char::from_u32(state.key_get_utf32(code))
                .filter(|character| *character != '\0' && !character.is_control());
            if base_chord
                && let Some(character) = character.filter(|character| !character.is_whitespace())
            {
                base_labels.insert(key, character);
            }
            if let Some(character) = character {
                direct
                    .entry(character)
                    .or_default()
                    .push(Tap { key, modifiers });
                let candidate = Stroke::direct(key, modifiers);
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

    // Dead key + ASCII letter -> canonical precomposed letter. Only Unicode NFC
    // results in the portable European Latin ranges qualify; everything else is
    // rejected rather than risking wrong text on a layout we cannot verify.
    let bases: Vec<(char, Tap)> = characters
        .iter()
        .filter(|(character, _)| character.is_ascii_alphabetic())
        .map(|(character, stroke)| (*character, stroke.first))
        .collect();
    for &(dead, mark, _) in &dead_keys {
        for &(base, base_tap) in &bases {
            let mut text = String::with_capacity(8);
            text.push(base);
            text.push(mark);
            let mut composed = text.nfc();
            let Some(result) = composed.next() else {
                continue;
            };
            if composed.next().is_some()
                || result == base
                || !result.is_alphabetic()
                || !is_portable_latin(result)
            {
                continue;
            }
            let candidate = Stroke::composed(dead, base_tap);
            characters
                .entry(result)
                .and_modify(|existing: &mut Stroke| {
                    if candidate.preference() < existing.preference() {
                        *existing = candidate;
                    }
                })
                .or_insert(candidate);
        }
    }

    // Spacing accents are the dead key followed by Space. Only the subset where
    // Linux Compose and Windows 11 AFNOR agree is included; the rest differ
    // across OSes and are deliberately omitted (see `spacing_character`).
    if let Some(space) = characters.get(&' ').map(|stroke| stroke.first) {
        for &(dead, _, spacing) in &dead_keys {
            let Some(spacing) = spacing else {
                continue;
            };
            let candidate = Stroke::composed(dead, space);
            characters
                .entry(spacing)
                .and_modify(|existing: &mut Stroke| {
                    if candidate.preference() < existing.preference() {
                        *existing = candidate;
                    }
                })
                .or_insert(candidate);
        }
    }
    CharacterMap {
        characters,
        direct,
        base_labels,
    }
}

/// Unicode combining mark produced by an X11 dead key, or `None` for dead keys
/// that are not a single diacritic (currency, Greek, sound marks, ...).
fn combining_mark(keysym: xkb::Keysym) -> Option<char> {
    use xkbcommon::xkb::keysyms as keys;
    Some(match keysym.raw() {
        keys::KEY_dead_grave => '\u{0300}',
        keys::KEY_dead_acute => '\u{0301}',
        keys::KEY_dead_circumflex => '\u{0302}',
        keys::KEY_dead_tilde => '\u{0303}',
        keys::KEY_dead_macron => '\u{0304}',
        keys::KEY_dead_breve => '\u{0306}',
        keys::KEY_dead_abovedot => '\u{0307}',
        keys::KEY_dead_diaeresis => '\u{0308}',
        keys::KEY_dead_abovering => '\u{030a}',
        keys::KEY_dead_doubleacute => '\u{030b}',
        keys::KEY_dead_caron => '\u{030c}',
        keys::KEY_dead_cedilla => '\u{0327}',
        keys::KEY_dead_ogonek => '\u{0328}',
        keys::KEY_dead_belowdot => '\u{0323}',
        keys::KEY_dead_hook => '\u{0309}',
        keys::KEY_dead_horn => '\u{031b}',
        keys::KEY_dead_stroke => '\u{0338}',
        keys::KEY_dead_abovecomma => '\u{0313}',
        keys::KEY_dead_abovereversedcomma => '\u{0314}',
        keys::KEY_dead_doublegrave => '\u{030f}',
        keys::KEY_dead_belowring => '\u{0325}',
        keys::KEY_dead_belowmacron => '\u{0331}',
        keys::KEY_dead_belowcircumflex => '\u{032d}',
        keys::KEY_dead_belowtilde => '\u{0330}',
        keys::KEY_dead_belowbreve => '\u{032e}',
        keys::KEY_dead_belowdiaeresis => '\u{0324}',
        keys::KEY_dead_invertedbreve => '\u{0311}',
        keys::KEY_dead_belowcomma => '\u{0326}',
        _ => return None,
    })
}

/// Spacing form of a dead key (dead key followed by Space). Only marks where
/// Linux Compose and Windows 11 AFNOR produce the same character are included.
/// Excluded because they differ: acute (`'` vs `´`), diaeresis (`"` vs `¨`),
/// ring (`°` vs `˚`), dot below (combining vs `.`), and stroke (Linux `/`;
/// AFNOR distinguishes `/` and `-` on two physical dead keys).
fn spacing_character(keysym: xkb::Keysym) -> Option<char> {
    use xkbcommon::xkb::keysyms as keys;
    Some(match keysym.raw() {
        keys::KEY_dead_grave => '`',
        keys::KEY_dead_circumflex => '^',
        keys::KEY_dead_tilde => '~',
        keys::KEY_dead_cedilla => '\u{00b8}',
        keys::KEY_dead_macron => '\u{00af}',
        keys::KEY_dead_breve => '\u{02d8}',
        keys::KEY_dead_abovedot => '\u{02d9}',
        keys::KEY_dead_doubleacute => '\u{02dd}',
        keys::KEY_dead_caron => '\u{02c7}',
        keys::KEY_dead_ogonek => '\u{02db}',
        _ => return None,
    })
}

/// Latin-1 Supplement plus Latin Extended-A. This covers the accented alphabet
/// shared by European Latin layouts while excluding wider compositions that are
/// more likely to be absent or implemented differently on another OS.
fn is_portable_latin(character: char) -> bool {
    ('\u{00c0}'..='\u{017f}').contains(&character)
}

/// Compile a keymap from the installed xkeyboard-config data for tests.
#[cfg(test)]
pub(crate) fn local_test_keymap(layouts: &str, variant: &str, options: &str) -> TextKeymap {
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

    fn local_keymap(layouts: &str, variant: &str, options: &str) -> TextKeymap {
        super::local_test_keymap(layouts, variant, options)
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

    fn sequence(parts: &[&[InputEvent]]) -> Vec<InputEvent> {
        let mut events = Vec::new();
        for part in parts {
            events.extend_from_slice(part);
        }
        events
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
    fn character_events_keep_each_character_and_its_modifiers_in_one_group() {
        let keymap = local_keymap("us", "", "");
        let groups = keymap.layouts()[0].character_events("aB").unwrap();
        assert_eq!(
            groups,
            [
                tap(HidKey::A).to_vec(),
                modified_tap(HidKey::LeftShift, HidKey::B).to_vec(),
            ]
        );
        assert_eq!(keymap.layouts()[0].events("aB").unwrap(), groups.concat());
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
    fn base_labels_and_direct_keys_follow_the_layout() {
        let none: &'static [(u32, HidKey)] = &[];
        let shift: &'static [(u32, HidKey)] = &[(42, HidKey::LeftShift)];
        let right_shift: &'static [(u32, HidKey)] = &[(54, HidKey::RightShift)];
        let german = local_keymap("de", "", "");
        let german = &german.layouts()[0];
        assert_eq!(german.base_label(HidKey::Y), Some('z'));
        assert_eq!(german.base_label(HidKey::Z), Some('y'));
        assert_eq!(german.base_label(HidKey::A), Some('a'));
        assert_eq!(german.base_label(HidKey::Digit1), Some('1'));
        assert_eq!(german.base_label(HidKey::Escape), None);
        assert_eq!(german.base_label(HidKey::Space), None);
        assert_eq!(german.direct_key('e'), Some((HidKey::E, none)));
        // Dead-key compositions are not direct shortcut keys.
        assert_eq!(german.direct_key('é'), None);

        let french = local_keymap("fr", "", "");
        let french = &french.layouts()[0];
        assert_eq!(french.base_label(HidKey::A), Some('q'));
        assert_eq!(french.base_label(HidKey::Q), Some('a'));
        assert_eq!(french.base_label(HidKey::Z), Some('w'));
        assert_eq!(french.base_label(HidKey::W), Some('z'));
        assert_eq!(french.direct_key('1'), Some((HidKey::Digit1, shift)));
        assert_eq!(
            french.direct_keys('1').collect::<Vec<_>>(),
            vec![(HidKey::Digit1, shift), (HidKey::Digit1, right_shift)]
        );
        assert_eq!(french.direct_key('a'), Some((HidKey::Q, none)));

        let afnor = local_keymap("fr", "afnor", "");
        assert_eq!(
            afnor.layouts()[0].direct_keys('1').collect::<Vec<_>>(),
            vec![(HidKey::Digit1, shift), (HidKey::Digit1, right_shift)]
        );
    }

    #[test]
    fn dead_keys_compose_canonical_latin_accents() {
        let spanish = local_keymap("es", "", "");
        assert_eq!(
            spanish.layouts()[0].events("á").unwrap(),
            sequence(&[&tap(HidKey::Apostrophe), &tap(HidKey::A)])
        );
        assert_eq!(
            spanish.layouts()[0].events("É").unwrap(),
            sequence(&[
                &tap(HidKey::Apostrophe),
                &modified_tap(HidKey::LeftShift, HidKey::E),
            ])
        );

        let german = local_keymap("de", "", "");
        assert_eq!(
            german.layouts()[0].events("é").unwrap(),
            sequence(&[&tap(HidKey::Equal), &tap(HidKey::E)])
        );
        assert_eq!(
            german.layouts()[0].events("à").unwrap(),
            sequence(&[
                &modified_tap(HidKey::LeftShift, HidKey::Equal),
                &tap(HidKey::A),
            ])
        );

        let french = local_keymap("fr", "", "");
        assert_eq!(
            french.layouts()[0].events("ê").unwrap(),
            sequence(&[&tap(HidKey::LeftBracket), &tap(HidKey::E)])
        );
        // French dead-acute is AltGr on the physical US-M position (the key
        // labeled ',' on AZERTY).
        assert_eq!(
            french.layouts()[0].events("É").unwrap(),
            sequence(&[
                &modified_tap(HidKey::RightAlt, HidKey::M),
                &modified_tap(HidKey::LeftShift, HidKey::E),
            ])
        );
    }

    #[test]
    fn safe_spacing_accents_use_the_layouts_dead_key_plus_space() {
        let afnor = local_keymap("fr", "afnor", "");
        let layout = &afnor.layouts()[0];
        assert_eq!(
            layout.events("`").unwrap(),
            sequence(&[
                &modified_tap(HidKey::RightAlt, HidKey::Digit3),
                &tap(HidKey::Space),
            ])
        );
        assert_eq!(
            layout.events("^").unwrap(),
            sequence(&[&tap(HidKey::Equal), &tap(HidKey::Space)])
        );
        assert_eq!(
            layout.events("~").unwrap(),
            sequence(&[
                &modified_tap(HidKey::RightAlt, HidKey::N),
                &tap(HidKey::Space),
            ])
        );
        assert!(layout.missing("`^~").unwrap().is_empty());
        // Spacing accents where Linux and Windows disagree are not generated.
        for character in ['´', '¨', '˚'] {
            assert!(layout.character_events(&character.to_string()).is_err());
        }

        // A direct key still wins where the layout has one: traditional French
        // has grave on AltGr+7.
        let traditional = local_keymap("fr", "", "");
        assert_eq!(
            traditional.layouts()[0].events("`").unwrap(),
            modified_tap(HidKey::RightAlt, HidKey::Digit7)
        );
    }

    #[test]
    fn direct_characters_are_preferred_over_dead_key_compositions() {
        let spanish = local_keymap("es", "", "");
        // Spanish has a direct n-tilde key and also dead-tilde + n.
        assert_eq!(
            spanish.layouts()[0].events("ñ").unwrap(),
            tap(HidKey::Semicolon)
        );
    }

    #[test]
    fn dead_key_support_rejects_spacing_and_nonportable_compositions() {
        let german = local_keymap("de", "", "");
        // Spacing acute needs dead+space, deliberately unsupported.
        assert!(german.layouts()[0].character_events("´").is_err());
        // x + diaeresis is canonical but outside the portable Latin ranges.
        assert!(german.layouts()[0].character_events("\u{1e8d}").is_err());
        // Ligatures are not dead-key compositions.
        let french = local_keymap("fr", "", "");
        assert!(french.matching_layouts("œ").unwrap().is_empty());
    }

    #[test]
    fn whole_text_matching_accepts_dead_key_compositions() {
        let spanish = local_keymap("es", "", "");
        let layouts = spanish.matching_layouts("áéíóú ü ñ").unwrap();
        assert_eq!(layouts.len(), 1);
        assert!(!layouts[0].events("áéíóú ü ñ").unwrap().is_empty());
    }

    #[test]
    fn missing_and_converted_report_and_replace_untypeable_characters() {
        let french = local_keymap("fr", "", "");
        let layout = &french.layouts()[0];
        assert_eq!(layout.missing("cœur").unwrap(), ['œ']);
        assert!(layout.missing("cafe").unwrap().is_empty());
        assert_eq!(
            layout.converted("cœur", Replacement::Underscore).unwrap(),
            "c_ur"
        );
        assert_eq!(
            layout.converted("cœur", Replacement::Asterisk).unwrap(),
            "c*ur"
        );
        assert!(layout.supports_replacement(Replacement::UnicodeHex));
        assert!(layout.supports_replacement(Replacement::Underscore));
        assert!(layout.supports_replacement(Replacement::Asterisk));
        assert!(layout.supports_replacement(Replacement::Codepoint));
        assert_eq!(
            layout.converted("cœur", Replacement::UnicodeHex).unwrap(),
            "c<U+0153>ur"
        );
        assert_eq!(
            layout.converted("cœur", Replacement::Codepoint).unwrap(),
            "c(?339?)ur"
        );

        let sparse = TextKeymap::parse(TEST_KEYMAP).unwrap();
        let sparse = &sparse.layouts()[0];
        assert!(!sparse.supports_replacement(Replacement::UnicodeHex));
        assert_eq!(
            sparse.converted("a", Replacement::UnicodeHex),
            Err(TextError::UnsupportedReplacement { character: '<' })
        );
        assert!(!sparse.supports_replacement(Replacement::Codepoint));
        assert_eq!(
            sparse.converted("a", Replacement::Codepoint),
            Err(TextError::UnsupportedReplacement { character: '(' })
        );
    }

    #[test]
    fn substituted_text_uses_a_separate_expansion_limit() {
        let us = local_keymap("us", "", "");
        let layout = &us.layouts()[0];
        // 8,192 emoji are 32 KiB of input but expand to over 64 KiB.
        let text = "🙂".repeat(8_192);
        let converted = layout.converted(&text, Replacement::Codepoint).unwrap();
        assert!(converted.len() > MAX_TEXT_BYTES);
        assert!(converted.len() < MAX_CONVERTED_BYTES);
        assert!(validate_converted_length(&converted).is_ok());
        assert_eq!(
            validate_converted_length(&"a".repeat(MAX_CONVERTED_BYTES + 1)),
            Err(TextError::ConvertedTooLong)
        );
    }

    #[test]
    fn hex_code_point_mode_is_filtered_on_cyrillic_layouts() {
        let keymap = local_keymap("us,ua", "", "");
        assert!(keymap.layouts()[0].supports_replacement(Replacement::UnicodeHex));
        assert!(!keymap.layouts()[1].supports_replacement(Replacement::UnicodeHex));
        assert!(keymap.layouts()[0].supports_replacement(Replacement::Codepoint));
        assert!(keymap.layouts()[1].supports_replacement(Replacement::Codepoint));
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
