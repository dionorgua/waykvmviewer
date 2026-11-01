//! A menu is display data. Key handling and choosing the next menu belong to
//! UI control logic; entries contain neither callbacks nor nested menus.

use crate::application::actions::ActionMenu;
use std::io;

const MAX_ENTRIES: usize = 64;
const MAX_BODY_LINES: usize = 32;
const MAX_LABEL_CHARS: usize = 256;
const MAX_KEY_CHARS: usize = MAX_LABEL_CHARS;

pub(super) struct Menu {
    pub(super) title: String,
    pub(super) body: String,
    pub(super) entries: Vec<MenuEntry>,
}

pub(super) struct MenuEntry {
    /// Display text only; control logic owns the actual key binding.
    pub(super) key: String,
    pub(super) label: String,
}

impl From<&ActionMenu> for Menu {
    fn from(menu: &ActionMenu) -> Self {
        Self {
            title: menu.title.clone(),
            body: menu.body.clone(),
            entries: menu
                .bindings
                .iter()
                .map(|binding| MenuEntry {
                    key: if binding.keys.is_empty() {
                        "Tap".into()
                    } else {
                        super::status::key_names(binding.keys.iter().copied(), "+")
                    },
                    label: binding.name.clone(),
                })
                .collect(),
        }
    }
}

impl Menu {
    pub(super) fn into_lines(self) -> io::Result<Vec<String>> {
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
            validate_label(line, MAX_LABEL_CHARS, "body line")?;
        }
        for entry in &self.entries {
            validate_label(&entry.key, MAX_KEY_CHARS, "key label")?;
            validate_label(&entry.label, MAX_LABEL_CHARS, "entry label")?;
        }
        let key_width = self
            .entries
            .iter()
            .map(|entry| entry.key.chars().count())
            .max()
            .unwrap_or(0);
        let mut lines = Vec::new();
        if !self.title.is_empty() {
            lines.push(self.title);
            if !body.is_empty() || !self.entries.is_empty() {
                lines.push(String::new());
            }
        }
        if !body.is_empty() {
            lines.extend(body.into_iter().map(str::to_owned));
            if !self.entries.is_empty() {
                lines.push(String::new());
            }
        }
        lines.extend(
            self.entries
                .into_iter()
                .map(|entry| format!("{:<key_width$}  {}", entry.key, entry.label)),
        );
        Ok(lines)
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

#[cfg(test)]
mod tests {
    use super::{MAX_ENTRIES, MAX_KEY_CHARS, MAX_LABEL_CHARS, Menu, MenuEntry};
    use std::io;

    #[test]
    fn menu_labels_are_generated_from_the_same_unordered_shortcuts_as_control() {
        use crate::{
            application::actions::{Action, ActionBinding, ActionMenu, Command},
            hid_key::HidKey,
        };
        let definition = ActionMenu {
            title: "Custom".into(),
            body: String::new(),
            bindings: vec![
                ActionBinding::new(
                    [HidKey::V, HidKey::LeftShift],
                    "Custom action",
                    Action::Command(Command::ToggleFullscreen),
                ),
                ActionBinding::new([], "Tap action", Action::Command(Command::ToggleInputMode)),
            ],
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
                .map(|(key, label)| MenuEntry {
                    key: (*key).into(),
                    label: (*label).into(),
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
    fn title_and_entries_are_independent() {
        assert_eq!(menu(&[]).into_lines().unwrap(), ["Tools"]);
        let mut without_title = menu(&[("Q", "Close")]);
        without_title.title.clear();
        assert_eq!(without_title.into_lines().unwrap(), ["Q  Close"]);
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
            bindings: Vec::new(),
        };
        assert_eq!(
            Menu::from(&definition).into_lines().unwrap(),
            ["Notice", "", "First", "Second"]
        );
        for body in [
            "Line\n".repeat(super::MAX_BODY_LINES + 1),
            "x".repeat(MAX_LABEL_CHARS + 1),
            "Text\twith tab".into(),
        ] {
            let mut invalid = menu(&[]);
            invalid.body = body;
            assert_eq!(
                invalid.into_lines().unwrap_err().kind(),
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
            .map(|_| MenuEntry {
                key: "A".into(),
                label: "Entry".into(),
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
