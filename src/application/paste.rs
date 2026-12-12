//! Clipboard planning and generated-input policy; device I/O stays with HID owners.

use super::{
    actions::{Action, ActionBinding, ActionMenu, Command, MenuItem, PasteRequestId},
    keyboard::Keyboard,
    shortcut::AppKey,
};
use crate::{
    hid_input::InputEvent,
    text_input::{Layout, MAX_TEXT_BYTES, Replacement, TextError, TextKeymap},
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
    mode: PasteMode,
    menu: Arc<ActionMenu>,
}

pub(super) struct Plan {
    pub(super) layout: String,
    /// One event group per text character; groups are the cancellation unit and
    /// may contain more than a press/release pair for a composed character.
    pub(super) groups: Vec<Vec<InputEvent>>,
    /// Number of original characters replaced by a lossy-paste marker.
    pub(super) replaced: usize,
    /// Marker used for lossy paste, if any.
    pub(super) marker: Option<Replacement>,
}

impl Plan {
    pub(super) fn characters(&self) -> usize {
        self.groups.len()
    }
}

// TextKeymap accepts at most 32 groups. Shortcuts are physical keys, independent
// of the host's active text layout, and exclude the private Scroll Lock prefix.
const CHOICES: [AppKey; 32] = [
    AppKey::Digit1,
    AppKey::Digit2,
    AppKey::Digit3,
    AppKey::Digit4,
    AppKey::Digit5,
    AppKey::Digit6,
    AppKey::Digit7,
    AppKey::Digit8,
    AppKey::Digit9,
    AppKey::Digit0,
    AppKey::A,
    AppKey::B,
    AppKey::C,
    AppKey::D,
    AppKey::E,
    AppKey::F,
    AppKey::G,
    AppKey::H,
    AppKey::I,
    AppKey::J,
    AppKey::K,
    AppKey::L,
    AppKey::M,
    AppKey::N,
    AppKey::O,
    AppKey::P,
    AppKey::Q,
    AppKey::R,
    AppKey::S,
    AppKey::T,
    AppKey::U,
    AppKey::V,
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
                keyboard.show_menu(Arc::new(error_menu("Paste text", &error)));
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

    /// Replace the replacement-mode menu with layouts for `replacement`, sorted
    /// by fewest unsupported characters. The mode itself does not convert
    /// anything yet; the chosen layout decides which characters are missing.
    pub(super) fn select_replacement(
        &mut self,
        request: PasteRequestId,
        replacement: Replacement,
    ) -> Result<Arc<ActionMenu>, String> {
        let Some(pending) = self.pending.as_ref() else {
            return Err("Paste confirmation has expired".into());
        };
        if pending.request != request {
            return Err("Paste confirmation has expired".into());
        }
        let mode = pending.mode;
        let mut layouts = Vec::new();
        for layout in pending.keymap.layouts() {
            if layout.supports_replacement(replacement) {
                let (_, distinct) = layout
                    .missing_counts(&pending.text)
                    .map_err(|error| error.to_string())?;
                layouts.push((distinct, layout));
            }
        }
        if layouts.is_empty() {
            self.pending = None;
            return Ok(Arc::new(error_menu(
                title(mode),
                "No available layout can type the replacement marker.",
            )));
        }
        layouts.sort_by_key(|(distinct, layout)| (*distinct, layout.index()));
        let items = layouts
            .iter()
            .enumerate()
            .map(|(choice, (distinct, layout))| {
                MenuItem::Action(ActionBinding::new(
                    CHOICES[choice],
                    format!("{} — {distinct} unsupported", layout_label(layout)),
                    Action::Command(Command::ConfirmPaste {
                        request,
                        layout: layout.index(),
                        replacement: Some(replacement),
                    }),
                ))
            })
            .collect();
        let menu = Arc::new(ActionMenu {
            title: title(mode).into(),
            body: format!(
                "Replace unsupported characters with `{}`.\nEach occurrence is replaced. Make sure the target uses the selected layout. Esc cancels.",
                replacement.label()
            ),
            items,
        });
        if let Some(pending) = self.pending.as_mut() {
            pending.menu = Arc::clone(&menu);
        }
        Ok(menu)
    }

    pub(super) fn confirm(
        &mut self,
        request: PasteRequestId,
        group: u32,
        replacement: Option<Replacement>,
    ) -> Result<Plan, String> {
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
        let (text, replaced) = match replacement {
            Some(replacement) => {
                let (replaced, _) = layout
                    .missing_counts(&pending.text)
                    .map_err(|error| error.to_string())?;
                (
                    layout
                        .converted(&pending.text, replacement)
                        .map_err(|error| error.to_string())?,
                    replaced,
                )
            }
            None => (pending.text, 0),
        };
        Ok(Plan {
            layout: layout.name().to_owned(),
            groups: layout
                .character_events(&text)
                .map_err(|error| error.to_string())?,
            replaced,
            marker: replacement,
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
    let menu = if layouts.is_empty() {
        let items = [
            Replacement::Underscore,
            Replacement::Asterisk,
            Replacement::Codepoint,
            Replacement::UnicodeHex,
        ]
        .into_iter()
        .enumerate()
        .map(|(choice, replacement)| {
            MenuItem::Action(ActionBinding::new(
                CHOICES[choice],
                replacement.label(),
                Action::Command(Command::SelectPasteReplacement {
                    request,
                    replacement,
                }),
            ))
        })
        .collect();
        Arc::new(ActionMenu {
            title: title(clipboard.mode).into(),
            body: "No enabled layout can type the whole text.\nChoose how to substitute unsupported characters. Esc cancels.".into(),
            items,
        })
    } else {
        let items = layouts
            .iter()
            .enumerate()
            .map(|(choice, layout)| {
                MenuItem::Action(ActionBinding::new(
                    CHOICES[choice],
                    layout_label(layout),
                    Action::Command(Command::ConfirmPaste {
                        request,
                        layout: layout.index(),
                        replacement: None,
                    }),
                ))
            })
            .collect();
        Arc::new(ActionMenu {
            title: title(clipboard.mode).into(),
            body: "Make sure the target uses the selected layout:\nChoose a layout to confirm. Esc cancels.".into(),
            items,
        })
    };
    Ok(Pending {
        request,
        text: clipboard.text,
        keymap,
        mode: clipboard.mode,
        menu,
    })
}

fn title(mode: PasteMode) -> &'static str {
    match mode {
        PasteMode::Text => "Paste text",
        PasteMode::SerialNumber => "Paste serial number",
    }
}

/// A keymap-supplied label must respect the existing menu text limits.
fn layout_label(layout: &Layout) -> String {
    let name = if layout.name().is_empty() {
        "Unnamed layout"
    } else {
        layout.name()
    };
    name.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .take(200)
        .collect()
}

fn error_menu(title: &str, message: &str) -> ActionMenu {
    ActionMenu {
        title: title.into(),
        body: format!("{message}\n\nPress Esc to close."),
        items: Vec::new(),
    }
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
        application::{
            actions::Binding,
            keyboard::{Effect, KeyboardEvent, KeyboardId},
        },
        hid_input::ButtonState::{Pressed, Released},
        hid_key::HidKey,
        text_input::TEST_KEYMAP,
    };
    use std::time::Instant;

    const KEYBOARD: KeyboardId = KeyboardId(1);

    /// Two layouts that cannot type each other's script, but both can type `_`
    /// and `*`. Used to exercise the lossy-paste flow end to end.
    const LOSSY_KEYMAP: &str = r#"
xkb_keymap {
    xkb_keycodes "test" {
        minimum = 8; maximum = 255;
        <AC01> = 38;
        <AE11> = 20;
        <AE03> = 12;
    };
    xkb_types "test" {
        type "ONE_LEVEL" { modifiers = None; map[None] = Level1; };
    };
    xkb_compatibility "test" {};
    xkb_symbols "test" {
        name[Group1] = "English";
        name[Group2] = "Ukrainian";
        key <AC01> { type = "ONE_LEVEL", [ a ], [ Cyrillic_ef ] };
        key <AE11> { type = "ONE_LEVEL", [ underscore ] };
        key <AE03> { type = "ONE_LEVEL", [ asterisk ] };
    };
};
"#;

    fn clipboard(text: &str) -> ClipboardText {
        ClipboardText {
            text: text.into(),
            keymap: Arc::from(TEST_KEYMAP),
            mode: PasteMode::Text,
        }
    }

    fn clipboard_with(text: &str, keymap: &'static str) -> ClipboardText {
        ClipboardText {
            text: text.into(),
            keymap: Arc::from(keymap),
            mode: PasteMode::Text,
        }
    }

    fn press(key: HidKey) -> InputEvent {
        InputEvent::Key {
            key,
            state: Pressed,
        }
    }

    fn release(key: HidKey) -> InputEvent {
        InputEvent::Key {
            key,
            state: Released,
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
        let plan = control.confirm(request, 0, None).unwrap();
        assert_eq!(plan.characters(), 3);
        let press = vec![
            InputEvent::Key {
                key: HidKey::A,
                state: Pressed,
            },
            InputEvent::Key {
                key: HidKey::A,
                state: Released,
            },
        ];
        assert_eq!(plan.groups, [press.clone(), press.clone(), press]);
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
                    replacement: None,
                })
            );
            assert!(pending.menu.body.contains("target uses"));
        }
        let pending = prepare(clipboard("aф"), PasteRequestId(1)).unwrap();
        assert_eq!(pending.menu.bindings().count(), 4);
        assert!(pending.menu.body.contains("No enabled layout"));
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
            (bindings[0], AppKey::Digit1, 0),
            (bindings[1], AppKey::Digit2, 1),
        ] {
            assert_eq!(binding.shortcut, Binding::key(key));
            assert_eq!(
                binding.action,
                Action::Command(Command::ConfirmPaste {
                    request: PasteRequestId(1),
                    layout: group,
                    replacement: None,
                })
            );
        }
    }

    #[test]
    fn no_matching_layout_offers_replacement_modes() {
        let pending = prepare(clipboard_with("aф", LOSSY_KEYMAP), PasteRequestId(1)).unwrap();
        let bindings: Vec<_> = pending.menu.bindings().collect();
        assert_eq!(bindings.len(), 4);
        assert_eq!(bindings[0].name, "_");
        assert_eq!(bindings[1].name, "*");
        assert_eq!(bindings[2].name, "(?12345?)");
        assert_eq!(bindings[3].name, "<U+XXXX>");
        for (binding, key, replacement) in [
            (bindings[0], AppKey::Digit1, Replacement::Underscore),
            (bindings[1], AppKey::Digit2, Replacement::Asterisk),
            (bindings[2], AppKey::Digit3, Replacement::Codepoint),
            (bindings[3], AppKey::Digit4, Replacement::UnicodeHex),
        ] {
            assert_eq!(binding.shortcut, Binding::key(key));
            assert_eq!(
                binding.action,
                Action::Command(Command::SelectPasteReplacement {
                    request: PasteRequestId(1),
                    replacement,
                })
            );
        }
        assert!(pending.menu.body.contains("No enabled layout"));
    }

    #[test]
    fn selecting_replacement_lists_layouts_with_missing_counts() {
        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard_with("aф", LOSSY_KEYMAP)), &mut keyboard);
        let request = control.pending.as_ref().unwrap().request;
        let menu = control
            .select_replacement(request, Replacement::Underscore)
            .unwrap();
        keyboard.show_menu(menu);
        let pending = control.pending.as_ref().unwrap();
        let bindings: Vec<_> = pending.menu.bindings().collect();
        assert_eq!(bindings.len(), 2);
        assert_eq!(bindings[0].name, "English — 1 unsupported");
        assert_eq!(bindings[1].name, "Ukrainian — 1 unsupported");
        assert_eq!(
            bindings[0].action,
            Action::Command(Command::ConfirmPaste {
                request,
                layout: 0,
                replacement: Some(Replacement::Underscore),
            })
        );
        assert!(pending.menu.body.contains("Replace unsupported"));
        assert!(keyboard.menu().is_some());
    }

    #[test]
    fn layout_menu_counts_distinct_characters_but_plan_counts_occurrences() {
        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard_with("aфф", LOSSY_KEYMAP)), &mut keyboard);
        let request = control.pending.as_ref().unwrap().request;
        let menu = control
            .select_replacement(request, Replacement::Underscore)
            .unwrap();
        keyboard.show_menu(menu);
        let names: Vec<String> = control
            .pending
            .as_ref()
            .unwrap()
            .menu
            .bindings()
            .map(|binding| binding.name.clone())
            .collect();
        // English misses ф twice (one distinct char); Ukrainian misses a.
        assert_eq!(
            names,
            ["English — 1 unsupported", "Ukrainian — 1 unsupported"]
        );
        let plan = control
            .confirm(request, 0, Some(Replacement::Underscore))
            .unwrap();
        assert_eq!(plan.replaced, 2);
        assert_eq!(plan.characters(), 3);
    }

    #[test]
    fn confirm_lossy_paste_builds_replacement_strokes() {
        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard_with("aф", LOSSY_KEYMAP)), &mut keyboard);
        let request = control.pending.as_ref().unwrap().request;
        let menu = control
            .select_replacement(request, Replacement::Underscore)
            .unwrap();
        keyboard.show_menu(menu);
        let plan = control
            .confirm(request, 0, Some(Replacement::Underscore))
            .unwrap();
        assert_eq!(plan.layout, "English");
        assert_eq!(plan.replaced, 1);
        assert_eq!(plan.characters(), 2);
        assert_eq!(
            plan.groups,
            [
                vec![press(HidKey::A), release(HidKey::A)],
                vec![press(HidKey::Minus), release(HidKey::Minus)],
            ]
        );
    }

    #[test]
    fn codepoint_replacement_is_filtered_when_the_layout_cannot_type_it() {
        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard_with("aф", LOSSY_KEYMAP)), &mut keyboard);
        let request = control.pending.as_ref().unwrap().request;
        let menu = control
            .select_replacement(request, Replacement::Codepoint)
            .unwrap();
        assert!(control.pending.is_none());
        assert!(menu.items.is_empty());
        assert!(menu.body.contains("replacement marker"));
    }

    #[test]
    fn crlf_progress_counts_one_character_per_enter() {
        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard("a\r\na\ra\n")), &mut keyboard);
        let request = control.pending.as_ref().unwrap().request;
        let plan = control.confirm(request, 0, None).unwrap();
        assert_eq!(plan.characters(), 6);
        assert_eq!(plan.groups.len(), 6);
        assert_eq!(plan.groups.iter().map(Vec::len).sum::<usize>(), 12);
    }

    #[test]
    fn selecting_a_layout_builds_a_plan_from_the_original_snapshot() {
        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard("ф")), &mut keyboard);
        let effects = key(&mut keyboard, HidKey::Digit1, Pressed);
        let [
            Effect::Command(Command::ConfirmPaste {
                request,
                layout,
                replacement,
            }),
        ] = effects.as_slice()
        else {
            panic!("Expected a paste confirmation, got {effects:?}");
        };
        assert_eq!(*replacement, None);
        assert!(keyboard.menu().is_none());
        let plan = control.confirm(*request, *layout, *replacement).unwrap();
        assert_eq!(plan.layout, "Ukrainian");
        assert_eq!(plan.characters(), 1);
        assert_eq!(
            plan.groups,
            [vec![
                InputEvent::Key {
                    key: HidKey::A,
                    state: Pressed
                },
                InputEvent::Key {
                    key: HidKey::A,
                    state: Released
                },
            ]]
        );
        assert!(control.confirm(*request, *layout, *replacement).is_err());
        assert!(key(&mut keyboard, HidKey::Digit1, Released).is_empty());
    }

    #[test]
    fn escape_and_menu_replacement_discard_pending_text_but_focus_loss_keeps_it() {
        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard("a")), &mut keyboard);
        let request = control.pending.as_ref().unwrap().request;
        assert!(key(&mut keyboard, HidKey::Escape, Pressed).is_empty());
        control.discard_if_hidden(&keyboard);
        assert!(control.pending.is_none());
        assert!(control.confirm(request, 0, None).is_err());

        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard("a")), &mut keyboard);
        keyboard.handle(KeyboardEvent::Leave(KEYBOARD), Instant::now());
        control.discard_if_hidden(&keyboard);
        assert!(control.pending.is_some());

        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard("a")), &mut keyboard);
        let request = control.pending.as_ref().unwrap().request;
        keyboard.show_menu(super::super::actions::main_menu());
        control.discard_if_hidden(&keyboard);
        assert!(control.pending.is_none());
        assert!(control.confirm(request, 0, None).is_err());
    }

    #[test]
    fn stale_confirmation_cannot_consume_a_replacement_snapshot() {
        let mut control = Control::default();
        let mut keyboard = focused();
        control.receive(Ok(clipboard("a")), &mut keyboard);
        let old = control.pending.as_ref().unwrap().request;
        control.receive(Ok(clipboard("фф")), &mut keyboard);
        let current = control.pending.as_ref().unwrap().request;
        assert!(control.confirm(old, 0, None).is_err());
        assert_eq!(control.confirm(current, 1, None).unwrap().characters(), 2);
    }

    #[test]
    fn empty_and_failed_clipboard_requests_show_messages() {
        for result in [Ok(clipboard("")), Err("Clipboard unavailable".into())] {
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
