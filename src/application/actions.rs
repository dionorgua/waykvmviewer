//! Shared shortcut definitions used by control and menu presentation.

use super::{
    app_layout::AppLayout,
    geometry::AspectSelection,
    shortcut::{AppKey, key_names},
};
use crate::{hid_key::HidKey, text_input::Replacement};
use std::{collections::BTreeSet, sync::Arc};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    Command(Command),
    ShowMenu(Arc<ActionMenu>),
    ArmPassthrough,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PanStep {
    Normal,
    Ctrl,
    CtrlShift,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    ToggleFullscreen,
    TakeScreenshot,
    TakeRegionScreenshot,
    SaveAreaScreenshot,
    CopyAreaImage,
    StartAreaOcr,
    ToggleOcrLanguage(String),
    OcrNextPage,
    OcrPreviousPage,
    ConfirmOcr,
    OpenOcrLanguagesHelp,
    ToggleInputMode,
    ToggleOsd,
    ToggleOsdDetails,
    ToggleInputSuspension,
    ToggleJiggler,
    ToggleAudioPause,
    ToggleLocalMouseCursor,
    ShowInformation,
    OpenPermissionsGuide,
    ShowScale,
    ShowMouse,
    ShowZoom,
    ZoomIn,
    ZoomOut,
    ScrollLeft(PanStep),
    ScrollRight(PanStep),
    ScrollUp(PanStep),
    ScrollDown(PanStep),
    ZoomToFit,
    ToggleZoomFit,
    ShowReset,
    ResetVideo,
    ResetHid,
    ResetAudio,
    ResetScaler,
    SetAspect(AspectSelection),
    ToggleScaleToAspect,
    ToggleMouseAutoScale,
    SetMouseSensitivity(u8),
    ToggleWin98Workaround,
    PasteText,
    PasteSerialNumber,
    ConfirmPaste {
        request: PasteRequestId,
        layout: u32,
        replacement: Option<Replacement>,
    },
    SelectPasteReplacement {
        request: PasteRequestId,
        replacement: Replacement,
    },
}

/// Identifies the clipboard snapshot behind a paste confirmation menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PasteRequestId(pub(crate) u64);

/// One local shortcut: a tap, or one key with optional explicit modifiers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Binding {
    Tap,
    Chord {
        /// Explicitly sided/named modifiers, such as `LShift`.
        modifiers: BTreeSet<AppKey>,
        /// One character or named key. The private prefix is not included.
        key: AppKey,
    },
}

impl Binding {
    pub(crate) fn key(key: AppKey) -> Self {
        Self::Chord {
            modifiers: BTreeSet::new(),
            key,
        }
    }

    pub(crate) fn chord(modifiers: impl IntoIterator<Item = AppKey>, key: AppKey) -> Self {
        Self::Chord {
            modifiers: modifiers.into_iter().collect(),
            key,
        }
    }

    fn matches(&self, held: &BTreeSet<HidKey>, layout: &AppLayout) -> bool {
        match self {
            Self::Tap => held.is_empty(),
            Self::Chord { modifiers, key } => layout.matches_chord(modifiers, *key, held),
        }
    }

    /// Menu label, or `None` for the tap action.
    pub(crate) fn label(&self, separator: &str) -> Option<String> {
        match self {
            Self::Tap => None,
            Self::Chord { modifiers, key } => Some(key_names(
                modifiers.iter().copied().chain(std::iter::once(*key)),
                separator,
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActionBinding {
    pub(crate) shortcut: Binding,
    pub name: String,
    /// Presentation state for a toggle; None is an ordinary action.
    pub checked: Option<bool>,
    pub action: Action,
    /// Hidden bindings participate in shortcut matching but are not menu rows.
    pub(crate) visible: bool,
}

impl ActionBinding {
    pub(crate) fn new(key: AppKey, name: impl Into<String>, action: Action) -> Self {
        Self::with(Binding::key(key), name, action)
    }

    pub(crate) fn chord(
        modifiers: impl IntoIterator<Item = AppKey>,
        key: AppKey,
        name: impl Into<String>,
        action: Action,
    ) -> Self {
        Self::with(Binding::chord(modifiers, key), name, action)
    }

    pub(crate) fn tap(name: impl Into<String>, action: Action) -> Self {
        Self::with(Binding::Tap, name, action)
    }

    fn with(shortcut: Binding, name: impl Into<String>, action: Action) -> Self {
        Self {
            shortcut,
            name: name.into(),
            checked: None,
            action,
            visible: true,
        }
    }

    pub(crate) fn hidden(mut self) -> Self {
        self.visible = false;
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MenuItem {
    Action(ActionBinding),
    Separator,
    /// Read-only text, displayed without a shortcut or checkbox.
    Text(String),
    /// Read-only text with a whole-line presentation tone.
    TonedText {
        text: String,
        tone: MenuTone,
    },
}

/// Whole-line menu color. There is no inline span coloring.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MenuTone {
    #[default]
    Text,
    Good,
    Attention,
    Unavailable,
    Unsupported,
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
            MenuItem::Separator | MenuItem::Text(_) | MenuItem::TonedText { .. } => None,
        })
    }

    pub(super) fn bindings_mut(&mut self) -> impl Iterator<Item = &mut ActionBinding> {
        self.items.iter_mut().filter_map(|item| match item {
            MenuItem::Action(binding) => Some(binding),
            MenuItem::Separator | MenuItem::Text(_) | MenuItem::TonedText { .. } => None,
        })
    }

    pub(super) fn matching(&self, held: &BTreeSet<HidKey>, layout: &AppLayout) -> Option<Action> {
        self.bindings()
            .find(|binding| binding.shortcut.matches(held, layout))
            .map(|binding| binding.action.clone())
    }
}

pub(super) fn main_menu() -> Arc<ActionMenu> {
    Arc::new(ActionMenu {
        title: "Controls".into(),
        body: String::new(),
        items: vec![
            MenuItem::Action(ActionBinding::tap(
                "Toggle ABS/REL mode",
                Action::Command(Command::ToggleInputMode),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::F,
                "Fullscreen",
                Action::Command(Command::ToggleFullscreen),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::V,
                "Paste text",
                Action::Command(Command::PasteText),
            )),
            MenuItem::Action(ActionBinding::chord(
                [AppKey::LeftShift],
                AppKey::V,
                "Paste serial number",
                Action::Command(Command::PasteSerialNumber),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::I,
                "Information",
                Action::Command(Command::ShowInformation),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::C,
                "Capture",
                Action::ShowMenu(capture_menu()),
            )),
            MenuItem::Separator,
            MenuItem::Action(ActionBinding::new(
                AppKey::Z,
                "Zoom",
                Action::Command(Command::ShowZoom),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::O,
                "Options",
                Action::ShowMenu(options_menu()),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::R,
                "Reset",
                Action::Command(Command::ShowReset),
            )),
            MenuItem::Separator,
            MenuItem::Action(ActionBinding::new(
                AppKey::Escape,
                "Send next key as is",
                Action::ArmPassthrough,
            )),
        ],
    })
}

pub(super) fn capture_menu() -> Arc<ActionMenu> {
    Arc::new(ActionMenu {
        title: "Capture".into(),
        body: String::new(),
        items: vec![
            MenuItem::Action(ActionBinding::new(
                AppKey::S,
                "Save screenshot",
                Action::Command(Command::TakeScreenshot),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::A,
                "Save area screenshot",
                Action::Command(Command::TakeRegionScreenshot),
            )),
        ],
    })
}

pub(super) fn area_action_menu() -> Arc<ActionMenu> {
    Arc::new(ActionMenu {
        title: "Area".into(),
        body: String::new(),
        items: vec![
            MenuItem::Action(ActionBinding::new(
                AppKey::S,
                "Save to file",
                Action::Command(Command::SaveAreaScreenshot),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::I,
                "Copy as image",
                Action::Command(Command::CopyAreaImage),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::T,
                "Copy text (OCR)",
                Action::Command(Command::StartAreaOcr),
            )),
        ],
    })
}

#[derive(Clone, Copy)]
enum PanDirection {
    Left,
    Right,
    Up,
    Down,
}

impl PanDirection {
    fn command(self, step: PanStep) -> Command {
        match self {
            Self::Left => Command::ScrollLeft(step),
            Self::Right => Command::ScrollRight(step),
            Self::Up => Command::ScrollUp(step),
            Self::Down => Command::ScrollDown(step),
        }
    }
}

fn push_zoom_pan(items: &mut Vec<MenuItem>, key: AppKey, label: &str, direction: PanDirection) {
    items.push(MenuItem::Action(ActionBinding::new(
        key,
        label,
        Action::Command(direction.command(PanStep::Normal)),
    )));
    let ctrl_combinations: [[AppKey; 1]; 2] = [[AppKey::LeftCtrl], [AppKey::RightCtrl]];
    for modifiers in ctrl_combinations {
        items.push(MenuItem::Action(
            ActionBinding::chord(
                modifiers,
                key,
                label,
                Action::Command(direction.command(PanStep::Ctrl)),
            )
            .hidden(),
        ));
    }
    for modifiers in [
        [AppKey::LeftCtrl, AppKey::LeftShift],
        [AppKey::LeftCtrl, AppKey::RightShift],
        [AppKey::RightCtrl, AppKey::LeftShift],
        [AppKey::RightCtrl, AppKey::RightShift],
    ] {
        items.push(MenuItem::Action(
            ActionBinding::chord(
                modifiers,
                key,
                label,
                Action::Command(direction.command(PanStep::CtrlShift)),
            )
            .hidden(),
        ));
    }
}

pub(super) fn zoom_menu() -> ActionMenu {
    let mut items = vec![
        MenuItem::Action(ActionBinding::new(
            AppKey::Equal,
            "Zoom in",
            Action::Command(Command::ZoomIn),
        )),
        MenuItem::Action(ActionBinding::new(
            AppKey::Minus,
            "Zoom out",
            Action::Command(Command::ZoomOut),
        )),
        MenuItem::Separator,
    ];
    push_zoom_pan(&mut items, AppKey::Left, "Scroll left", PanDirection::Left);
    push_zoom_pan(
        &mut items,
        AppKey::Right,
        "Scroll right",
        PanDirection::Right,
    );
    push_zoom_pan(&mut items, AppKey::Up, "Scroll up", PanDirection::Up);
    push_zoom_pan(&mut items, AppKey::Down, "Scroll down", PanDirection::Down);
    items.extend([
        MenuItem::Separator,
        MenuItem::Action(ActionBinding::new(
            AppKey::F,
            "Fit",
            Action::Command(Command::ZoomToFit),
        )),
        MenuItem::Action(ActionBinding::new(
            AppKey::T,
            "Toggle fit / last zoom",
            Action::Command(Command::ToggleZoomFit),
        )),
    ]);
    ActionMenu {
        title: "Zoom".into(),
        body: String::new(),
        items,
    }
}

pub(super) fn options_menu() -> Arc<ActionMenu> {
    Arc::new(ActionMenu {
        title: "Options".into(),
        body: String::new(),
        items: vec![
            MenuItem::Action(ActionBinding::new(
                AppKey::S,
                "Scale",
                Action::Command(Command::ShowScale),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::M,
                "Mouse",
                Action::Command(Command::ShowMouse),
            )),
            MenuItem::Separator,
            MenuItem::Action(ActionBinding::new(
                AppKey::O,
                "Always show OSD",
                Action::Command(Command::ToggleOsd),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::D,
                "Show OSD details",
                Action::Command(Command::ToggleOsdDetails),
            )),
            MenuItem::Separator,
            MenuItem::Action(ActionBinding::new(
                AppKey::Z,
                "Suspend input",
                Action::Command(Command::ToggleInputSuspension),
            )),
            MenuItem::Action(ActionBinding::new(
                AppKey::P,
                "Pause audio",
                Action::Command(Command::ToggleAudioPause),
            )),
        ],
    })
}

pub(super) fn reset_menu(scaler_connected: bool) -> Arc<ActionMenu> {
    let mut items = vec![
        MenuItem::Action(ActionBinding::new(
            AppKey::V,
            "Reset Video",
            Action::Command(Command::ResetVideo),
        )),
        MenuItem::Action(ActionBinding::new(
            AppKey::H,
            "Reset HID",
            Action::Command(Command::ResetHid),
        )),
        MenuItem::Action(ActionBinding::new(
            AppKey::A,
            "Reset Audio",
            Action::Command(Command::ResetAudio),
        )),
    ];
    if scaler_connected {
        items.push(MenuItem::Action(ActionBinding::new(
            AppKey::S,
            "Reset Scaler",
            Action::Command(Command::ResetScaler),
        )));
    }
    Arc::new(ActionMenu {
        title: "Reset".into(),
        body: String::new(),
        items,
    })
}

pub(super) fn has_reset_scaler(menu: &ActionMenu) -> bool {
    menu.bindings()
        .any(|binding| binding.action == Action::Command(Command::ResetScaler))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_menu_lists_video_hid_audio_and_only_lists_scaler_when_connected() {
        let without_scaler = reset_menu(false);
        assert_eq!(without_scaler.title, "Reset");
        assert_eq!(
            without_scaler
                .bindings()
                .map(|binding| (
                    binding.shortcut.clone(),
                    binding.name.as_str(),
                    binding.action.clone(),
                ))
                .collect::<Vec<_>>(),
            [
                (
                    Binding::key(AppKey::V),
                    "Reset Video",
                    Action::Command(Command::ResetVideo)
                ),
                (
                    Binding::key(AppKey::H),
                    "Reset HID",
                    Action::Command(Command::ResetHid)
                ),
                (
                    Binding::key(AppKey::A),
                    "Reset Audio",
                    Action::Command(Command::ResetAudio)
                ),
            ]
        );

        let with_scaler = reset_menu(true);
        assert_eq!(
            with_scaler
                .bindings()
                .map(|binding| (
                    binding.shortcut.clone(),
                    binding.name.as_str(),
                    binding.action.clone(),
                ))
                .collect::<Vec<_>>(),
            [
                (
                    Binding::key(AppKey::V),
                    "Reset Video",
                    Action::Command(Command::ResetVideo)
                ),
                (
                    Binding::key(AppKey::H),
                    "Reset HID",
                    Action::Command(Command::ResetHid)
                ),
                (
                    Binding::key(AppKey::A),
                    "Reset Audio",
                    Action::Command(Command::ResetAudio)
                ),
                (
                    Binding::key(AppKey::S),
                    "Reset Scaler",
                    Action::Command(Command::ResetScaler)
                ),
            ]
        );
        assert!(has_reset_scaler(&with_scaler));
        assert!(!has_reset_scaler(&without_scaler));
    }

    #[test]
    fn main_menu_opens_reset_after_options_with_r() {
        let menu = main_menu();
        let actions: Vec<_> = menu.bindings().collect();
        let position = actions
            .iter()
            .position(|binding| matches!(binding.action, Action::ShowMenu(_)))
            .unwrap();
        let reset = actions
            .iter()
            .position(|binding| binding.action == Action::Command(Command::ShowReset))
            .unwrap();
        assert!(reset > position);
        assert_eq!(actions[reset].shortcut, Binding::key(AppKey::R));
        assert_eq!(actions[reset].name, "Reset");
    }

    #[test]
    fn non_action_rows_are_ignored_by_shortcut_matching_including_empty_tap() {
        let layout = AppLayout::us();
        let mut menu = ActionMenu {
            title: "Options".into(),
            body: String::new(),
            items: vec![MenuItem::Separator, MenuItem::Text("Details".into())],
        };
        assert_eq!(menu.matching(&BTreeSet::new(), &layout), None);
        assert_eq!(menu.matching(&BTreeSet::from([HidKey::O]), &layout), None);
        menu.items.push(MenuItem::Action(ActionBinding::tap(
            "Tap",
            Action::Command(Command::ToggleInputMode),
        )));
        menu.items.push(MenuItem::Separator);
        menu.items.push(MenuItem::Action(ActionBinding::new(
            AppKey::O,
            "OSD",
            Action::Command(Command::ToggleOsd),
        )));
        assert_eq!(
            menu.matching(&BTreeSet::new(), &layout),
            Some(Action::Command(Command::ToggleInputMode))
        );
        assert_eq!(
            menu.matching(&BTreeSet::from([HidKey::O]), &layout),
            Some(Action::Command(Command::ToggleOsd))
        );
    }

    #[test]
    fn main_menu_opens_information_with_i() {
        let menu = main_menu();
        let binding = menu
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::ShowInformation))
            .unwrap();
        assert_eq!(binding.shortcut, Binding::key(AppKey::I));
        assert_eq!(binding.name, "Information");
        assert!(
            menu.bindings()
                .all(|binding| binding.shortcut != Binding::key(AppKey::E))
        );
    }

    #[test]
    fn main_menu_opens_zoom_with_independent_actions() {
        let main = main_menu();
        let binding = main
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::ShowZoom))
            .unwrap();
        assert_eq!(binding.shortcut, Binding::key(AppKey::Z));
        assert_eq!(binding.name, "Zoom");

        let zoom = zoom_menu();
        assert_eq!(zoom.title, "Zoom");
        assert_eq!(zoom.bindings().filter(|binding| binding.visible).count(), 8);
        assert!(zoom.bindings().count() > 8);
        for (key, command, name) in [
            (AppKey::Equal, Command::ZoomIn, "Zoom in"),
            (AppKey::Minus, Command::ZoomOut, "Zoom out"),
            (
                AppKey::Left,
                Command::ScrollLeft(PanStep::Normal),
                "Scroll left",
            ),
            (
                AppKey::Right,
                Command::ScrollRight(PanStep::Normal),
                "Scroll right",
            ),
            (AppKey::Up, Command::ScrollUp(PanStep::Normal), "Scroll up"),
            (
                AppKey::Down,
                Command::ScrollDown(PanStep::Normal),
                "Scroll down",
            ),
            (AppKey::F, Command::ZoomToFit, "Fit"),
            (AppKey::T, Command::ToggleZoomFit, "Toggle fit / last zoom"),
        ] {
            let binding = zoom
                .bindings()
                .find(|binding| binding.action == Action::Command(command.clone()))
                .unwrap();
            assert_eq!(binding.shortcut, Binding::key(key));
            assert_eq!(binding.name, name);
        }
    }

    #[test]
    fn options_menu_opens_mouse_settings() {
        let menu = options_menu();
        let binding = menu
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::ShowMouse))
            .unwrap();
        assert_eq!(binding.shortcut, Binding::key(AppKey::M));
        assert_eq!(binding.name, "Mouse");
    }

    #[test]
    fn options_menu_has_audio_pause_on_p() {
        let menu = options_menu();
        let binding = menu
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::ToggleAudioPause))
            .unwrap();
        assert_eq!(binding.shortcut, Binding::key(AppKey::P));
        assert_eq!(binding.name, "Pause audio");
    }

    #[test]
    fn main_menu_opens_capture_with_c_and_capture_saves_screenshot_with_s() {
        let main = main_menu();
        let binding = main
            .bindings()
            .find(|binding| binding.shortcut == Binding::key(AppKey::C))
            .unwrap();
        assert_eq!(binding.name, "Capture");
        assert!(matches!(&binding.action, Action::ShowMenu(menu) if menu.title == "Capture"));

        let capture = capture_menu();
        let binding = capture
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::TakeScreenshot))
            .unwrap();
        assert_eq!(binding.shortcut, Binding::key(AppKey::S));
        assert_eq!(binding.name, "Save screenshot");
        let binding = capture
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::TakeRegionScreenshot))
            .unwrap();
        assert_eq!(binding.shortcut, Binding::key(AppKey::A));
        assert_eq!(binding.name, "Save area screenshot");
    }

    #[test]
    fn area_action_menu_offers_save_and_copy_image() {
        let menu = area_action_menu();
        let binding = menu
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::SaveAreaScreenshot))
            .unwrap();
        assert_eq!(binding.shortcut, Binding::key(AppKey::S));
        assert_eq!(binding.name, "Save to file");
        let binding = menu
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::CopyAreaImage))
            .unwrap();
        assert_eq!(binding.shortcut, Binding::key(AppKey::I));
        assert_eq!(binding.name, "Copy as image");
        let binding = menu
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::StartAreaOcr))
            .unwrap();
        assert_eq!(binding.shortcut, Binding::key(AppKey::T));
        assert_eq!(binding.name, "Copy text (OCR)");
    }

    #[test]
    fn layout_aware_matching_resolves_logical_shortcuts_through_the_app_layout() {
        use crate::{
            application::app_layout::{AppLayout, AppLayoutChoice, required_characters, select},
            text_input::local_test_keymap,
        };

        fn app_layout(layouts: &str) -> AppLayout {
            let keymap = local_test_keymap(layouts, "", "");
            select(&keymap, AppLayoutChoice::Auto, &required_characters(None))
                .unwrap()
                .layout
        }

        fn menu(key: AppKey, action: Command) -> ActionMenu {
            ActionMenu {
                title: "Test".into(),
                body: String::new(),
                items: vec![MenuItem::Action(ActionBinding::new(
                    key,
                    key.name(),
                    Action::Command(action),
                ))],
            }
        }

        let french = app_layout("fr");
        let azerty_a = menu(AppKey::A, Command::ToggleFullscreen);
        assert_eq!(
            azerty_a.matching(&BTreeSet::from([HidKey::Q]), &french),
            Some(Action::Command(Command::ToggleFullscreen))
        );
        assert_eq!(
            azerty_a.matching(&BTreeSet::from([HidKey::A]), &french),
            None
        );

        // AZERTY digits require Shift.
        let azerty_one = menu(AppKey::Digit1, Command::ToggleOsd);
        assert_eq!(
            azerty_one.matching(
                &BTreeSet::from([HidKey::LeftShift, HidKey::Digit1]),
                &french,
            ),
            Some(Action::Command(Command::ToggleOsd))
        );
        assert_eq!(
            azerty_one.matching(
                &BTreeSet::from([HidKey::RightShift, HidKey::Digit1]),
                &french,
            ),
            Some(Action::Command(Command::ToggleOsd))
        );
        assert_eq!(
            azerty_one.matching(&BTreeSet::from([HidKey::Digit1]), &french),
            None
        );

        // Explicit named modifiers stay sided even though character modifiers
        // accept either Shift.
        let paste_serial = ActionMenu {
            title: "Test".into(),
            body: String::new(),
            items: vec![MenuItem::Action(ActionBinding::chord(
                [AppKey::LeftShift],
                AppKey::V,
                "Paste serial number",
                Action::Command(Command::PasteSerialNumber),
            ))],
        };
        assert_eq!(
            paste_serial.matching(&BTreeSet::from([HidKey::LeftShift, HidKey::V]), &french),
            Some(Action::Command(Command::PasteSerialNumber))
        );
        assert_eq!(
            paste_serial.matching(&BTreeSet::from([HidKey::RightShift, HidKey::V]), &french),
            None
        );

        let german = app_layout("de");
        let qwertz_z = menu(AppKey::Z, Command::ToggleInputSuspension);
        assert_eq!(
            qwertz_z.matching(&BTreeSet::from([HidKey::Y]), &german),
            Some(Action::Command(Command::ToggleInputSuspension))
        );
        assert_eq!(
            qwertz_z.matching(&BTreeSet::from([HidKey::Z]), &german),
            None
        );
    }
}
