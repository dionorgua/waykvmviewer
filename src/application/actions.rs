//! Shared shortcut definitions used by control and menu presentation.

use super::geometry::AspectSelection;
use crate::hid_key::HidKey;
use std::{collections::BTreeSet, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Command(Command),
    ShowMenu(Arc<ActionMenu>),
    ArmPassthrough,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    ToggleFullscreen,
    ToggleInputMode,
    ToggleOsd,
    ToggleOsdDetails,
    ToggleInputSuspension,
    ToggleJiggler,
    ToggleLocalMouseCursor,
    ShowInformation,
    ShowScale,
    SetAspect(AspectSelection),
    ToggleScaleToAspect,
    PasteText,
    PasteSerialNumber,
    ConfirmPaste {
        request: PasteRequestId,
        layout: u32,
    },
}

/// Identifies the clipboard snapshot behind a paste confirmation menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasteRequestId(pub(crate) u64);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionBinding {
    /// Exact unordered physical keys. The private prefix is not included.
    /// An empty set is the single-tap action, not a key-down shortcut.
    pub keys: BTreeSet<HidKey>,
    pub name: String,
    /// Presentation state for a toggle; None is an ordinary action.
    pub checked: Option<bool>,
    pub action: Action,
}

impl ActionBinding {
    pub fn new(
        keys: impl IntoIterator<Item = HidKey>,
        name: impl Into<String>,
        action: Action,
    ) -> Self {
        Self {
            keys: keys.into_iter().collect(),
            name: name.into(),
            checked: None,
            action,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuItem {
    Action(ActionBinding),
    Separator,
    /// Read-only text, displayed without a shortcut or checkbox.
    Text(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionMenu {
    pub title: String,
    /// Optional multiline text displayed before the actions.
    pub body: String,
    pub items: Vec<MenuItem>,
}

impl ActionMenu {
    pub(super) fn with_checks(
        mut self: Arc<Self>,
        checked: impl Fn(&Action) -> Option<bool>,
    ) -> Arc<Self> {
        if self
            .bindings()
            .any(|binding| checked(&binding.action).is_some())
        {
            for binding in Arc::make_mut(&mut self).bindings_mut() {
                if let Some(value) = checked(&binding.action) {
                    binding.checked = Some(value);
                }
            }
        }
        self
    }

    pub(super) fn bindings(&self) -> impl Iterator<Item = &ActionBinding> {
        self.items.iter().filter_map(|item| match item {
            MenuItem::Action(binding) => Some(binding),
            MenuItem::Separator | MenuItem::Text(_) => None,
        })
    }

    pub(super) fn bindings_mut(&mut self) -> impl Iterator<Item = &mut ActionBinding> {
        self.items.iter_mut().filter_map(|item| match item {
            MenuItem::Action(binding) => Some(binding),
            MenuItem::Separator | MenuItem::Text(_) => None,
        })
    }

    pub(super) fn matching(&self, keys: &BTreeSet<HidKey>) -> Option<Action> {
        self.bindings()
            .find(|binding| binding.keys == *keys)
            .map(|binding| binding.action.clone())
    }
}

pub(super) fn main_menu() -> Arc<ActionMenu> {
    let fullscreen = ActionBinding::new(
        [HidKey::F],
        "Fullscreen",
        Action::Command(Command::ToggleFullscreen),
    );
    let osd = ActionBinding::new(
        [HidKey::O],
        "Always show OSD",
        Action::Command(Command::ToggleOsd),
    );
    let details = ActionBinding::new(
        [HidKey::D],
        "Show OSD details",
        Action::Command(Command::ToggleOsdDetails),
    );
    Arc::new(ActionMenu {
        title: "Controls".into(),
        body: String::new(),
        items: vec![
            MenuItem::Action(ActionBinding::new(
                [],
                "Toggle ABS/REL mode",
                Action::Command(Command::ToggleInputMode),
            )),
            MenuItem::Action(ActionBinding::new(
                [HidKey::Escape],
                "Send next key as is",
                Action::ArmPassthrough,
            )),
            MenuItem::Action(ActionBinding::new(
                [HidKey::I],
                "Information",
                Action::Command(Command::ShowInformation),
            )),
            MenuItem::Action(ActionBinding::new(
                [HidKey::S],
                "Scale",
                Action::Command(Command::ShowScale),
            )),
            MenuItem::Action(ActionBinding::new(
                [HidKey::V],
                "Paste text",
                Action::Command(Command::PasteText),
            )),
            MenuItem::Action(ActionBinding::new(
                [HidKey::LeftShift, HidKey::V],
                "Paste serial number",
                Action::Command(Command::PasteSerialNumber),
            )),
            MenuItem::Action(fullscreen),
            MenuItem::Separator,
            MenuItem::Action(ActionBinding::new(
                [HidKey::Z],
                "Suspend input",
                Action::Command(Command::ToggleInputSuspension),
            )),
            MenuItem::Action(ActionBinding::new(
                [HidKey::J],
                "Mouse jiggler",
                Action::Command(Command::ToggleJiggler),
            )),
            MenuItem::Separator,
            MenuItem::Action(osd),
            MenuItem::Action(details),
            MenuItem::Action(ActionBinding::new(
                [HidKey::C],
                "Show local mouse cursor",
                Action::Command(Command::ToggleLocalMouseCursor),
            )),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_action_rows_are_ignored_by_shortcut_matching_including_empty_tap() {
        let mut menu = ActionMenu {
            title: "Options".into(),
            body: String::new(),
            items: vec![MenuItem::Separator, MenuItem::Text("Details".into())],
        };
        assert_eq!(menu.matching(&BTreeSet::new()), None);
        assert_eq!(menu.matching(&BTreeSet::from([HidKey::O])), None);
        menu.items.push(MenuItem::Action(ActionBinding::new(
            [],
            "Tap",
            Action::Command(Command::ToggleInputMode),
        )));
        menu.items.push(MenuItem::Separator);
        menu.items.push(MenuItem::Action(ActionBinding::new(
            [HidKey::O],
            "OSD",
            Action::Command(Command::ToggleOsd),
        )));
        assert_eq!(
            menu.matching(&BTreeSet::new()),
            Some(Action::Command(Command::ToggleInputMode))
        );
        assert_eq!(
            menu.matching(&BTreeSet::from([HidKey::O])),
            Some(Action::Command(Command::ToggleOsd))
        );
    }
}
