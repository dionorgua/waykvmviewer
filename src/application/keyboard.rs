//! Physical key bookkeeping, private-prefix gestures, and menu actions.

use super::{
    actions::{self, Action, ActionMenu, Command},
    app_layout::AppLayout,
    key_repeat::KeyRepeat,
    ui_status::KeyboardStatus,
};
use crate::{cli::MenuKey, hid_input::ButtonState, hid_key::HidKey};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) const MENU_HOLD_DELAY: Duration = Duration::from_millis(200);
pub(super) const PASSTHROUGH_WINDOW: Duration = Duration::from_secs(2);
const PREFIX: HidKey = HidKey::ScrollLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct KeyboardId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyboardEvent {
    Enter(KeyboardId),
    Leave(KeyboardId),
    Key {
        keyboard: KeyboardId,
        key: HidKey,
        state: ButtonState,
    },
    Overflow,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Effect {
    Command(Command),
    /// End forwarding holds, including any delayed modifier prefix.
    ReleaseAll,
    Forward {
        keyboard: KeyboardId,
        key: HidKey,
        state: ButtonState,
    },
}

#[derive(Default)]
enum Gesture {
    #[default]
    Normal,
    Holding(Instant),
    ArmingPassthrough,
    PassthroughArmed(Instant),
    Passthrough,
    /// Keep all input local until every key in this gesture has been released.
    Private,
    /// Dismissal consumes the whole chord without activating root shortcuts.
    Dismissed,
}

#[derive(Default)]
struct Session {
    held: BTreeSet<HidKey>,
    gesture: Gesture,
    // A software menu can open during ordinary target input. Consume its Escape
    // pair without swallowing releases for keys already sent to TARGET.
    local_escape_release: bool,
}

#[derive(Clone, Copy)]
enum MenuSource {
    Hold(KeyboardId),
    Persistent,
}

struct VisibleMenu {
    definition: Arc<ActionMenu>,
    source: MenuSource,
}

/// A stable panel identity with a deferred request to show it persistently.
pub(super) struct MenuPanel {
    pub definition: Arc<ActionMenu>,
    requested: bool,
}

impl MenuPanel {
    pub(super) fn new(definition: ActionMenu) -> Self {
        Self {
            definition: Arc::new(definition),
            requested: false,
        }
    }

    pub(super) fn request(&mut self) {
        self.requested = true;
    }

    pub(super) fn show_requested(&mut self, keyboard: &mut Keyboard) {
        if std::mem::take(&mut self.requested) {
            log::debug!("Panel requested: {}", self.definition.title);
            keyboard.show_menu(Arc::clone(&self.definition));
        }
    }

    pub(super) fn is_visible(&self, menu: Option<&Arc<ActionMenu>>) -> bool {
        menu.is_some_and(|menu| Arc::ptr_eq(menu, &self.definition))
    }
}

#[derive(Clone, Debug)]
struct RepeatBinding {
    command: Command,
    keys: BTreeSet<HidKey>,
}

fn is_repeatable_command(command: &Command) -> bool {
    matches!(
        command,
        Command::ZoomIn
            | Command::ZoomOut
            | Command::ScrollLeft(_)
            | Command::ScrollRight(_)
            | Command::ScrollUp(_)
            | Command::ScrollDown(_)
    )
}

pub(super) struct Keyboard {
    menu_key: MenuKey,
    prefix: HidKey,
    focused: BTreeMap<KeyboardId, Session>,
    root: Arc<ActionMenu>,
    menu: Option<VisibleMenu>,
    app_layout: AppLayout,
    repeat: KeyRepeat<RepeatBinding>,
}

impl Default for Keyboard {
    fn default() -> Self {
        Self::new(MenuKey::Named(PREFIX))
    }
}

impl Keyboard {
    pub(super) fn new(menu_key: MenuKey) -> Self {
        let app_layout = AppLayout::us();
        let prefix = resolve_prefix(menu_key, &app_layout).unwrap_or(PREFIX);
        Self {
            menu_key,
            prefix,
            focused: BTreeMap::new(),
            root: actions::main_menu(),
            menu: None,
            app_layout,
            repeat: KeyRepeat::default(),
        }
    }

    pub(super) fn prefix(&self) -> HidKey {
        self.prefix
    }

    pub(super) fn is_held(&self, key: HidKey) -> bool {
        self.focused
            .values()
            .any(|session| session.held.contains(&key))
    }

    /// Replace the session app layout once the UI has selected it. Character
    /// prefixes are re-resolved and must stay usable without modifiers.
    pub(super) fn set_app_layout(&mut self, app_layout: AppLayout) -> Result<(), String> {
        let prefix = resolve_prefix(self.menu_key, &app_layout)?;
        self.prefix = prefix;
        self.app_layout = app_layout;
        Ok(())
    }
    /// Keep physical bookkeeping while consuming all input during generated
    /// typing. Held cancellation/selection keys stay local until fully released.
    pub(super) fn suppress(&mut self, event: KeyboardEvent, now: Instant) {
        let _ = self.handle(event, now);
        self.cancel_gestures();
        for session in self.focused.values_mut() {
            session.gesture = if session.held.is_empty() {
                Gesture::Normal
            } else {
                Gesture::Dismissed
            };
            session.local_escape_release = false;
        }
    }

    pub(super) fn handle(&mut self, event: KeyboardEvent, now: Instant) -> Vec<Effect> {
        log::debug!("Keyboard: {event:?}");
        let mut effects = Vec::new();
        // Losing focus must cancel, not fire an overdue tap or hold.
        match event {
            KeyboardEvent::Enter(id) => {
                self.focused.insert(id, Session::default());
            }
            KeyboardEvent::Leave(id) => {
                self.focused.remove(&id);
                // The held main menu depends on keys still being down. Focus loss
                // means they must be treated as released, so close it. Persistent
                // panels do not depend on key state and stay visible.
                let persistent = self
                    .menu
                    .as_ref()
                    .filter(|menu| matches!(menu.source, MenuSource::Persistent))
                    .map(|menu| Arc::clone(&menu.definition));
                self.cancel_gestures();
                if let Some(definition) = persistent {
                    self.menu = Some(VisibleMenu {
                        definition,
                        source: MenuSource::Persistent,
                    });
                }
                effects.push(Effect::ReleaseAll);
            }
            KeyboardEvent::Overflow => {
                log::warn!("Keyboard event queue overflow; input cleared until focus returns");
                self.focused.clear();
                self.menu = None;
                self.repeat.stop();
                effects.push(Effect::ReleaseAll);
            }
            KeyboardEvent::Key {
                keyboard,
                key,
                state,
            } => {
                effects.extend(self.process_deadlines(now));
                if let Some(mut session) = self.focused.remove(&keyboard) {
                    self.key(keyboard, &mut session, key, state, now, &mut effects);
                    self.focused.insert(keyboard, session);
                }
            }
        }
        effects
    }

    pub(super) fn cancel_gestures(&mut self) {
        self.menu = None;
        self.repeat.stop();
        for session in self.focused.values_mut() {
            // Other seats' existing local holds must not leak after cancellation.
            if !matches!(
                session.gesture,
                Gesture::Normal | Gesture::Passthrough | Gesture::Dismissed
            ) {
                session.gesture = if session.held.is_empty() {
                    Gesture::Normal
                } else {
                    Gesture::Private
                };
            }
        }
    }

    /// Consume existing held keys locally until released. Call after releasing
    /// them on TARGET so a later release cannot be forwarded twice.
    pub(super) fn neutralize_holds(&mut self) {
        self.cancel_gestures();
        for session in self.focused.values_mut() {
            session.gesture = if session.held.is_empty() {
                Gesture::Normal
            } else {
                Gesture::Dismissed
            };
            session.local_escape_release = false;
        }
    }

    pub(super) fn process_deadlines(&mut self, now: Instant) -> Vec<Effect> {
        let ids: Vec<_> = self.focused.keys().copied().collect();
        for id in ids {
            let mut session = self
                .focused
                .remove(&id)
                .expect("Collected focused keyboard");
            match session.gesture {
                Gesture::Holding(deadline) if now >= deadline => {
                    log::debug!("Menu shown by held prefix");
                    self.menu = Some(VisibleMenu {
                        definition: Arc::clone(&self.root),
                        source: MenuSource::Hold(id),
                    });
                    session.gesture = Gesture::Private;
                }
                Gesture::PassthroughArmed(deadline) if now >= deadline => {
                    session.gesture = Gesture::Normal;
                }
                _ => {}
            }
            self.focused.insert(id, session);
        }
        let mut effects = Vec::new();
        if let Some(repeat) = self.repeat.take_due(now) {
            effects.push(Effect::Command(repeat.command));
        }
        effects
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.focused
            .values()
            .filter_map(|session| match session.gesture {
                Gesture::Holding(deadline) | Gesture::PassthroughArmed(deadline) => Some(deadline),
                _ => None,
            })
            .chain(self.repeat.deadline())
            .min()
    }

    pub(super) fn show_menu(&mut self, menu: Arc<ActionMenu>) {
        log::debug!("Menu shown: {}", menu.title);
        self.cancel_gestures();
        self.menu = Some(VisibleMenu {
            definition: menu,
            source: MenuSource::Persistent,
        });
    }

    pub(super) fn menu(&self) -> Option<Arc<ActionMenu>> {
        self.menu.as_ref().map(|menu| Arc::clone(&menu.definition))
    }

    /// Close only this panel instance; a replacement menu must remain visible.
    pub(super) fn hide_menu(&mut self, definition: &Arc<ActionMenu>) {
        if self
            .menu
            .as_ref()
            .is_some_and(|menu| Arc::ptr_eq(&menu.definition, definition))
        {
            self.cancel_gestures();
            for session in self.focused.values_mut() {
                if matches!(session.gesture, Gesture::Private) {
                    session.gesture = Gesture::Dismissed;
                }
            }
        }
    }

    fn activate(
        &mut self,
        session: &mut Session,
        action: Action,
        now: Instant,
        effects: &mut Vec<Effect>,
    ) {
        if !matches!(
            &action,
            Action::Command(
                Command::OpenPermissionsGuide
                    | Command::ToggleOsd
                    | Command::ToggleOsdDetails
                    | Command::ToggleInputSuspension
                    | Command::ToggleAudioPause
                    | Command::ToggleOcrLanguage(_)
                    | Command::OcrNextPage
                    | Command::OcrPreviousPage
                    | Command::ConfirmOcr
                    | Command::OpenOcrLanguagesHelp
                    | Command::ZoomIn
                    | Command::ZoomOut
                    | Command::ScrollLeft(_)
                    | Command::ScrollRight(_)
                    | Command::ScrollUp(_)
                    | Command::ScrollDown(_)
                    | Command::ZoomToFit
                    | Command::ToggleZoomFit
            )
        ) {
            self.cancel_gestures();
        }
        match action {
            Action::ShowMenu(menu) => self.show_menu(menu),
            Action::Command(command) => {
                if is_repeatable_command(&command) {
                    let keys = session
                        .held
                        .iter()
                        .copied()
                        .filter(|key| *key != self.prefix)
                        .collect();
                    self.repeat.start(
                        RepeatBinding {
                            command: command.clone(),
                            keys,
                        },
                        now,
                    );
                }
                effects.push(Effect::Command(command));
            }
            Action::ArmPassthrough => session.gesture = Gesture::ArmingPassthrough,
        }
    }

    fn tap(&mut self, session: &mut Session, effects: &mut Vec<Effect>, now: Instant) {
        if let Some(action) = self.root.matching(&BTreeSet::new(), &self.app_layout) {
            self.activate(session, action, now, effects);
        }
    }

    fn key(
        &mut self,
        id: KeyboardId,
        session: &mut Session,
        key: HidKey,
        state: ButtonState,
        now: Instant,
        effects: &mut Vec<Effect>,
    ) {
        use ButtonState::{Pressed, Released};
        if matches!(session.gesture, Gesture::PassthroughArmed(_)) && state == Pressed {
            session.gesture = Gesture::Passthrough;
        }
        let was_empty = session.held.is_empty();
        let fresh = match state {
            Pressed => session.held.insert(key),
            Released => session.held.remove(&key),
        };
        if fresh {
            let stop_repeat = match self.repeat.key() {
                Some(repeat) if state == Released => repeat.keys.contains(&key),
                Some(repeat) if state == Pressed && key != self.prefix => {
                    session
                        .held
                        .iter()
                        .copied()
                        .filter(|held| *held != self.prefix)
                        .collect::<BTreeSet<_>>()
                        != repeat.keys
                }
                _ => false,
            };
            if stop_repeat {
                self.repeat.stop();
            }
        }
        if matches!(session.gesture, Gesture::Passthrough) {
            if session.held.is_empty() {
                session.gesture = Gesture::Normal;
            }
            effects.push(Effect::Forward {
                keyboard: id,
                key,
                state,
            });
            return;
        }
        if key == HidKey::Escape && session.local_escape_release {
            if state == Released {
                session.local_escape_release = false;
            }
            return;
        }
        let persistent = self
            .menu
            .as_ref()
            .filter(|menu| matches!(menu.source, MenuSource::Persistent))
            .map(|menu| Arc::clone(&menu.definition));
        if persistent.is_some() && key == HidKey::Escape && state == Pressed && fresh {
            self.cancel_gestures();
            if matches!(session.gesture, Gesture::Normal) && !was_empty {
                session.local_escape_release = true;
            } else {
                session.gesture = Gesture::Dismissed;
            }
            return;
        }
        if persistent.is_some() && matches!(session.gesture, Gesture::Normal) && !was_empty {
            // Finish a gesture already directed to TARGET before a software
            // menu opened. Fresh menu input starts only when all keys are up.
            effects.push(Effect::Forward {
                keyboard: id,
                key,
                state,
            });
            return;
        }
        if let Some(definition) = persistent {
            session.gesture = Gesture::Private;
            if fresh && state == Pressed && (key == self.prefix || key == HidKey::Escape) {
                self.cancel_gestures();
                session.gesture = Gesture::Dismissed;
            } else if fresh
                && state == Pressed
                && let Some(action) =
                    matching_action(&definition, &session.held, self.prefix, &self.app_layout)
            {
                self.activate(session, action, now, effects);
            }
        } else {
            match session.gesture {
                Gesture::Normal if key == self.prefix && state == Pressed && fresh && was_empty => {
                    session.gesture = Gesture::Holding(now + MENU_HOLD_DELAY);
                }
                Gesture::Normal => effects.push(Effect::Forward {
                    keyboard: id,
                    key,
                    state,
                }),
                Gesture::Holding(_) if key == self.prefix && state == Released => {
                    session.gesture = Gesture::Normal;
                    self.tap(session, effects, now);
                }
                Gesture::Holding(_) | Gesture::Private => {
                    session.gesture = Gesture::Private;
                    if key == self.prefix && state == Released {
                        if self.menu.as_ref().is_some_and(
                            |menu| matches!(menu.source, MenuSource::Hold(owner) if owner == id),
                        ) {
                            self.menu = None;
                        }
                    } else if state == Pressed && fresh && session.held.contains(&self.prefix) {
                        let definition = self.menu.as_ref().map_or_else(
                            || Arc::clone(&self.root),
                            |menu| Arc::clone(&menu.definition),
                        );
                        if let Some(action) = matching_action(
                            &definition,
                            &session.held,
                            self.prefix,
                            &self.app_layout,
                        ) {
                            self.activate(session, action, now, effects);
                        }
                    }
                }
                Gesture::ArmingPassthrough | Gesture::Dismissed => {}
                Gesture::PassthroughArmed(_) => effects.push(Effect::Forward {
                    keyboard: id,
                    key,
                    state,
                }),
                Gesture::Passthrough => unreachable!("Active passthrough handled before shortcuts"),
            }
        }
        if session.held.is_empty() {
            match session.gesture {
                Gesture::Private | Gesture::Dismissed => session.gesture = Gesture::Normal,
                Gesture::ArmingPassthrough => {
                    session.gesture = Gesture::PassthroughArmed(now + PASSTHROUGH_WINDOW)
                }
                _ => {}
            }
        }
    }

    pub(super) fn passthrough_prompt(&self) -> Option<&'static str> {
        self.focused
            .values()
            .any(|session| matches!(session.gesture, Gesture::PassthroughArmed(_)))
            .then_some("Next key/chord goes to target")
    }

    pub(super) fn has_held_keys(&self) -> bool {
        self.focused
            .values()
            .any(|session| !session.held.is_empty())
    }

    pub(super) fn has_focus(&self) -> bool {
        !self.focused.is_empty()
    }

    pub(super) fn status(&self) -> KeyboardStatus {
        if !self.has_focus() {
            return KeyboardStatus::Unfocused;
        }
        let held: BTreeSet<_> = self
            .focused
            .values()
            .flat_map(|session| session.held.iter().copied())
            .collect();
        let mut keys: Vec<_> = held.into_iter().collect();
        keys.sort_by_key(|key| ((*key as u8) < 0xe0, *key));
        KeyboardStatus::Focused(keys)
    }
}

fn matching_action(
    menu: &ActionMenu,
    held: &BTreeSet<HidKey>,
    prefix: HidKey,
    app_layout: &AppLayout,
) -> Option<Action> {
    let chord = held.iter().copied().filter(|key| *key != prefix).collect();
    menu.matching(&chord, app_layout)
}

fn resolve_prefix(menu_key: MenuKey, app_layout: &AppLayout) -> Result<HidKey, String> {
    match menu_key {
        MenuKey::Named(key) => Ok(key),
        MenuKey::Character(character) => {
            let resolved = app_layout.resolve_character(character).ok_or_else(|| {
                format!(
                    "Menu key {character:?} is not available in layout {:?}",
                    app_layout.name()
                )
            })?;
            if resolved.modifiers.is_empty() {
                Ok(resolved.key)
            } else {
                Err(format!(
                    "Menu key {character:?} requires modifiers in layout {:?}; use a base-level character",
                    app_layout.name()
                ))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{
        actions::{ActionBinding, MenuItem},
        shortcut::AppKey,
    };
    use super::*;
    use crate::application::key_repeat::{KEY_REPEAT_DELAY, KEY_REPEAT_INTERVAL};
    use ButtonState::{Pressed, Released};
    const ID: KeyboardId = KeyboardId(1);

    #[test]
    fn zoom_actions_repeat_until_key_release_and_preserve_step_modifiers() {
        let now = Instant::now();
        let mut keyboard = focused();
        keyboard.show_menu(Arc::new(actions::zoom_menu()));

        assert_eq!(
            send(&mut keyboard, HidKey::Equal, Pressed, now),
            vec![Effect::Command(Command::ZoomIn)]
        );
        assert_eq!(keyboard.deadline(), Some(now + KEY_REPEAT_DELAY));
        assert!(
            keyboard
                .process_deadlines(now + KEY_REPEAT_DELAY - Duration::from_nanos(1))
                .is_empty()
        );
        assert_eq!(
            keyboard.process_deadlines(now + KEY_REPEAT_DELAY),
            vec![Effect::Command(Command::ZoomIn)]
        );
        assert_eq!(
            keyboard.process_deadlines(now + KEY_REPEAT_DELAY + KEY_REPEAT_INTERVAL),
            vec![Effect::Command(Command::ZoomIn)]
        );
        assert!(send(&mut keyboard, HidKey::Equal, Released, now).is_empty());
        assert_eq!(keyboard.deadline(), None);
        assert!(
            keyboard
                .process_deadlines(now + KEY_REPEAT_DELAY + KEY_REPEAT_INTERVAL * 2)
                .is_empty()
        );

        assert!(send(&mut keyboard, HidKey::LeftCtrl, Pressed, now).is_empty());
        assert_eq!(
            send(&mut keyboard, HidKey::Right, Pressed, now),
            vec![Effect::Command(Command::ScrollRight(
                actions::PanStep::Ctrl
            ))]
        );
        assert_eq!(
            keyboard.process_deadlines(now + KEY_REPEAT_DELAY),
            vec![Effect::Command(Command::ScrollRight(
                actions::PanStep::Ctrl
            ))]
        );
        assert!(send(&mut keyboard, HidKey::Right, Released, now).is_empty());
        assert_eq!(keyboard.deadline(), None);
        assert!(send(&mut keyboard, HidKey::LeftCtrl, Released, now).is_empty());
    }

    #[test]
    fn neutralizing_forwarded_holds_consumes_their_releases() {
        let now = Instant::now();
        let mut keyboard = focused();
        assert_eq!(
            send(&mut keyboard, HidKey::LeftCtrl, Pressed, now),
            forward(HidKey::LeftCtrl, Pressed)
        );
        keyboard.neutralize_holds();
        assert!(send(&mut keyboard, HidKey::LeftCtrl, Released, now).is_empty());
        assert_eq!(
            send(&mut keyboard, HidKey::LeftCtrl, Pressed, now),
            forward(HidKey::LeftCtrl, Pressed)
        );
    }

    #[test]
    fn paste_cancellation_keys_stay_local_until_the_whole_chord_is_released() {
        let now = Instant::now();
        for cancel in [HidKey::Escape, PREFIX] {
            let mut keyboard = focused();
            keyboard.suppress(
                KeyboardEvent::Key {
                    keyboard: ID,
                    key: cancel,
                    state: Pressed,
                },
                now,
            );
            keyboard.process_deadlines(now + MENU_HOLD_DELAY);
            assert!(keyboard.menu().is_none());
            assert!(send(&mut keyboard, HidKey::F, Pressed, now).is_empty());
            assert!(send(&mut keyboard, cancel, Released, now).is_empty());
            assert!(send(&mut keyboard, HidKey::F, Released, now).is_empty());
            assert_eq!(
                send(&mut keyboard, HidKey::F, Pressed, now),
                forward(HidKey::F, Pressed)
            );
        }
    }

    fn focused() -> Keyboard {
        let mut keyboard = Keyboard::default();
        assert!(
            keyboard
                .handle(KeyboardEvent::Enter(ID), Instant::now())
                .is_empty()
        );
        keyboard
    }
    fn with_submenu() -> Keyboard {
        let mut keyboard = focused();
        let submenu = Arc::clone(&keyboard.root);
        Arc::make_mut(&mut keyboard.root)
            .items
            .push(MenuItem::Action(ActionBinding::new(
                AppKey::A,
                "Test submenu",
                Action::ShowMenu(submenu),
            )));
        keyboard
    }

    fn send(keyboard: &mut Keyboard, key: HidKey, state: ButtonState, now: Instant) -> Vec<Effect> {
        keyboard.handle(
            KeyboardEvent::Key {
                keyboard: ID,
                key,
                state,
            },
            now,
        )
    }
    fn forward(key: HidKey, state: ButtonState) -> Vec<Effect> {
        vec![Effect::Forward {
            keyboard: ID,
            key,
            state,
        }]
    }
    fn mode() -> Vec<Effect> {
        vec![Effect::Command(Command::ToggleInputMode)]
    }
    fn fullscreen() -> Vec<Effect> {
        vec![Effect::Command(Command::ToggleFullscreen)]
    }

    fn open_options(keyboard: &mut Keyboard, now: Instant) {
        for (key, state) in [
            (PREFIX, Pressed),
            (HidKey::O, Pressed),
            (HidKey::O, Released),
            (PREFIX, Released),
        ] {
            assert!(send(keyboard, key, state, now).is_empty());
        }
        assert_eq!(keyboard.menu().unwrap().title, "Options");
    }

    #[test]
    fn menu_shortcuts_hide_it_when_executed() {
        let now = Instant::now();
        for (key, command) in [
            (HidKey::F, Command::ToggleFullscreen),
            (HidKey::I, Command::ShowInformation),
            (HidKey::V, Command::PasteText),
        ] {
            let mut keyboard = focused();
            send(&mut keyboard, PREFIX, Pressed, now);
            keyboard.process_deadlines(now + MENU_HOLD_DELAY);
            assert!(keyboard.menu().is_some());
            assert_eq!(
                send(&mut keyboard, key, Pressed, now + MENU_HOLD_DELAY),
                vec![Effect::Command(command)]
            );
            assert!(keyboard.menu().is_none());
            assert_eq!(keyboard.deadline(), None);
        }
    }

    #[test]
    fn zoom_menu_stays_open_after_adjustments_and_rejects_repeats() {
        let now = Instant::now();
        let mut keyboard = focused();
        keyboard.show_menu(Arc::new(actions::zoom_menu()));
        let menu = keyboard.menu().unwrap();
        for (key, command) in [
            (HidKey::Equal, Command::ZoomIn),
            (HidKey::Minus, Command::ZoomOut),
            (HidKey::Left, Command::ScrollLeft(actions::PanStep::Normal)),
            (
                HidKey::Right,
                Command::ScrollRight(actions::PanStep::Normal),
            ),
            (HidKey::Up, Command::ScrollUp(actions::PanStep::Normal)),
            (HidKey::Down, Command::ScrollDown(actions::PanStep::Normal)),
            (HidKey::F, Command::ZoomToFit),
            (HidKey::T, Command::ToggleZoomFit),
        ] {
            assert_eq!(
                send(&mut keyboard, key, Pressed, now),
                vec![Effect::Command(command.clone())]
            );
            assert!(send(&mut keyboard, key, Pressed, now).is_empty());
            assert!(send(&mut keyboard, key, Released, now).is_empty());
            assert!(Arc::ptr_eq(&keyboard.menu().unwrap(), &menu));
            assert_eq!(keyboard.deadline(), None);
        }
        assert!(send(&mut keyboard, HidKey::Escape, Pressed, now).is_empty());
        assert!(keyboard.menu().is_none());
    }

    #[test]
    fn zoom_pan_shortcuts_accept_ctrl_and_ctrl_shift_steps() {
        let now = Instant::now();
        let mut keyboard = focused();
        keyboard.show_menu(Arc::new(actions::zoom_menu()));
        for (modifiers, key, expected) in [
            (
                &[HidKey::LeftCtrl][..],
                HidKey::Left,
                actions::PanStep::Ctrl,
            ),
            (
                &[HidKey::RightCtrl][..],
                HidKey::Right,
                actions::PanStep::Ctrl,
            ),
            (
                &[HidKey::LeftCtrl, HidKey::LeftShift][..],
                HidKey::Up,
                actions::PanStep::CtrlShift,
            ),
            (
                &[HidKey::RightCtrl, HidKey::RightShift][..],
                HidKey::Down,
                actions::PanStep::CtrlShift,
            ),
        ] {
            for modifier in modifiers {
                assert!(send(&mut keyboard, *modifier, Pressed, now).is_empty());
            }
            let command = match key {
                HidKey::Left => Command::ScrollLeft(expected),
                HidKey::Right => Command::ScrollRight(expected),
                HidKey::Up => Command::ScrollUp(expected),
                HidKey::Down => Command::ScrollDown(expected),
                _ => unreachable!(),
            };
            assert_eq!(
                send(&mut keyboard, key, Pressed, now),
                vec![Effect::Command(command)]
            );
            assert!(send(&mut keyboard, key, Released, now).is_empty());
            for modifier in modifiers.iter().rev() {
                assert!(send(&mut keyboard, *modifier, Released, now).is_empty());
            }
        }
        assert_eq!(keyboard.menu().unwrap().title, "Zoom");
    }

    #[test]
    fn options_shortcuts_work_after_releasing_the_prefix() {
        let now = Instant::now();
        for (key, command) in [
            (HidKey::S, Command::ShowScale),
            (HidKey::M, Command::ShowMouse),
        ] {
            let mut keyboard = focused();
            open_options(&mut keyboard, now);
            assert_eq!(
                send(&mut keyboard, key, Pressed, now),
                vec![Effect::Command(command)]
            );
            assert!(send(&mut keyboard, key, Released, now).is_empty());
            assert!(keyboard.menu().is_none());
            assert_eq!(keyboard.deadline(), None);
        }
    }

    #[test]
    fn options_checkboxes_keep_the_panel_open_until_explicitly_dismissed() {
        let now = Instant::now();
        for dismiss in [HidKey::Escape, PREFIX] {
            let mut keyboard = focused();
            open_options(&mut keyboard, now);
            let options = keyboard.menu().unwrap();
            for (key, command) in [
                (HidKey::O, Command::ToggleOsd),
                (HidKey::D, Command::ToggleOsdDetails),
                (HidKey::Z, Command::ToggleInputSuspension),
                (HidKey::P, Command::ToggleAudioPause),
                (HidKey::O, Command::ToggleOsd),
            ] {
                assert_eq!(
                    send(&mut keyboard, key, Pressed, now),
                    vec![Effect::Command(command)]
                );
                assert!(send(&mut keyboard, key, Pressed, now).is_empty());
                assert!(send(&mut keyboard, key, Released, now).is_empty());
                assert!(Arc::ptr_eq(&keyboard.menu().unwrap(), &options));
                assert_eq!(keyboard.deadline(), None);
            }
            assert!(send(&mut keyboard, dismiss, Pressed, now).is_empty());
            assert!(send(&mut keyboard, dismiss, Released, now).is_empty());
            keyboard.process_deadlines(now + MENU_HOLD_DELAY);
            assert!(keyboard.menu().is_none());
            assert_eq!(keyboard.deadline(), None);
        }
    }

    #[test]
    fn moved_shortcuts_do_not_execute_at_the_root() {
        let now = Instant::now();
        for shortcut in [HidKey::S, HidKey::M, HidKey::D, HidKey::J, HidKey::P] {
            let mut keyboard = focused();
            for (key, state) in [
                (PREFIX, Pressed),
                (shortcut, Pressed),
                (shortcut, Released),
                (PREFIX, Released),
            ] {
                assert!(send(&mut keyboard, key, state, now).is_empty());
            }
            assert!(keyboard.menu().is_none());
        }
    }

    #[test]
    fn menu_shortcuts_follow_the_selected_app_layout() {
        let now = Instant::now();
        let mut keyboard = focused();
        keyboard
            .set_app_layout(german_layout())
            .expect("named prefix resolves in every layout");
        open_options(&mut keyboard, now);

        // QWERTZ: logical Z sits on physical Y.
        assert_eq!(
            send(&mut keyboard, HidKey::Y, Pressed, now + MENU_HOLD_DELAY),
            vec![Effect::Command(Command::ToggleInputSuspension)]
        );
        assert_eq!(keyboard.menu().unwrap().title, "Options");
    }

    fn app_layout(layouts: &str) -> AppLayout {
        let keymap = crate::text_input::local_test_keymap(layouts, "", "");
        crate::application::app_layout::select(
            &keymap,
            crate::application::app_layout::AppLayoutChoice::Auto,
            &crate::application::app_layout::required_characters(None),
        )
        .unwrap()
        .layout
    }

    fn german_layout() -> AppLayout {
        app_layout("de")
    }

    #[test]
    fn character_menu_key_resolves_through_the_app_layout() {
        let mut keyboard = Keyboard::new(MenuKey::Character('z'));
        assert_eq!(keyboard.prefix(), HidKey::Z);

        keyboard
            .set_app_layout(german_layout())
            .expect("German maps z to an unmodified key");
        assert_eq!(keyboard.prefix(), HidKey::Y);

        // AZERTY digits require Shift, so they cannot be a single-key prefix.
        assert!(
            Keyboard::new(MenuKey::Character('1'))
                .set_app_layout(app_layout("fr"))
                .is_err()
        );
    }

    #[test]
    fn single_and_rapid_repeated_taps_switch_mode_immediately() {
        let now = Instant::now();
        let mut keyboard = focused();
        for _ in 0..2 {
            assert!(send(&mut keyboard, PREFIX, Pressed, now).is_empty());
            assert_eq!(send(&mut keyboard, PREFIX, Released, now), mode());
            assert_eq!(keyboard.deadline(), None);
        }
        keyboard.process_deadlines(now + Duration::from_secs(10));
    }

    fn arm(keyboard: &mut Keyboard, now: Instant) {
        assert!(send(keyboard, PREFIX, Pressed, now).is_empty());
        assert!(send(keyboard, HidKey::Escape, Pressed, now).is_empty());
        assert_eq!(keyboard.deadline(), None);
        assert_eq!(keyboard.passthrough_prompt(), None);
        assert!(send(keyboard, PREFIX, Released, now).is_empty());
        assert!(send(keyboard, HidKey::Escape, Released, now).is_empty());
        assert_eq!(keyboard.deadline(), Some(now + PASSTHROUGH_WINDOW));
        assert_eq!(
            keyboard.passthrough_prompt(),
            Some("Next key/chord goes to target")
        );
    }

    #[test]
    fn escape_window_starts_after_both_keys_are_released_in_either_order() {
        let now = Instant::now();
        for release_first in [PREFIX, HidKey::Escape] {
            let mut keyboard = focused();
            send(&mut keyboard, PREFIX, Pressed, now);
            send(&mut keyboard, HidKey::Escape, Pressed, now);
            let later = now + Duration::from_secs(10);
            keyboard.process_deadlines(later);
            assert!(keyboard.menu().is_none());
            assert_eq!(keyboard.deadline(), None);
            send(&mut keyboard, release_first, Released, later);
            assert_eq!(keyboard.passthrough_prompt(), None);
            let last = if release_first == PREFIX {
                HidKey::Escape
            } else {
                PREFIX
            };
            send(
                &mut keyboard,
                last,
                Released,
                later + Duration::from_secs(1),
            );
            assert_eq!(
                keyboard.deadline(),
                Some(later + Duration::from_secs(1) + PASSTHROUGH_WINDOW)
            );
        }
    }

    #[test]
    fn escaped_prefix_chord_is_forwarded_until_all_keys_are_up_even_after_timeout() {
        let now = Instant::now();
        let mut keyboard = focused();
        arm(&mut keyboard, now);
        let begin = now + PASSTHROUGH_WINDOW / 2;
        assert_eq!(
            send(&mut keyboard, PREFIX, Pressed, begin),
            forward(PREFIX, Pressed)
        );
        assert_eq!(keyboard.passthrough_prompt(), None);
        assert_eq!(keyboard.deadline(), None);
        let later = now + Duration::from_secs(10);
        keyboard.process_deadlines(later);
        assert!(keyboard.menu().is_none());
        assert_eq!(
            send(&mut keyboard, HidKey::F, Pressed, later),
            forward(HidKey::F, Pressed)
        );
        assert_eq!(
            send(&mut keyboard, PREFIX, Released, later),
            forward(PREFIX, Released)
        );
        assert_eq!(
            send(&mut keyboard, HidKey::F, Released, later),
            forward(HidKey::F, Released)
        );
        assert!(send(&mut keyboard, PREFIX, Pressed, later).is_empty());
        assert_eq!(send(&mut keyboard, PREFIX, Released, later), mode());
    }

    #[test]
    fn window_expires_or_is_consumed_by_one_ordinary_gesture() {
        let now = Instant::now();
        let mut keyboard = focused();
        arm(&mut keyboard, now);
        keyboard.process_deadlines(now + PASSTHROUGH_WINDOW);
        assert_eq!(keyboard.passthrough_prompt(), None);
        assert_eq!(keyboard.deadline(), None);
        assert!(send(&mut keyboard, PREFIX, Pressed, now + PASSTHROUGH_WINDOW).is_empty());
        assert_eq!(
            send(&mut keyboard, PREFIX, Released, now + PASSTHROUGH_WINDOW),
            mode()
        );

        arm(&mut keyboard, now + Duration::from_secs(2));
        assert_eq!(
            send(
                &mut keyboard,
                HidKey::A,
                Pressed,
                now + Duration::from_secs(2)
            ),
            forward(HidKey::A, Pressed)
        );
        assert_eq!(
            send(
                &mut keyboard,
                HidKey::A,
                Released,
                now + Duration::from_secs(2)
            ),
            forward(HidKey::A, Released)
        );
        assert_eq!(keyboard.passthrough_prompt(), None);
        assert!(send(&mut keyboard, PREFIX, Pressed, now + Duration::from_secs(2)).is_empty());
    }

    #[test]
    fn escape_closes_persistent_menus_without_arming_passthrough() {
        let now = Instant::now();
        let mut keyboard = focused();
        send(&mut keyboard, PREFIX, Pressed, now);
        keyboard.show_menu(Arc::clone(&keyboard.root));
        assert!(keyboard.menu().is_some());
        let at = now + MENU_HOLD_DELAY;
        assert!(send(&mut keyboard, HidKey::Escape, Pressed, at).is_empty());
        assert!(keyboard.menu().is_none());
        assert!(send(&mut keyboard, HidKey::Escape, Released, at).is_empty());
        assert!(send(&mut keyboard, PREFIX, Released, at).is_empty());
        assert_eq!(keyboard.deadline(), None);
        assert_eq!(keyboard.passthrough_prompt(), None);
    }

    #[test]
    fn escape_in_held_menu_arms_passthrough() {
        let now = Instant::now();
        let mut keyboard = focused();
        send(&mut keyboard, PREFIX, Pressed, now);
        keyboard.process_deadlines(now + MENU_HOLD_DELAY);
        assert!(keyboard.menu().is_some());
        let at = now + MENU_HOLD_DELAY;
        assert!(send(&mut keyboard, HidKey::Escape, Pressed, at).is_empty());
        assert!(keyboard.menu().is_none());
        assert!(send(&mut keyboard, HidKey::Escape, Released, at).is_empty());
        assert!(send(&mut keyboard, PREFIX, Released, at).is_empty());
        assert_eq!(keyboard.deadline(), Some(at + PASSTHROUGH_WINDOW));
        assert_eq!(
            keyboard.passthrough_prompt(),
            Some("Next key/chord goes to target")
        );
    }

    #[test]
    fn escape_cancels_software_menu_without_swallowing_existing_target_releases() {
        let now = Instant::now();
        let mut keyboard = focused();
        assert_eq!(
            send(&mut keyboard, HidKey::A, Pressed, now),
            forward(HidKey::A, Pressed)
        );
        keyboard.show_menu(Arc::clone(&keyboard.root));
        assert!(send(&mut keyboard, HidKey::Escape, Pressed, now).is_empty());
        assert!(keyboard.menu().is_none());
        assert!(send(&mut keyboard, HidKey::Escape, Pressed, now).is_empty());
        assert_eq!(
            send(&mut keyboard, HidKey::A, Released, now),
            forward(HidKey::A, Released)
        );
        assert!(send(&mut keyboard, HidKey::Escape, Released, now).is_empty());
        assert_eq!(keyboard.passthrough_prompt(), None);
        assert_eq!(keyboard.deadline(), None);
    }

    #[test]
    fn focus_loss_overflow_and_software_menus_cancel_armed_prompt() {
        let now = Instant::now();
        for cancel in [KeyboardEvent::Leave(ID), KeyboardEvent::Overflow] {
            let mut keyboard = focused();
            arm(&mut keyboard, now);
            keyboard.handle(cancel, now);
            assert_eq!(keyboard.passthrough_prompt(), None);
            assert_eq!(keyboard.deadline(), None);
        }
        let mut keyboard = focused();
        arm(&mut keyboard, now);
        keyboard.show_menu(Arc::clone(&keyboard.root));
        assert_eq!(keyboard.passthrough_prompt(), None);
        assert_eq!(keyboard.deadline(), None);
    }

    #[test]
    fn hold_shows_menu_at_deadline_and_release_hides_without_tap() {
        let now = Instant::now();
        let mut keyboard = focused();
        send(&mut keyboard, PREFIX, Pressed, now);
        keyboard.process_deadlines(now + MENU_HOLD_DELAY - Duration::from_nanos(1));
        assert!(keyboard.menu().is_none());
        keyboard.process_deadlines(now + MENU_HOLD_DELAY);
        assert_eq!(keyboard.menu(), Some(Arc::clone(&keyboard.root)));
        assert_eq!(keyboard.deadline(), None);
        assert!(send(&mut keyboard, PREFIX, Released, now + MENU_HOLD_DELAY).is_empty());
        assert!(keyboard.menu().is_none());
        keyboard.process_deadlines(now + Duration::from_secs(10));
    }

    #[test]
    fn action_before_hold_cancels_menu_and_tap_and_repeats_do_not_execute() {
        let now = Instant::now();
        let mut keyboard = focused();
        send(&mut keyboard, PREFIX, Pressed, now);
        assert_eq!(send(&mut keyboard, HidKey::F, Pressed, now), fullscreen());
        assert!(send(&mut keyboard, HidKey::F, Pressed, now).is_empty());
        keyboard.process_deadlines(now + MENU_HOLD_DELAY);
        assert!(keyboard.menu().is_none());
        assert!(send(&mut keyboard, PREFIX, Released, now + MENU_HOLD_DELAY).is_empty());
        assert!(send(&mut keyboard, HidKey::F, Released, now + MENU_HOLD_DELAY).is_empty());
        assert_eq!(keyboard.deadline(), None);
    }

    #[test]
    fn action_hides_held_menu_immediately_and_private_keys_drain_after_prefix_release() {
        let now = Instant::now();
        let mut keyboard = focused();
        send(&mut keyboard, PREFIX, Pressed, now);
        keyboard.process_deadlines(now + MENU_HOLD_DELAY);
        assert!(keyboard.menu().is_some());
        assert_eq!(
            send(&mut keyboard, HidKey::F, Pressed, now + MENU_HOLD_DELAY),
            fullscreen()
        );
        assert!(keyboard.menu().is_none());
        assert!(send(&mut keyboard, PREFIX, Released, now + MENU_HOLD_DELAY).is_empty());
        assert!(send(&mut keyboard, HidKey::B, Pressed, now + MENU_HOLD_DELAY).is_empty());
        assert!(send(&mut keyboard, HidKey::F, Released, now + MENU_HOLD_DELAY).is_empty());
        assert!(send(&mut keyboard, HidKey::B, Released, now + MENU_HOLD_DELAY).is_empty());
        assert_eq!(
            send(&mut keyboard, HidKey::C, Pressed, now + MENU_HOLD_DELAY),
            forward(HidKey::C, Pressed)
        );
    }

    #[test]
    fn prefix_is_ordinary_when_another_key_was_pressed_first() {
        let now = Instant::now();
        let mut keyboard = focused();
        assert_eq!(
            send(&mut keyboard, HidKey::LeftShift, Pressed, now),
            forward(HidKey::LeftShift, Pressed)
        );
        assert_eq!(
            send(&mut keyboard, PREFIX, Pressed, now),
            forward(PREFIX, Pressed)
        );
        assert_eq!(
            send(&mut keyboard, HidKey::LeftShift, Released, now),
            forward(HidKey::LeftShift, Released)
        );
        assert_eq!(
            send(&mut keyboard, HidKey::F, Pressed, now),
            forward(HidKey::F, Pressed)
        );
        assert_eq!(
            send(&mut keyboard, PREFIX, Released, now),
            forward(PREFIX, Released)
        );
        assert_eq!(keyboard.deadline(), None);
    }

    #[test]
    fn action_list_controls_exact_unordered_matching_and_empty_tap_binding() {
        let now = Instant::now();
        let mut keyboard = focused();
        keyboard.root = Arc::new(ActionMenu {
            title: "Custom".into(),
            body: String::new(),
            items: vec![
                ActionBinding::chord(
                    [AppKey::LeftShift],
                    AppKey::V,
                    "Custom action",
                    Action::Command(Command::ToggleInputMode),
                ),
                ActionBinding::tap("Custom tap", Action::Command(Command::ToggleFullscreen)),
            ]
            .into_iter()
            .map(MenuItem::Action)
            .collect(),
        });
        send(&mut keyboard, PREFIX, Pressed, now);
        assert!(send(&mut keyboard, HidKey::F, Pressed, now).is_empty());
        send(&mut keyboard, HidKey::F, Released, now);
        assert!(send(&mut keyboard, HidKey::V, Pressed, now).is_empty());
        assert_eq!(send(&mut keyboard, HidKey::LeftShift, Pressed, now), mode());
        send(&mut keyboard, HidKey::LeftShift, Released, now);
        send(&mut keyboard, HidKey::V, Released, now);
        send(&mut keyboard, PREFIX, Released, now);
        send(&mut keyboard, PREFIX, Pressed, now);
        assert_eq!(send(&mut keyboard, PREFIX, Released, now), fullscreen());
        assert_eq!(keyboard.deadline(), None);
    }

    #[test]
    fn unknown_chord_suppresses_tap_and_releasing_keys_does_not_match_a_shorter_action() {
        let now = Instant::now();
        let mut keyboard = focused();
        send(&mut keyboard, PREFIX, Pressed, now);
        send(&mut keyboard, HidKey::LeftShift, Pressed, now);
        assert!(send(&mut keyboard, HidKey::F, Pressed, now).is_empty());
        assert!(send(&mut keyboard, HidKey::LeftShift, Released, now).is_empty());
        send(&mut keyboard, HidKey::F, Released, now);
        send(&mut keyboard, PREFIX, Released, now);
        keyboard.process_deadlines(now + Duration::from_secs(10));
        assert_eq!(keyboard.deadline(), None);
    }

    #[test]
    fn submenu_remains_after_prefix_release_and_accepts_unprefixed_action() {
        let now = Instant::now();
        let mut keyboard = with_submenu();
        send(&mut keyboard, PREFIX, Pressed, now);
        assert!(send(&mut keyboard, HidKey::A, Pressed, now).is_empty());
        assert_eq!(keyboard.menu().unwrap().title, "Controls");
        send(&mut keyboard, PREFIX, Released, now);
        send(&mut keyboard, HidKey::A, Released, now);
        keyboard.process_deadlines(now + Duration::from_secs(10));
        assert!(keyboard.menu().is_some());
        assert_eq!(
            send(
                &mut keyboard,
                HidKey::F,
                Pressed,
                now + Duration::from_secs(10)
            ),
            fullscreen()
        );
        assert!(keyboard.menu().is_none());
    }

    #[test]
    fn removed_submenu_shortcut_does_not_open_menu_toggle_mode_or_leak_to_target() {
        let now = Instant::now();
        let mut keyboard = focused();
        assert!(send(&mut keyboard, PREFIX, Pressed, now).is_empty());
        assert!(send(&mut keyboard, HidKey::A, Pressed, now).is_empty());
        keyboard.process_deadlines(now + MENU_HOLD_DELAY);
        assert!(keyboard.menu().is_none());
        assert!(send(&mut keyboard, HidKey::A, Released, now + MENU_HOLD_DELAY).is_empty());
        assert!(send(&mut keyboard, PREFIX, Released, now + MENU_HOLD_DELAY).is_empty());
    }

    #[test]
    fn software_menu_closes_on_escape_or_prefix_without_tap_or_hold() {
        let now = Instant::now();
        for close in [HidKey::Escape, PREFIX] {
            let mut keyboard = focused();
            keyboard.show_menu(Arc::clone(&keyboard.root));
            assert!(send(&mut keyboard, close, Pressed, now).is_empty());
            assert!(keyboard.menu().is_none());
            assert!(send(&mut keyboard, close, Released, now).is_empty());
            keyboard.process_deadlines(now + Duration::from_secs(10));
        }
    }

    #[test]
    fn message_dismissal_consumes_the_entire_chord_without_root_shortcuts() {
        let now = Instant::now();
        let mut keyboard = focused();
        keyboard.show_menu(Arc::new(ActionMenu {
            title: "Notice".into(),
            body: "Press Scroll Lock to dismiss.".into(),
            items: Vec::new(),
        }));
        // Ordinary keys cannot invoke the root menu's actions behind a message.
        assert!(send(&mut keyboard, HidKey::F, Pressed, now).is_empty());
        assert!(keyboard.menu().is_some());
        assert!(send(&mut keyboard, HidKey::F, Released, now).is_empty());
        assert!(send(&mut keyboard, PREFIX, Pressed, now).is_empty());
        assert!(keyboard.menu().is_none());
        assert!(send(&mut keyboard, HidKey::F, Pressed, now).is_empty());
        assert!(send(&mut keyboard, PREFIX, Released, now).is_empty());
        assert!(send(&mut keyboard, HidKey::F, Released, now).is_empty());
        keyboard.process_deadlines(now + MENU_HOLD_DELAY);
        assert!(keyboard.menu().is_none());
        assert_eq!(keyboard.deadline(), None);
        assert_eq!(
            send(&mut keyboard, HidKey::F, Pressed, now),
            forward(HidKey::F, Pressed)
        );
    }

    #[test]
    fn automatic_menu_dismissal_checks_identity_and_drains_local_keys() {
        let now = Instant::now();
        let mut keyboard = focused();
        let original = Arc::clone(&keyboard.root);
        let replacement = Arc::new((*original).clone());
        keyboard.show_menu(Arc::clone(&replacement));
        keyboard.hide_menu(&original);
        assert!(Arc::ptr_eq(&keyboard.menu().unwrap(), &replacement));
        assert!(send(&mut keyboard, HidKey::B, Pressed, now).is_empty());
        keyboard.hide_menu(&replacement);
        assert!(keyboard.menu().is_none());
        assert!(send(&mut keyboard, PREFIX, Pressed, now).is_empty());
        assert!(send(&mut keyboard, HidKey::F, Pressed, now).is_empty());
        for key in [HidKey::B, PREFIX, HidKey::F] {
            assert!(send(&mut keyboard, key, Released, now).is_empty());
        }
        assert_eq!(
            send(&mut keyboard, HidKey::F, Pressed, now),
            forward(HidKey::F, Pressed)
        );
    }

    #[test]
    fn software_menu_cancels_pending_hold_and_preserves_existing_target_release() {
        let now = Instant::now();
        let mut keyboard = focused();
        send(&mut keyboard, PREFIX, Pressed, now);
        keyboard.show_menu(Arc::clone(&keyboard.root));
        keyboard.process_deadlines(now + Duration::from_secs(10));
        assert!(keyboard.menu().is_some());

        let mut keyboard = focused();
        assert_eq!(
            send(&mut keyboard, HidKey::A, Pressed, now),
            forward(HidKey::A, Pressed)
        );
        keyboard.show_menu(Arc::clone(&keyboard.root));
        assert_eq!(
            send(&mut keyboard, HidKey::A, Released, now),
            forward(HidKey::A, Released)
        );
        assert_eq!(send(&mut keyboard, HidKey::F, Pressed, now), fullscreen());
        assert!(keyboard.menu().is_none());
    }

    #[test]
    fn submenu_keeps_prefix_implicit_even_before_its_original_release() {
        let now = Instant::now();
        let mut keyboard = with_submenu();
        send(&mut keyboard, PREFIX, Pressed, now);
        send(&mut keyboard, HidKey::A, Pressed, now);
        send(&mut keyboard, HidKey::A, Released, now);
        assert!(keyboard.menu().is_some());
        assert_eq!(send(&mut keyboard, HidKey::F, Pressed, now), fullscreen());
        assert!(keyboard.menu().is_none());
        assert!(send(&mut keyboard, PREFIX, Released, now).is_empty());
        assert!(send(&mut keyboard, HidKey::F, Released, now).is_empty());
        keyboard.process_deadlines(now + Duration::from_secs(10));
    }

    #[test]
    fn focus_loss_keeps_persistent_menus_and_closes_the_held_menu() {
        let now = Instant::now();
        let mut keyboard = focused();
        keyboard.show_menu(Arc::clone(&keyboard.root));
        keyboard.handle(KeyboardEvent::Leave(ID), now);
        assert_eq!(keyboard.menu(), Some(Arc::clone(&keyboard.root)));
        assert_eq!(keyboard.status(), KeyboardStatus::Unfocused);

        let mut keyboard = focused();
        send(&mut keyboard, PREFIX, Pressed, now);
        keyboard.process_deadlines(now + MENU_HOLD_DELAY);
        assert!(keyboard.menu().is_some());
        keyboard.handle(KeyboardEvent::Leave(ID), now + MENU_HOLD_DELAY);
        assert!(keyboard.menu().is_none());
    }

    #[test]
    fn focus_loss_and_overflow_cancel_holds_and_clear_keys() {
        let now = Instant::now();
        for cancel in [KeyboardEvent::Leave(ID), KeyboardEvent::Overflow] {
            let mut keyboard = focused();
            send(&mut keyboard, PREFIX, Pressed, now);
            assert_eq!(
                keyboard.handle(cancel, now + Duration::from_secs(10)),
                vec![Effect::ReleaseAll]
            );
            assert_eq!(keyboard.deadline(), None);
            assert!(keyboard.menu().is_none());
            assert_eq!(keyboard.status(), KeyboardStatus::Unfocused);
        }
    }

    #[test]
    fn independent_keyboards_never_combine_chords_and_status_combines_holds_only() {
        let now = Instant::now();
        let mut keyboard = focused();
        keyboard.handle(KeyboardEvent::Enter(KeyboardId(2)), now);
        send(&mut keyboard, PREFIX, Pressed, now);
        let effects = keyboard.handle(
            KeyboardEvent::Key {
                keyboard: KeyboardId(2),
                key: HidKey::F,
                state: Pressed,
            },
            now,
        );
        assert_eq!(
            effects,
            vec![Effect::Forward {
                keyboard: KeyboardId(2),
                key: HidKey::F,
                state: Pressed
            }]
        );
        assert_eq!(
            keyboard.status(),
            KeyboardStatus::Focused(vec![HidKey::F, PREFIX])
        );
        assert_eq!(send(&mut keyboard, HidKey::F, Pressed, now), fullscreen());
    }

    #[test]
    fn custom_prefix_key_replaces_scroll_lock_for_tap_shortcuts_and_passthrough() {
        let now = Instant::now();
        let mut keyboard = Keyboard::new(MenuKey::Named(HidKey::F10));
        keyboard.handle(KeyboardEvent::Enter(ID), now);
        assert_eq!(keyboard.prefix(), HidKey::F10);

        // ScrollLock is forwarded as an ordinary key.
        assert_eq!(
            send(&mut keyboard, HidKey::ScrollLock, Pressed, now),
            forward(HidKey::ScrollLock, Pressed)
        );
        assert_eq!(
            send(&mut keyboard, HidKey::ScrollLock, Released, now),
            forward(HidKey::ScrollLock, Released)
        );

        // F10 tap toggles input mode.
        assert!(send(&mut keyboard, HidKey::F10, Pressed, now).is_empty());
        assert_eq!(send(&mut keyboard, HidKey::F10, Released, now), mode());

        // F10 + F executes fullscreen shortcut.
        assert!(send(&mut keyboard, HidKey::F10, Pressed, now).is_empty());
        assert_eq!(send(&mut keyboard, HidKey::F, Pressed, now), fullscreen());
        assert!(send(&mut keyboard, HidKey::F, Released, now).is_empty());
        assert!(send(&mut keyboard, HidKey::F10, Released, now).is_empty());

        // F10 + Escape arms passthrough for F10.
        assert!(send(&mut keyboard, HidKey::F10, Pressed, now).is_empty());
        assert!(send(&mut keyboard, HidKey::Escape, Pressed, now).is_empty());
        assert!(send(&mut keyboard, HidKey::F10, Released, now).is_empty());
        assert!(send(&mut keyboard, HidKey::Escape, Released, now).is_empty());
        assert_eq!(
            send(&mut keyboard, HidKey::F10, Pressed, now),
            forward(HidKey::F10, Pressed)
        );
        assert_eq!(
            send(&mut keyboard, HidKey::F10, Released, now),
            forward(HidKey::F10, Released)
        );
    }
}
