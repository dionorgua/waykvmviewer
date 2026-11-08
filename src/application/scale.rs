//! Runtime scaling settings and the persistent keyboard-driven Scale panel.

use super::{
    actions::{Action, ActionBinding, ActionMenu, Command, MenuItem},
    geometry::{AspectSelection, ScaleMode, ScaleSettings, VideoGeometry},
    keyboard::MenuPanel,
};
use crate::hid_key::HidKey;
use std::sync::Arc;

pub(super) struct Scale {
    pub settings: ScaleSettings,
    pub panel: MenuPanel,
}

impl Default for Scale {
    fn default() -> Self {
        Self {
            settings: ScaleSettings::default(),
            panel: MenuPanel::new(ActionMenu {
                title: "Scale".into(),
                body: String::new(),
                items: vec![
                    MenuItem::Action(ActionBinding::new(
                        [HidKey::A],
                        "Auto",
                        Action::Command(Command::SetAspect(AspectSelection::Auto)),
                    )),
                    MenuItem::Action(ActionBinding::new(
                        [HidKey::Digit1],
                        "16:9",
                        Action::Command(Command::SetAspect(AspectSelection::SixteenNine)),
                    )),
                    MenuItem::Action(ActionBinding::new(
                        [HidKey::Digit2],
                        "4:3",
                        Action::Command(Command::SetAspect(AspectSelection::FourThree)),
                    )),
                    MenuItem::Separator,
                    MenuItem::Action(ActionBinding::new(
                        [HidKey::S],
                        "Scale to aspect",
                        Action::Command(Command::ToggleScaleToAspect),
                    )),
                ],
            }),
        }
    }
}

impl Scale {
    pub(super) fn set_aspect(&mut self, aspect: AspectSelection) {
        self.settings.aspect = aspect;
        self.panel.request();
    }

    pub(super) fn toggle_scaling(&mut self) {
        self.settings.mode = match self.settings.mode {
            ScaleMode::ScaleToAspect => ScaleMode::PreserveCaptureAspect,
            ScaleMode::PreserveCaptureAspect => ScaleMode::ScaleToAspect,
        };
        self.panel.request();
    }

    /// Annotate only the presentation copy; keyboard panel identity stays stable.
    pub(super) fn present(
        &self,
        menu: Arc<ActionMenu>,
        geometry: Option<VideoGeometry>,
    ) -> Arc<ActionMenu> {
        if !self.panel.is_visible(Some(&menu)) {
            return menu;
        }
        let mut menu = menu;
        let definition = Arc::make_mut(&mut menu);
        definition.body = if geometry.is_some() {
            "Esc or Scroll Lock closes."
        } else {
            "Geometry unavailable\n\nEsc or Scroll Lock closes."
        }
        .into();
        if self.settings.aspect == AspectSelection::Auto
            && let Some(geometry) = geometry
        {
            let (width, height) = geometry.transformation.content_aspect_ratio().components();
            for binding in definition.bindings_mut() {
                if binding.action == Action::Command(Command::SetAspect(AspectSelection::Auto)) {
                    binding.name = format!("Auto ({width}:{height})");
                }
            }
        }
        menu.with_checks(|action| match action {
            Action::Command(Command::SetAspect(aspect)) => Some(self.settings.aspect == *aspect),
            Action::Command(Command::ToggleScaleToAspect) => {
                Some(self.settings.mode == ScaleMode::ScaleToAspect)
            }
            _ => None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::geometry::AspectRatio;
    use crate::application::keyboard::Keyboard;

    #[test]
    fn presentation_refreshes_geometry_and_checks_without_replacing_keyboard_identity() {
        let mut scale = Scale::default();
        let mut keyboard = Keyboard::default();
        scale.panel.request();
        scale.panel.show_requested(&mut keyboard);
        let original = keyboard.menu().unwrap();
        assert!(scale.panel.is_visible(Some(&original)));
        for (source, expected) in [(None, "16:9"), (Some(AspectRatio::FOUR_THREE), "4:3")] {
            let geometry = VideoGeometry {
                transformation: scale.settings.calculate((1920, 1080), source).unwrap(),
                source_dimensions: (1920, 1080),
            };
            let menu = scale.present(Arc::clone(&original), Some(geometry));
            assert_eq!(
                menu.bindings().next().unwrap().name,
                format!("Auto ({expected})")
            );
            assert!(!menu.body.contains("Content aspect:"));
            assert_eq!(
                menu.bindings()
                    .map(|binding| binding.checked)
                    .collect::<Vec<_>>(),
                [Some(true), Some(false), Some(false), Some(true)]
            );
            assert!(Arc::ptr_eq(&keyboard.menu().unwrap(), &original));
            assert!(original.body.is_empty());
        }
        let controls = super::super::actions::main_menu();
        assert!(Arc::ptr_eq(
            &scale.present(Arc::clone(&controls), None),
            &controls
        ));
        assert!(!scale.panel.is_visible(Some(&controls)));
        assert!(!scale.panel.is_visible(None));
    }

    #[test]
    fn manual_settings_update_geometry_and_menu_even_without_source_metadata() {
        let mut scale = Scale::default();
        let mut keyboard = Keyboard::default();
        scale.set_aspect(AspectSelection::FourThree);
        scale.toggle_scaling();
        scale.panel.show_requested(&mut keyboard);
        let geometry = VideoGeometry {
            transformation: scale.settings.calculate((1920, 1080), None).unwrap(),
            source_dimensions: (1920, 1080),
        };
        assert_eq!(
            geometry.transformation.abs_mouse_area().bounds(),
            (0.125, 0.0, 0.75, 1.0)
        );
        let menu = scale.present(keyboard.menu().unwrap(), Some(geometry));
        assert_eq!(menu.body, "Esc or Scroll Lock closes.");
        assert_eq!(menu.bindings().next().unwrap().name, "Auto");
        assert!(!menu.body.contains("Content aspect:"));
        assert_eq!(
            menu.bindings()
                .map(|binding| binding.checked)
                .collect::<Vec<_>>(),
            [Some(false), Some(false), Some(true), Some(false)]
        );
        scale.set_aspect(AspectSelection::Auto);
        let fallback = scale.settings.calculate((1280, 1024), None).unwrap();
        assert_eq!(fallback.content_aspect_ratio().components(), (5, 4));
        assert_eq!(
            fallback.abs_mouse_area(),
            crate::application::geometry::AbsMouseArea::WHOLE_FRAME
        );
    }
}
