//! A menu is display data. Key handling and choosing the next menu belong to
//! UI control logic; entries contain neither callbacks nor nested menus.

use std::io;

const MAX_ENTRIES: usize = 64;
const MAX_LABEL_CHARS: usize = 256;
const MAX_KEY_CHARS: usize = 32;

pub(super) struct Menu {
    pub(super) title: String,
    pub(super) entries: Vec<MenuEntry>,
}

pub(super) struct MenuEntry {
    /// Display text only; control logic owns the actual key binding.
    pub(super) key: String,
    pub(super) label: String,
}

impl Menu {
    pub(super) fn into_lines(self) -> io::Result<Vec<String>> {
        if self.entries.len() > MAX_ENTRIES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A menu supports at most 64 entries",
            ));
        }
        if self.title.is_empty() && self.entries.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "A menu needs a title or an entry; use None to hide it",
            ));
        }
        validate_label(&self.title, MAX_LABEL_CHARS, "title")?;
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

    fn menu(entries: &[(&str, &str)]) -> Menu {
        Menu {
            title: "Tools".into(),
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
