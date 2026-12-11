//! Fixed application layout for local shortcut labels and resolution.
//!
//! The app layout is selected once from the configured XKB layouts. It never
//! changes forwarded input; it only maps logical shortcut labels to physical
//! keys and provides base-level labels for the OSD.

use crate::{
    application::shortcut::AppKey,
    hid_key::HidKey,
    text_input::{Layout, TextKeymap},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error,
    fmt,
};

/// Base and Shift-level characters for a plain US/QWERTY layout. Used only by
/// the built-in fallback, so it stays independent of compositor keymaps.
const US_KEYS: &[(HidKey, char, char)] = &[
    (HidKey::A, 'a', 'A'),
    (HidKey::B, 'b', 'B'),
    (HidKey::C, 'c', 'C'),
    (HidKey::D, 'd', 'D'),
    (HidKey::E, 'e', 'E'),
    (HidKey::F, 'f', 'F'),
    (HidKey::G, 'g', 'G'),
    (HidKey::H, 'h', 'H'),
    (HidKey::I, 'i', 'I'),
    (HidKey::J, 'j', 'J'),
    (HidKey::K, 'k', 'K'),
    (HidKey::L, 'l', 'L'),
    (HidKey::M, 'm', 'M'),
    (HidKey::N, 'n', 'N'),
    (HidKey::O, 'o', 'O'),
    (HidKey::P, 'p', 'P'),
    (HidKey::Q, 'q', 'Q'),
    (HidKey::R, 'r', 'R'),
    (HidKey::S, 's', 'S'),
    (HidKey::T, 't', 'T'),
    (HidKey::U, 'u', 'U'),
    (HidKey::V, 'v', 'V'),
    (HidKey::W, 'w', 'W'),
    (HidKey::X, 'x', 'X'),
    (HidKey::Y, 'y', 'Y'),
    (HidKey::Z, 'z', 'Z'),
    (HidKey::Digit1, '1', '!'),
    (HidKey::Digit2, '2', '@'),
    (HidKey::Digit3, '3', '#'),
    (HidKey::Digit4, '4', '$'),
    (HidKey::Digit5, '5', '%'),
    (HidKey::Digit6, '6', '^'),
    (HidKey::Digit7, '7', '&'),
    (HidKey::Digit8, '8', '*'),
    (HidKey::Digit9, '9', '('),
    (HidKey::Digit0, '0', ')'),
    (HidKey::Minus, '-', '_'),
    (HidKey::Equal, '=', '+'),
    (HidKey::LeftBracket, '[', '{'),
    (HidKey::RightBracket, ']', '}'),
    (HidKey::Backslash, '\\', '|'),
    (HidKey::Semicolon, ';', ':'),
    (HidKey::Apostrophe, '\'', '"'),
    (HidKey::Grave, '`', '~'),
    (HidKey::Comma, ',', '<'),
    (HidKey::Period, '.', '>'),
    (HidKey::Slash, '/', '?'),
];

/// A logical shortcut resolved to one physical key and any implied modifiers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResolvedKey {
    pub(crate) key: HidKey,
    pub(crate) modifiers: Vec<HidKey>,
}

impl ResolvedKey {
    pub(crate) fn physical_set(&self) -> BTreeSet<HidKey> {
        let mut keys = BTreeSet::from([self.key]);
        keys.extend(self.modifiers.iter().copied());
        keys
    }
}

/// The selected app layout and its logical→physical mapping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AppLayout {
    name: String,
    base_labels: BTreeMap<HidKey, char>,
    direct: BTreeMap<char, Vec<ResolvedKey>>,
}

impl AppLayout {
    /// Built-in US/QWERTY, used until the selected layout arrives and as the
    /// fallback when no configured layout can map every required label.
    pub(crate) fn us() -> Self {
        Self::builtin_us(&required_characters(None))
            .expect("built-in US covers every registered shortcut character")
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// Base-level label for the OSD, if the layout has a printable character.
    pub(crate) fn base_label(&self, key: HidKey) -> Option<char> {
        self.base_labels.get(&key).copied()
    }

    /// Resolve one character through the selected layout. The preferred
    /// direct chord is returned; shortcut matching also considers alternatives.
    pub(crate) fn resolve_character(&self, character: char) -> Option<ResolvedKey> {
        self.direct.get(&character)?.first().cloned()
    }

    /// Match one logical key plus explicit named modifiers. Character keys
    /// accept every equivalent direct chord from the layout; named keys stay
    /// exact, preserving explicitly sided bindings such as `LShift+V`.
    pub(crate) fn matches_chord(
        &self,
        modifiers: &BTreeSet<AppKey>,
        key: AppKey,
        held: &BTreeSet<HidKey>,
    ) -> bool {
        let explicit: BTreeSet<HidKey> = modifiers
            .iter()
            .map(|modifier| modifier.physical_us())
            .collect();
        let matches = |physical: &BTreeSet<HidKey>| {
            let mut chord = explicit.clone();
            chord.extend(physical.iter().copied());
            &chord == held
        };
        match key.character() {
            Some(character) => self.direct.get(&character).is_some_and(|alternatives| {
                alternatives
                    .iter()
                    .any(|alternative| matches(&alternative.physical_set()))
            }),
            None => matches(&BTreeSet::from([key.physical_us()])),
        }
    }

    fn from_layout(layout: &Layout, required: &BTreeSet<char>) -> Option<Self> {
        let mut direct = BTreeMap::new();
        for &character in required {
            let alternatives: Vec<_> = layout
                .direct_keys(character)
                .map(|(key, modifiers)| ResolvedKey {
                    key,
                    modifiers: modifiers.iter().map(|(_, key)| *key).collect(),
                })
                .collect();
            if alternatives.is_empty() {
                return None;
            }
            direct.insert(character, alternatives);
        }
        let base_labels = HidKey::ALL
            .iter()
            .filter_map(|&key| layout.base_label(key).map(|character| (key, character)))
            .collect();
        Some(Self {
            name: layout.name().to_owned(),
            base_labels,
            direct,
        })
    }

    fn builtin_us(required: &BTreeSet<char>) -> Result<Self, AppLayoutError> {
        let mut direct = BTreeMap::new();
        let mut base_labels = BTreeMap::new();
        for &(key, base, shifted) in US_KEYS {
            base_labels.insert(key, base);
            direct.insert(
                base,
                vec![ResolvedKey {
                    key,
                    modifiers: Vec::new(),
                }],
            );
            if shifted != base {
                direct.insert(
                    shifted,
                    vec![
                        ResolvedKey {
                            key,
                            modifiers: vec![HidKey::LeftShift],
                        },
                        ResolvedKey {
                            key,
                            modifiers: vec![HidKey::RightShift],
                        },
                    ],
                );
            }
        }
        if let Some(character) = required
            .iter()
            .copied()
            .find(|character| !direct.contains_key(character))
        {
            return Err(AppLayoutError::UnsupportedRequiredCharacter(character));
        }
        Ok(Self {
            name: "US (built-in)".into(),
            base_labels,
            direct,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AppLayoutError {
    UnsupportedRequiredCharacter(char),
}

impl fmt::Display for AppLayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedRequiredCharacter(character) => write!(
                formatter,
                "No layout can map required shortcut character {character:?}"
            ),
        }
    }
}

impl Error for AppLayoutError {}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AppLayoutChoice {
    Auto,
    Named(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AppLayoutSelection {
    pub(crate) layout: AppLayout,
    pub(crate) warning: Option<String>,
}

/// Required characters are derived from the logical shortcut registry, plus the
/// character form of `--menu-key`. Named keys add no requirement.
pub(crate) fn required_characters(menu_key: Option<char>) -> BTreeSet<char> {
    let mut required: BTreeSet<char> = AppKey::ALL
        .iter()
        .filter_map(|key| key.character())
        .collect();
    required.extend(menu_key);
    required
}

/// Configured layout names in XKB group order, for `--app-layout list`.
pub(crate) fn layout_names(keymap: &TextKeymap) -> impl Iterator<Item = &str> {
    keymap.layouts().iter().map(|layout| layout.name())
}

pub(crate) fn select(
    keymap: &TextKeymap,
    choice: AppLayoutChoice,
    required: &BTreeSet<char>,
) -> Result<AppLayoutSelection, AppLayoutError> {
    match choice {
        AppLayoutChoice::Auto => {
            if let Some(layout) = keymap
                .layouts()
                .iter()
                .find(|layout| is_plain_qwerty(layout) && can_map_all(layout, required))
            {
                return Ok(AppLayoutSelection {
                    layout: AppLayout::from_layout(layout, required)
                        .expect("can_map_all checked above"),
                    warning: None,
                });
            }
            if let Some(layout) = keymap
                .layouts()
                .iter()
                .find(|layout| can_map_all(layout, required))
            {
                return Ok(AppLayoutSelection {
                    layout: AppLayout::from_layout(layout, required)
                        .expect("can_map_all checked above"),
                    warning: None,
                });
            }
            Ok(AppLayoutSelection {
                layout: AppLayout::builtin_us(required)?,
                warning: Some(
                    "No configured layout maps all required labels; using built-in US/QWERTY"
                        .into(),
                ),
            })
        }
        AppLayoutChoice::Named(name) => {
            let Some(layout) = keymap
                .layouts()
                .iter()
                .find(|layout| layout.name() == name.as_str())
            else {
                return Ok(AppLayoutSelection {
                    layout: AppLayout::builtin_us(required)?,
                    warning: Some(format!(
                        "Layout {name:?} is not configured; using built-in US/QWERTY"
                    )),
                });
            };
            if let Some(layout) = AppLayout::from_layout(layout, required) {
                return Ok(AppLayoutSelection {
                    layout,
                    warning: None,
                });
            }
            Ok(AppLayoutSelection {
                layout: AppLayout::builtin_us(required)?,
                warning: Some(format!(
                    "Layout {name:?} cannot map all required labels; using built-in US/QWERTY"
                )),
            })
        }
    }
}

fn can_map_all(layout: &Layout, required: &BTreeSet<char>) -> bool {
    required
        .iter()
        .all(|character| layout.direct_key(*character).is_some())
}

/// Detect plain US/QWERTY by mapping, not by name. Dvorak/Colemak differ in the
/// physical position of these shortcuts and are therefore rejected.
fn is_plain_qwerty(layout: &Layout) -> bool {
    AppKey::ALL.iter().all(|key| match key.character() {
        Some(character) => layout.direct_key(character) == Some((key.physical_us(), &[])),
        None => true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text_input::{Layout, local_test_keymap};

    fn required() -> BTreeSet<char> {
        required_characters(None)
    }

    #[test]
    fn required_characters_are_the_shortcut_registry_plus_menu_key() {
        let required = required();
        assert_eq!(required.len(), 34);
        assert!(required.contains(&'a'));
        assert!(required.contains(&'0'));
        assert!(!required.contains(&'/'));

        let required = required_characters(Some('/'));
        assert!(required.contains(&'/'));
    }

    #[test]
    fn auto_prefers_a_plain_qwerty_layout_even_when_not_first() {
        let keymap = local_test_keymap("ua,us", "", "");
        let selected = select(&keymap, AppLayoutChoice::Auto, &required()).unwrap();
        assert_eq!(selected.warning, None);
        assert_eq!(
            selected.layout.resolve_character('a').unwrap().key,
            HidKey::A
        );
        assert_eq!(
            selected.layout.resolve_character('q').unwrap().key,
            HidKey::Q
        );
        assert_eq!(selected.layout.base_label(HidKey::A), Some('a'));
    }

    #[test]
    fn auto_uses_the_first_layout_that_maps_every_required_label() {
        let german = local_test_keymap("de,ua", "", "");
        let selected = select(&german, AppLayoutChoice::Auto, &required()).unwrap();
        assert_eq!(selected.layout.name(), "German");
        assert_eq!(
            selected.layout.resolve_character('z').unwrap().key,
            HidKey::Y
        );
        assert_eq!(selected.layout.base_label(HidKey::Y), Some('z'));

        let french = local_test_keymap("fr,ua", "", "");
        let selected = select(&french, AppLayoutChoice::Auto, &required()).unwrap();
        assert_eq!(selected.layout.name(), "French");
        assert_eq!(
            selected.layout.resolve_character('a').unwrap().key,
            HidKey::Q
        );
        assert_eq!(
            selected.layout.resolve_character('q').unwrap().key,
            HidKey::A
        );
        assert!(selected.layout.matches_chord(
            &BTreeSet::new(),
            AppKey::Digit1,
            &BTreeSet::from([HidKey::Digit1, HidKey::LeftShift]),
        ));
        assert!(selected.layout.matches_chord(
            &BTreeSet::new(),
            AppKey::Digit1,
            &BTreeSet::from([HidKey::Digit1, HidKey::RightShift]),
        ));
        assert!(!selected.layout.matches_chord(
            &BTreeSet::new(),
            AppKey::Digit1,
            &BTreeSet::from([HidKey::Digit1]),
        ));
        assert_eq!(selected.layout.base_label(HidKey::A), Some('q'));
    }

    #[test]
    fn auto_falls_back_to_builtin_us_when_nothing_maps_all_labels() {
        let keymap = local_test_keymap("ua", "", "");
        let selected = select(&keymap, AppLayoutChoice::Auto, &required()).unwrap();
        assert_eq!(selected.layout.name(), "US (built-in)");
        assert!(selected.warning.is_some());
        assert_eq!(
            selected.layout.resolve_character('a').unwrap().key,
            HidKey::A
        );
        assert_eq!(selected.layout.base_label(HidKey::A), Some('a'));
    }

    #[test]
    fn builtin_us_maps_base_and_shifted_characters() {
        let us = AppLayout::us();
        let base = us.resolve_character('a').unwrap();
        assert_eq!(base.key, HidKey::A);
        assert!(base.modifiers.is_empty());

        let shifted = us.resolve_character('!').unwrap();
        assert_eq!(shifted.key, HidKey::Digit1);
        assert_eq!(shifted.modifiers, vec![HidKey::LeftShift]);
        let shifted_layout = AppLayout::builtin_us(&required_characters(Some('!'))).unwrap();
        assert_eq!(shifted_layout.direct.get(&'!').unwrap().len(), 2);

        assert_eq!(us.base_label(HidKey::Digit1), Some('1'));
        assert_eq!(us.resolve_character('ß'), None);
    }

    #[test]
    fn qwerty_detection_uses_mapping_not_names() {
        assert!(is_plain_qwerty(
            &local_test_keymap("us", "", "").layouts()[0]
        ));
        assert!(!is_plain_qwerty(
            &local_test_keymap("de", "", "").layouts()[0]
        ));
        assert!(!is_plain_qwerty(
            &local_test_keymap("fr", "", "").layouts()[0]
        ));
        assert!(!is_plain_qwerty(
            &local_test_keymap("us", "dvorak", "").layouts()[0]
        ));
        assert!(!is_plain_qwerty(
            &local_test_keymap("us", "colemak", "").layouts()[0]
        ));
    }

    #[test]
    fn explicit_layout_selection_and_fallback_warnings() {
        let keymap = local_test_keymap("us,de", "", "");
        let selected = select(
            &keymap,
            AppLayoutChoice::Named("German".into()),
            &required(),
        )
        .unwrap();
        assert_eq!(selected.warning, None);
        assert_eq!(selected.layout.name(), "German");
        assert_eq!(
            selected.layout.resolve_character('z').unwrap().key,
            HidKey::Y
        );

        let selected = select(
            &keymap,
            AppLayoutChoice::Named("Missing".into()),
            &required(),
        )
        .unwrap();
        assert_eq!(selected.layout.name(), "US (built-in)");
        assert!(selected.warning.unwrap().contains("not configured"));

        let ukrainian = local_test_keymap("ua", "", "");
        let selected = select(
            &ukrainian,
            AppLayoutChoice::Named("Ukrainian".into()),
            &required(),
        )
        .unwrap();
        assert_eq!(selected.layout.name(), "US (built-in)");
        assert!(selected.warning.unwrap().contains("cannot map"));
    }

    #[test]
    fn fallback_rejects_a_required_character_it_cannot_map() {
        let keymap = local_test_keymap("ua", "", "");
        let required = required_characters(Some('ß'));
        assert_eq!(
            select(&keymap, AppLayoutChoice::Auto, &required),
            Err(AppLayoutError::UnsupportedRequiredCharacter('ß'))
        );
    }

    #[test]
    fn layout_names_lists_configured_groups() {
        let keymap = local_test_keymap("us,ua", "", "");
        let names: Vec<_> = layout_names(&keymap).collect();
        assert_eq!(
            names,
            keymap
                .layouts()
                .iter()
                .map(Layout::name)
                .collect::<Vec<_>>()
        );
        assert!(names.iter().any(|name| name.contains("English")));
        assert!(names.iter().any(|name| name.contains("Ukrainian")));
    }
}
