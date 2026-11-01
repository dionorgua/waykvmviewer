//! Shared shortcut definitions used by control and menu presentation.

use crate::hid_key::HidKey;
use std::{collections::BTreeSet, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Command(Command),
    ShowMenu(Arc<ActionMenu>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    ToggleFullscreen,
    ToggleInputMode,
    ToggleOsd,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionBinding {
    /// Exact unordered physical keys. The private prefix is not included.
    /// An empty set is the single-tap action, not a key-down shortcut.
    pub keys: BTreeSet<HidKey>,
    pub name: String,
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
            action,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionMenu {
    pub title: String,
    /// Optional multiline text displayed before the actions.
    pub body: String,
    pub bindings: Vec<ActionBinding>,
}

impl ActionMenu {
    pub(super) fn matching(&self, keys: &BTreeSet<HidKey>) -> Option<Action> {
        self.bindings
            .iter()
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
    // A small persistent submenu exercises the same action model; more settings
    // can be added here without changing shortcut recognition or rendering.
    let advanced = Arc::new(ActionMenu {
        title: "Advanced".into(),
        body: String::new(),
        bindings: vec![fullscreen.clone(), osd.clone()],
    });
    Arc::new(ActionMenu {
        title: "Controls".into(),
        body: String::new(),
        bindings: vec![
            ActionBinding::new(
                [],
                "Toggle ABS/REL mode",
                Action::Command(Command::ToggleInputMode),
            ),
            fullscreen,
            osd,
            ActionBinding::new([HidKey::A], "Advanced", Action::ShowMenu(advanced)),
        ],
    })
}
