//! A menu is display data. Key handling and choosing the next menu belong to
//! UI control logic; entries contain neither callbacks nor nested menus.

use super::text::Tone;
use crate::application::actions::{ActionMenu, MenuItem, MenuTone};
use std::io;

const MAX_ENTRIES: usize = 64;
const MAX_BODY_LINES: usize = 32;
const MAX_LABEL_CHARS: usize = 256;
/// Body text can carry owner-provided diagnostics without truncation.
const MAX_BODY_CHARS: usize = 4096;
const MAX_KEY_CHARS: usize = MAX_LABEL_CHARS;

pub(super) struct Menu {
    pub(super) title: String,
    pub(super) body: String,
    pub(super) entries: Vec<MenuEntry>,
}

pub(super) enum MenuEntry {
    Action(MenuAction),
    Separator,
    Text(String),
    TonedText { text: String, tone: Tone },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct StyledLine {
    pub(super) text: String,
    pub(super) tone: Tone,
}

pub(super) struct MenuAction {
    /// Display text only; control logic owns the actual key binding.
    pub(super) key: String,
    pub(super) label: String,
    pub(super) checked: Option<bool>,
}

impl From<&ActionMenu> for Menu {
    fn from(menu: &ActionMenu) -> Self {
        Self {
            title: menu.title.clone(),
            body: menu.body.clone(),
            entries: menu
                .items
                .iter()
                .filter_map(|item| match item {
                    MenuItem::Action(binding) if !binding.visible => None,
                    MenuItem::Separator => Some(MenuEntry::Separator),
                    MenuItem::Text(text) => Some(MenuEntry::Text(text.clone())),
                    MenuItem::TonedText { text, tone } => Some(MenuEntry::TonedText {
                        text: text.clone(),
                        tone: menu_tone(*tone),
                    }),
                    MenuItem::Action(binding) => Some(MenuEntry::Action(MenuAction {
                        key: binding.shortcut.label("+").unwrap_or_else(|| "Tap".into()),
                        label: binding.name.clone(),
                        checked: binding.checked,
                    })),
                })
                .collect(),
        }
    }
}

impl Menu {
    fn actions(&self) -> impl Iterator<Item = &MenuAction> {
        self.entries.iter().filter_map(|entry| match entry {
            MenuEntry::Action(action) => Some(action),
            MenuEntry::Separator | MenuEntry::Text(_) | MenuEntry::TonedText { .. } => None,
        })
    }

    pub(super) fn into_styled_lines(self) -> io::Result<Vec<StyledLine>> {
        if self.entries.len() > MAX_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A menu supports at most 64 entries",
            ));
        }
        if self.title.is_empty() && self.body.is_empty() && self.entries.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A menu needs a title, body, or entry; use None to hide it",
            ));
        }
        validate_label(&self.title, MAX_LABEL_CHARS, "title")?;
        let body: Vec<_> = self.body.lines().take(MAX_BODY_LINES + 1).collect();
        if body.len() > MAX_BODY_LINES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Menu body supports at most 32 lines",
            ));
        }
        for line in &body {
            validate_label(line, MAX_BODY_CHARS, "body line")?;
        }
        for entry in self.actions() {
            validate_label(&entry.key, MAX_KEY_CHARS, "key label")?;
            validate_label(&entry.label, MAX_LABEL_CHARS, "entry label")?;
        }
        for entry in &self.entries {
            match entry {
                MenuEntry::Text(text) => validate_label(text, MAX_LABEL_CHARS, "text row")?,
                MenuEntry::TonedText { text, .. } => {
                    validate_label(text, MAX_BODY_CHARS, "toned text row")?
                }
                MenuEntry::Action(_) | MenuEntry::Separator => {}
            }
        }
        let key_width = self
            .actions()
            .map(|entry| entry.key.chars().count())
            .max()
            .unwrap_or(0);
        let has_toggles = self.actions().any(|entry| entry.checked.is_some());
        let text = |text: String| StyledLine {
            text,
            tone: Tone::Text,
        };
        let mut lines = Vec::new();
        if !self.title.is_empty() {
            lines.push(text(self.title));
            if !body.is_empty() || !self.entries.is_empty() {
                lines.push(text(String::new()));
            }
        }
        if !body.is_empty() {
            lines.extend(body.into_iter().map(|line| text(line.to_owned())));
            if !self.entries.is_empty() {
                lines.push(text(String::new()));
            }
        }
        lines.extend(self.entries.into_iter().map(|entry| match entry {
            MenuEntry::Separator => text(String::new()),
            MenuEntry::Text(text_value) => text(text_value),
            MenuEntry::TonedText {
                text: text_value,
                tone,
            } => StyledLine {
                text: text_value,
                tone,
            },
            MenuEntry::Action(entry) if has_toggles => {
                let checkbox = match entry.checked {
                    Some(true) => "[x]",
                    Some(false) => "[ ]",
                    None => "   ",
                };
                text(format!(
                    "{:<key_width$}  {checkbox} {}",
                    entry.key, entry.label
                ))
            }
            MenuEntry::Action(entry) => text(format!("{:<key_width$}  {}", entry.key, entry.label)),
        }));
        Ok(lines)
    }

    #[cfg(test)]
    pub(super) fn into_lines(self) -> io::Result<Vec<String>> {
        Ok(self
            .into_styled_lines()?
            .into_iter()
            .map(|line| line.text)
            .collect())
    }
}

fn validate_label(value: &str, max_chars: usize, role: &str) -> io::Result<()> {
    if value.chars().count() > max_chars || value.chars().any(char::is_control) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Menu {role} must be a single line of at most {max_chars} printable characters"
            ),
        ));
    }
    Ok(())
}

fn menu_tone(tone: MenuTone) -> Tone {
    match tone {
        MenuTone::Text => Tone::Text,
        MenuTone::Good => Tone::Good,
        MenuTone::Attention => Tone::Attention,
        MenuTone::Unavailable => Tone::Unavailable,
        MenuTone::Unsupported => Tone::Unsupported,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_BODY_CHARS, MAX_ENTRIES, MAX_KEY_CHARS, MAX_LABEL_CHARS, Menu, MenuAction, MenuEntry,
        MenuItem,
    };
    use crate::application::actions::MenuTone;
    use crate::ui::text::Tone;
    use std::io;

    #[test]
    fn toned_text_rows_allow_body_sized_lines() {
        use crate::application::actions::ActionMenu;
        let definition = ActionMenu {
            title: "Status".into(),
            body: String::new(),
            items: vec![MenuItem::TonedText {
                text: "x".repeat(MAX_LABEL_CHARS + 1),
                tone: MenuTone::Text,
            }],
        };
        assert!(Menu::from(&definition).into_styled_lines().is_ok());
    }

    #[test]
    fn toned_text_rows_keep_whole_line_color() {
        use crate::application::actions::ActionMenu;
        let definition = ActionMenu {
            title: "Status".into(),
            body: String::new(),
            items: vec![
                MenuItem::TonedText {
                    text: "OK row".into(),
                    tone: MenuTone::Good,
                },
                MenuItem::Text("detail".into()),
                MenuItem::TonedText {
                    text: "FAIL row".into(),
                    tone: MenuTone::Unavailable,
                },
            ],
        };
        let lines = Menu::from(&definition).into_styled_lines().unwrap();
        assert_eq!(lines[0].text, "Status");
        assert_eq!(lines[0].tone, Tone::Text);
        assert_eq!(lines[1].text, "");
        assert_eq!(lines[1].tone, Tone::Text);
        assert_eq!(lines[2].text, "OK row");
        assert_eq!(lines[2].tone, Tone::Good);
        assert_eq!(lines[3].text, "detail");
        assert_eq!(lines[3].tone, Tone::Text);
        assert_eq!(lines[4].text, "FAIL row");
        assert_eq!(lines[4].tone, Tone::Unavailable);
    }

    #[test]
    fn menu_labels_are_generated_from_the_same_unordered_shortcuts_as_control() {
        use crate::{
            application::actions::{Action, ActionBinding, ActionMenu, Command},
            application::shortcut::AppKey,
        };
        let definition = ActionMenu {
            title: "Custom".into(),
            body: String::new(),
            items: vec![
                ActionBinding::chord(
                    [AppKey::LeftShift],
                    AppKey::V,
                    "Custom action",
                    Action::Command(Command::ToggleFullscreen),
                ),
                ActionBinding::tap("Tap action", Action::Command(Command::ToggleInputMode)),
            ]
            .into_iter()
            .map(MenuItem::Action)
            .collect(),
        };
        assert_eq!(
            Menu::from(&definition).into_lines().unwrap(),
            [
                "Custom",
                "",
                "LShift+V  Custom action",
                "Tap       Tap action"
            ]
        );
    }

    fn menu(entries: &[(&str, &str)]) -> Menu {
        Menu {
            title: "Tools".into(),
            body: String::new(),
            entries: entries
                .iter()
                .map(|(key, label)| {
                    MenuEntry::Action(MenuAction {
                        key: (*key).into(),
                        label: (*label).into(),
                        checked: None,
                    })
                })
                .collect(),
        }
    }

    #[test]
    fn generated_entries_keep_their_order_and_align_to_the_longest_key_label() {
        assert_eq!(
            menu(&[
                ("Ctrl+F", "Record"),
                ("Esc", "Return"),
                ("1", "First preset")
            ])
            .into_lines()
            .unwrap(),
            [
                "Tools",
                "",
                "Ctrl+F  Record",
                "Esc     Return",
                "1       First preset"
            ]
        );
    }

    #[test]
    fn toggles_share_an_aligned_column_with_ordinary_actions() {
        use crate::application::actions::{Action, ActionBinding, ActionMenu, Command};
        use crate::application::shortcut::AppKey;
        let mut definition = ActionMenu {
            title: "Options".into(),
            body: String::new(),
            items: vec![
                ActionBinding::new(
                    AppKey::F,
                    "Fullscreen",
                    Action::Command(Command::ToggleFullscreen),
                ),
                ActionBinding::new(
                    AppKey::O,
                    "Always show OSD",
                    Action::Command(Command::ToggleOsd),
                ),
            ]
            .into_iter()
            .map(MenuItem::Action)
            .collect(),
        };
        for (checked, expected) in [
            (false, "O  [ ] Always show OSD"),
            (true, "O  [x] Always show OSD"),
        ] {
            let MenuItem::Action(binding) = &mut definition.items[1] else {
                panic!("Expected toggle action");
            };
            binding.checked = Some(checked);
            assert_eq!(
                Menu::from(&definition).into_lines().unwrap(),
                ["Options", "", "F      Fullscreen", expected]
            );
        }
    }

    #[test]
    fn title_and_entries_are_independent() {
        assert_eq!(menu(&[]).into_lines().unwrap(), ["Tools"]);
        let mut without_title = menu(&[("Q", "Close")]);
        without_title.title.clear();
        assert_eq!(without_title.into_lines().unwrap(), ["Q  Close"]);
    }

    #[test]
    fn separators_and_text_rows_preserve_toggle_alignment() {
        use crate::application::actions::{Action, ActionBinding, Command};
        use crate::application::shortcut::AppKey;
        let mut checked = ActionBinding::new(
            AppKey::O,
            "Always show OSD",
            Action::Command(Command::ToggleOsd),
        );
        checked.checked = Some(true);
        let mut unchecked = ActionBinding::new(
            AppKey::F,
            "Other option",
            Action::Command(Command::ToggleFullscreen),
        );
        unchecked.checked = Some(false);
        let definition = crate::application::actions::ActionMenu {
            title: "Options".into(),
            body: String::new(),
            items: vec![
                MenuItem::Action(checked),
                MenuItem::Separator,
                MenuItem::Action(unchecked),
                MenuItem::Separator,
                MenuItem::Text("Source image   : 1920x1080 px".into()),
            ],
        };
        assert_eq!(
            Menu::from(&definition).into_lines().unwrap(),
            [
                "Options",
                "",
                "O  [x] Always show OSD",
                "",
                "F  [ ] Other option",
                "",
                "Source image   : 1920x1080 px"
            ]
        );
        let mut plain = menu(&[("F", "Fullscreen"), ("A", "Other")]);
        plain.entries.insert(1, MenuEntry::Separator);
        assert_eq!(
            plain.into_lines().unwrap(),
            ["Tools", "", "F  Fullscreen", "", "A  Other"]
        );
    }

    #[test]
    fn body_precedes_actions_and_can_be_the_only_content() {
        let mut with_actions = menu(&[("Y", "Confirm"), ("N", "Cancel")]);
        with_actions.body = "First line\nSecond line".into();
        assert_eq!(
            with_actions.into_lines().unwrap(),
            [
                "Tools",
                "",
                "First line",
                "Second line",
                "",
                "Y  Confirm",
                "N  Cancel"
            ]
        );
        let mut message = menu(&[]);
        message.body = "Message\n\nPress Scroll Lock to dismiss.".into();
        assert_eq!(
            message.into_lines().unwrap(),
            ["Tools", "", "Message", "", "Press Scroll Lock to dismiss."]
        );
        let mut body_only = menu(&[]);
        body_only.title.clear();
        body_only.body = "Message".into();
        assert_eq!(body_only.into_lines().unwrap(), ["Message"]);
    }

    #[test]
    fn body_preserves_text_from_action_menu_and_bounds_each_line_and_line_count() {
        use crate::application::actions::ActionMenu;
        let definition = ActionMenu {
            title: "Notice".into(),
            body: "First\nSecond".into(),
            items: Vec::new(),
        };
        assert_eq!(
            Menu::from(&definition).into_lines().unwrap(),
            ["Notice", "", "First", "Second"]
        );
        for body in [
            "Line\n".repeat(super::MAX_BODY_LINES + 1),
            "x".repeat(MAX_BODY_CHARS + 1),
            "Text\twith tab".into(),
        ] {
            let mut invalid = menu(&[]);
            invalid.body = body.clone();
            assert_eq!(
                invalid.into_lines().unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            let mut invalid_text = menu(&[]);
            invalid_text.entries.push(MenuEntry::Text(body));
            assert_eq!(
                invalid_text.into_lines().unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn rejects_empty_menus_control_characters_and_excessive_input() {
        let mut empty = menu(&[]);
        empty.title.clear();
        let mut too_many = menu(&[]);
        too_many.entries = (0..=MAX_ENTRIES)
            .map(|_| {
                MenuEntry::Action(MenuAction {
                    key: "A".into(),
                    label: "Entry".into(),
                    checked: None,
                })
            })
            .collect();
        for invalid in [
            empty,
            too_many,
            menu(&[("A\nB", "Entry")]),
            menu(&[("A", "Two\nlines")]),
            menu(&[(&"A".repeat(MAX_KEY_CHARS + 1), "Entry")]),
            menu(&[("A", &"x".repeat(MAX_LABEL_CHARS + 1))]),
        ] {
            assert_eq!(
                invalid.into_lines().unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
        let mut invalid_title = menu(&[]);
        invalid_title.title = "Title\ttext".into();
        assert_eq!(
            invalid_title.into_lines().unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );
    }
}
