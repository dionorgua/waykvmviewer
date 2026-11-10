//! A menu is display data. Key handling and choosing the next menu belong to
//! UI control logic; entries contain neither callbacks nor nested menus.

use crate::application::actions::{ActionMenu, MenuItem};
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

pub(super) enum MenuEntry {
    Action(MenuAction),
    Separator,
    Text(String),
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
                .map(|item| match item {
                    MenuItem::Separator => MenuEntry::Separator,
                    MenuItem::Text(text) => MenuEntry::Text(text.clone()),
                    MenuItem::Action(binding) => MenuEntry::Action(MenuAction {
                        key: if binding.keys.is_empty() {
                            "Tap".into()
                        } else {
                            super::status::key_names(binding.keys.iter().copied(), "+")
                        },
                        label: binding.name.clone(),
                        checked: binding.checked,
                    }),
                })
                .collect(),
        }
    }
}

impl Menu {
    fn actions(&self) -> impl Iterator<Item = &MenuAction> {
        self.entries.iter().filter_map(|entry| match entry {
            MenuEntry::Action(action) => Some(action),
            MenuEntry::Separator | MenuEntry::Text(_) => None,
        })
    }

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
        for entry in self.actions() {
            validate_label(&entry.key, MAX_KEY_CHARS, "key label")?;
            validate_label(&entry.label, MAX_LABEL_CHARS, "entry label")?;
        }
        for entry in &self.entries {
            if let MenuEntry::Text(text) = entry {
                validate_label(text, MAX_LABEL_CHARS, "text row")?;
            }
        }
        let key_width = self
            .actions()
            .map(|entry| entry.key.chars().count())
            .max()
            .unwrap_or(0);
        let has_toggles = self.actions().any(|entry| entry.checked.is_some());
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
        lines.extend(self.entries.into_iter().map(|entry| match entry {
            MenuEntry::Separator => String::new(),
            MenuEntry::Text(text) => text,
            MenuEntry::Action(entry) if has_toggles => {
                let checkbox = match entry.checked {
                    Some(true) => "[x]",
                    Some(false) => "[ ]",
                    None => "   ",
                };
                format!("{:<key_width$}  {checkbox} {}", entry.key, entry.label)
            }
            MenuEntry::Action(entry) => {
                format!("{:<key_width$}  {}", entry.key, entry.label)
            }
        }));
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
    use super::{
        MAX_ENTRIES, MAX_KEY_CHARS, MAX_LABEL_CHARS, Menu, MenuAction, MenuEntry, MenuItem,
    };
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
            items: vec![
                ActionBinding::new(
                    [HidKey::V, HidKey::LeftShift],
                    "Custom action",
                    Action::Command(Command::ToggleFullscreen),
                ),
                ActionBinding::new([], "Tap action", Action::Command(Command::ToggleInputMode)),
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
        use crate::hid_key::HidKey;
        let mut definition = ActionMenu {
            title: "Options".into(),
            body: String::new(),
            items: vec![
                ActionBinding::new(
                    [HidKey::F],
                    "Fullscreen",
                    Action::Command(Command::ToggleFullscreen),
                ),
                ActionBinding::new(
                    [HidKey::O],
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
        use crate::hid_key::HidKey;
        let mut checked = ActionBinding::new(
            [HidKey::O],
            "Always show OSD",
            Action::Command(Command::ToggleOsd),
        );
        checked.checked = Some(true);
        let mut unchecked = ActionBinding::new(
            [HidKey::F],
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
            "x".repeat(MAX_LABEL_CHARS + 1),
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
