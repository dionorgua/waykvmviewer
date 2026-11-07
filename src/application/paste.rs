//! Clipboard planning and generated-input policy; device I/O stays with HID owners.

use super::{
    actions::{Action, ActionBinding, ActionMenu, Command, MenuItem, PasteRequestId},
    keyboard::Keyboard,
};
use crate::{
    hid_input::InputEvent,
    hid_key::HidKey,
    text_input::{MAX_TEXT_BYTES, TextError, TextKeymap, paste_characters},
};
use std::sync::Arc;

mod runner;
pub(super) use runner::{Outcome, Runner};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PasteMode {
    Text,
    SerialNumber,
}

#[derive(Debug, PartialEq)]
pub(crate) struct ClipboardText {
    pub(crate) text: String,
    pub(crate) keymap: Arc<str>,
    pub(crate) mode: PasteMode,
}

#[derive(Default)]
pub(super) struct Control {
    next_request: u64,
    pending: Option<Pending>,
}

struct Pending {
    request: PasteRequestId,
    text: String,
    keymap: TextKeymap,
    menu: Arc<ActionMenu>,
}

pub(super) struct Plan {
    pub(super) layout: String,
    pub(super) characters: usize,
    pub(super) events: Vec<InputEvent>,
}

// TextKeymap accepts at most 32 groups. Shortcuts are physical keys, independent
// of the host's active text layout, and exclude the private Scroll Lock prefix.
const CHOICES: [HidKey; 32] = [
    HidKey::Digit1,
    HidKey::Digit2,
    HidKey::Digit3,
    HidKey::Digit4,
    HidKey::Digit5,
    HidKey::Digit6,
    HidKey::Digit7,
    HidKey::Digit8,
    HidKey::Digit9,
    HidKey::Digit0,
    HidKey::A,
    HidKey::B,
    HidKey::C,
    HidKey::D,
    HidKey::E,
    HidKey::F,
    HidKey::G,
    HidKey::H,
    HidKey::I,
    HidKey::J,
    HidKey::K,
    HidKey::L,
    HidKey::M,
    HidKey::N,
    HidKey::O,
    HidKey::P,
    HidKey::Q,
    HidKey::R,
    HidKey::S,
    HidKey::T,
    HidKey::U,
    HidKey::V,
];

impl Control {
    pub(super) fn receive(
        &mut self,
        result: Result<ClipboardText, String>,
        keyboard: &mut Keyboard,
    ) {
        self.pending = None;
        if !keyboard.has_focus() {
            return;
        }
        self.next_request = self
            .next_request
            .checked_add(1)
            .expect("Internal paste request IDs exhausted");
        match result.and_then(|clipboard| prepare(clipboard, PasteRequestId(self.next_request))) {
            Ok(pending) => {
                keyboard.show_menu(Arc::clone(&pending.menu));
                self.pending = Some(pending);
            }
            Err(error) => {
                log::warn!("Cannot prepare paste: {error}");
                keyboard.show_menu(Arc::new(ActionMenu {
                    title: "Paste text".into(),
                    body: format!("{error}\n\nPress Esc to close."),
                    items: Vec::new(),
                }));
            }
        }
    }

    /// A dismissed/replaced menu releases its clipboard snapshot. Call after
    /// keyboard effects, so selecting a choice can consume it before cleanup.
    pub(super) fn discard_if_hidden(&mut self, keyboard: &Keyboard) {
        if self.pending.as_ref().is_some_and(|pending| {
            keyboard
                .menu()
                .is_none_or(|menu| !Arc::ptr_eq(&menu, &pending.menu))
        }) {
            self.pending = None;
        }
    }

    pub(super) fn confirm(&mut self, request: PasteRequestId, group: u32) -> Result<Plan, String> {
        if self
            .pending
            .as_ref()
            .is_none_or(|pending| pending.request != request)
        {
            return Err("Paste confirmation has expired".into());
        }
        let pending = self.pending.take().expect("Matching request checked above");
        let layout = pending
            .keymap
            .layouts()
            .iter()
            .find(|layout| layout.index() == group)
            .ok_or("Selected paste layout is unavailable")?;
        Ok(Plan {
            layout: layout.name().to_owned(),
            characters: paste_characters(&pending.text).count(),
            events: layout
                .events(&pending.text)
                .map_err(|error| error.to_string())?,
        })
    }
}

fn prepare(mut clipboard: ClipboardText, request: PasteRequestId) -> Result<Pending, String> {
    clipboard.text = preprocess(clipboard.text, clipboard.mode)?;
    if clipboard.text.is_empty() {
        return Err("Clipboard text is empty".into());
    }
    let keymap = TextKeymap::parse(&clipboard.keymap).map_err(|error| error.to_string())?;
    let layouts = keymap
        .matching_layouts(&clipboard.text)
        .map_err(|error| error.to_string())?;
    if layouts.is_empty() {
        return Err("No available layout can represent the entire clipboard text.".into());
    }
    let items = layouts
        .iter()
        .enumerate()
        .map(|(choice, layout)| {
            let name = if layout.name().is_empty() {
                "Unnamed layout"
            } else {
                layout.name()
            };
            // A keymap-supplied label must respect the existing menu text limits.
            let name: String = name
                .chars()
                .map(|ch| if ch.is_control() { '?' } else { ch })
                .take(200)
                .collect();
            MenuItem::Action(ActionBinding::new(
                [CHOICES[choice]],
                name,
                Action::Command(Command::ConfirmPaste {
                    request,
                    layout: layout.index(),
                }),
            ))
        })
        .collect();
    let menu = Arc::new(ActionMenu {
        title: match clipboard.mode {
            PasteMode::Text => "Paste text",
            PasteMode::SerialNumber => "Paste serial number",
        }.into(),
        body: "Make sure the target uses the selected layout:\nChoose a layout to confirm. Esc cancels.".into(),
        items,
    });
    Ok(Pending {
        request,
        text: clipboard.text,
        keymap,
        menu,
    })
}

fn preprocess(text: String, mode: PasteMode) -> Result<String, String> {
    if text.len() > MAX_TEXT_BYTES {
        return Err(TextError::TooLong.to_string());
    }
    if mode == PasteMode::Text {
        return Ok(text);
    }
    let mut serial = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            ' ' | '-' => {}
            '\n' | '\r' => return Err("Serial paste requires a single line.".into()),
            character if character.is_ascii_alphanumeric() => serial.push(character),
            _ => {
                return Err(
                    "Serial paste accepts only ASCII letters, digits, spaces and hyphens.".into(),
                );
            }
        }
    }
    if serial.is_empty() {
        return Err(
            "Serial paste has no letters or digits after removing spaces and hyphens.".into(),
        );
    }
    Ok(serial)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        application::keyboard::{Effect, KeyboardEvent, KeyboardId},
        hid_input::ButtonState::{Pressed, Released},
        text_input::TEST_KEYMAP,
    };
    use std::time::Instant;

    const KEYBOARD: KeyboardId = KeyboardId(1);

    fn clipboard(text: &str) -> ClipboardText {
        ClipboardText {
            text: text.into(),
            keymap: Arc::from(TEST_KEYMAP),
            mode: PasteMode::Text,
        }
    }

    fn focused() -> Keyboard {
        let mut keyboard = Keyboard::default();
        keyboard.handle(KeyboardEvent::Enter(KEYBOARD), Instant::now());
        keyboard
    }

    fn key(
        keyboard: &mut Keyboard,
        key: HidKey,
        state: crate::hid_input::ButtonState,
    ) -> Vec<Effect> {
        keyboard.handle(
            KeyboardEvent::Key {
                keyboard: KEYBOARD,
                key,
                state,
            },
            Instant::now(),
        )
    }

    #[test]
    fn serial_preprocessing_preserves_case_and_strips_only_spaces_and_hyphens() {
        for (text, expected) in [
            (" aB-12 Cd-34 ", "aB12Cd34"),
            ("4111 1111-1111 1111", "4111111111111111"),
        ] {
            assert_eq!(
                preprocess(text.into(), PasteMode::SerialNumber).unwrap(),
                expected
            );
        }
        let text = "a - b\r\n";
        assert_eq!(preprocess(text.into(), PasteMode::Text).unwrap(), text);
    }

    #[test]
    fn serial_mode_rejects_multiline_non_ascii_punctuation_and_separator_only_text() {
        for text in [
            "",
            " - -- ",
            "a\n",
            "a\r",
            "a\r\n",
            "a\tb",
            "AB_12",
            "AB/12",
            "AB.12",
            "AB+12",
            "AB–12",
            "AB\u{a0}12",
            "é12",
            "ф12",
        ] {
            let mut control = Control::default();
            let mut keyboard = focused();
            let mut snapshot = clipboard(text);
            snapshot.mode = PasteMode::SerialNumber;
            control.receive(Ok(snapshot), &mut keyboard);
            assert!(
                control.pending.is_none(),
                "Invalid serial input must not prepare a paste"
            );
            let menu = keyboard.menu().unwrap();
            assert!(menu.items.is_empty());
            assert!(menu.body.contains("Esc"));
        }
    }

    #[test]
    fn serial_mode_reuses_layout_confirmation_and_plans_only_normalized_input() {
        let mut control = Control::default();
        let mut keyboard = focused();
        let mut snapshot = clipboard(" a-a a ");
        snapshot.mode = PasteMode::SerialNumber;
        control.receive(Ok(snapshot), &mut keyboard);
        let pending = control.pending.as_ref().unwrap();
        assert_eq!(pending.text, "aaa");
        assert_eq!(pending.menu.title, "Paste serial number");
        assert_eq!(pending.menu.bindings().count(), 1);
        let request = pending.request;
        let plan = control.confirm(request, 0).unwrap();
        assert_eq!(plan.characters, 3);
        assert_eq!(
            plan.events,
            [
                InputEvent::Key {
                    key: HidKey::A,
                    state: Pressed
                },
                InputEvent::Key {
                    key: HidKey::A,
                    state: Released
                },
            ]
            .repeat(3)
        );
    }

    #[test]
    fn shows_only_matching_layouts_even_when_only_one_matches() {
        for (text, name, group) in [("a", "English", 0), ("ф", "Ukrainian", 1)] {
            let pending = prepare(clipboard(text), PasteRequestId(1)).unwrap();
            let bindings: Vec<_> = pending.menu.bindings().collect();
            assert_eq!(bindings.len(), 1);
            assert_eq!(bindings[0].name, name);
            assert_eq!(
                bindings[0].action,
                Action::Command(Command::ConfirmPaste {
                    request: PasteRequestId(1),
                    layout: group,
                })
            );
            assert!(pending.menu.body.contains("target uses"));
        }
        assert!(prepare(clipboard("aф"), PasteRequestId(1)).is_err());
    }

    #[test]
    fn every_matching_group_has_a_distinct_choice() {
        let clipboard = ClipboardText {
            text: "a".into(),
            keymap: Arc::from(TEST_KEYMAP.replace("Cyrillic_ef", "a")),
            mode: PasteMode::Text,
        };
        let pending = prepare(clipboard, PasteRequestId(1)).unwrap();
        let bindings: Vec<_> = pending.menu.bindings().collect();
        assert_eq!(bindings.len(), 2);
        for (binding, key, group) in [
            (bindings[0], HidKey::Digit1, 0),
            (bindings[1], HidKey::Digit2, 1),
        ] {
            assert_eq!(binding.keys, std::collections::BTreeSet::from([key]));
            assert_eq!(
                binding.action,
                Action::Command(Command::ConfirmPaste {
                    request: PasteRequestId(1),
                    layout: group,
                })
            );
        }
    }

    #[test]
    fn crlf_progress_counts_one_character_per_enter() {
        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard("a\r\na\ra\n")), &mut keyboard);
        let request = control.pending.as_ref().unwrap().request;
        let plan = control.confirm(request, 0).unwrap();
        assert_eq!(plan.characters, 6);
        assert_eq!(plan.events.len(), 12);
    }

    #[test]
    fn selecting_a_layout_builds_a_plan_from_the_original_snapshot() {
        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard("ф")), &mut keyboard);
        let effects = key(&mut keyboard, HidKey::Digit1, Pressed);
        let [Effect::Command(Command::ConfirmPaste { request, layout })] = effects.as_slice()
        else {
            panic!("Expected a paste confirmation, got {effects:?}");
        };
        assert!(keyboard.menu().is_none());
        let plan = control.confirm(*request, *layout).unwrap();
        assert_eq!(plan.layout, "Ukrainian");
        assert_eq!(plan.characters, 1);
        assert_eq!(
            plan.events,
            [
                InputEvent::Key {
                    key: HidKey::A,
                    state: Pressed
                },
                InputEvent::Key {
                    key: HidKey::A,
                    state: Released
                },
            ]
        );
        assert!(control.confirm(*request, *layout).is_err());
        assert!(key(&mut keyboard, HidKey::Digit1, Released).is_empty());
    }

    #[test]
    fn escape_focus_loss_and_menu_replacement_discard_pending_text() {
        for cancellation in 0..3 {
            let mut control = Control::default();
            let mut keyboard = focused();
            control.receive(Ok(clipboard("a")), &mut keyboard);
            let request = control.pending.as_ref().unwrap().request;
            match cancellation {
                0 => {
                    assert!(key(&mut keyboard, HidKey::Escape, Pressed).is_empty());
                }
                1 => {
                    keyboard.handle(KeyboardEvent::Leave(KEYBOARD), Instant::now());
                }
                _ => keyboard.show_menu(super::super::actions::main_menu()),
            }
            control.discard_if_hidden(&keyboard);
            assert!(control.pending.is_none());
            assert!(control.confirm(request, 0).is_err());
        }
    }

    #[test]
    fn stale_confirmation_cannot_consume_a_replacement_snapshot() {
        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard("a")), &mut keyboard);
        let old = control.pending.as_ref().unwrap().request;
        control.receive(Ok(clipboard("фф")), &mut keyboard);
        let current = control.pending.as_ref().unwrap().request;
        assert!(control.confirm(old, 0).is_err());
        assert_eq!(control.confirm(current, 1).unwrap().characters, 2);
    }

    #[test]
    fn empty_unsupported_and_failed_clipboard_requests_show_messages() {
        for result in [
            Ok(clipboard("")),
            Ok(clipboard("aф")),
            Err("Clipboard unavailable".into()),
        ] {
            let mut control = Control::default();
            let mut keyboard = focused();
            control.receive(result, &mut keyboard);
            assert!(control.pending.is_none());
            let menu = keyboard.menu().unwrap();
            assert!(menu.items.is_empty());
            assert!(menu.body.contains("Esc"));
        }
        let mut control = Control::default();
        let mut keyboard = Keyboard::default();
        control.receive(Ok(clipboard("a")), &mut keyboard);
        assert!(keyboard.menu().is_none());
    }
}
