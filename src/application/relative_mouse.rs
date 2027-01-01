//! Relative mouse sensitivity settings and host/target geometry normalization.

use super::{
    actions::{Action, ActionBinding, ActionMenu, Command, MenuItem},
    geometry::VideoGeometry,
    keyboard::MenuPanel,
    shortcut::AppKey,
};
use crate::hid_input::RelativeMotion;
use std::sync::Arc;
use wayland_video::Rectangle;

/// Predefined sensitivity multipliers. Values above one speed up relative motion.
pub(super) const SENSITIVITY_STEPS: [f64; 9] = [0.5, 0.67, 0.75, 0.8, 1.0, 1.25, 1.5, 2.0, 3.0];
const DEFAULT_SENSITIVITY: usize = 4;
const SENSITIVITY_KEYS: [AppKey; 9] = [
    AppKey::Digit1,
    AppKey::Digit2,
    AppKey::Digit3,
    AppKey::Digit4,
    AppKey::Digit5,
    AppKey::Digit6,
    AppKey::Digit7,
    AppKey::Digit8,
    AppKey::Digit9,
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct MotionScale {
    pub(super) x: f64,
    pub(super) y: f64,
}

impl MotionScale {
    pub(super) const ONE: Self = Self { x: 1.0, y: 1.0 };

    pub(super) fn apply(self, motion: RelativeMotion) -> RelativeMotion {
        RelativeMotion {
            dx: motion.dx * self.x,
            dy: motion.dy * self.y,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    rectangle: Rectangle,
    geometry: VideoGeometry,
}

/// Relative mouse settings shared by the Mouse panel and input routing.
pub(super) struct RelativeMouse {
    auto: bool,
    sensitivity: usize,
    layout: Option<Layout>,
    zoom: f64,
    pub(super) panel: MenuPanel,
}

impl Default for RelativeMouse {
    fn default() -> Self {
        let mut items = vec![
            MenuItem::Action(ActionBinding::new(
                AppKey::A,
                "Auto speed",
                Action::Command(Command::ToggleMouseAutoScale),
            )),
            MenuItem::Separator,
            MenuItem::Text("Sensitivity".into()),
        ];
        items.extend(
            SENSITIVITY_KEYS
                .into_iter()
                .zip(SENSITIVITY_STEPS)
                .enumerate()
                .map(|(index, (key, value))| {
                    MenuItem::Action(ActionBinding::new(
                        key,
                        format!("{}%", percent(value)),
                        Action::Command(Command::SetMouseSensitivity(index as u8)),
                    ))
                }),
        );
        items.push(MenuItem::Separator);
        items.push(MenuItem::Action(ActionBinding::new(
            AppKey::C,
            "Show local mouse cursor",
            Action::Command(Command::ToggleLocalMouseCursor),
        )));
        items.push(MenuItem::Action(ActionBinding::new(
            AppKey::J,
            "Mouse jiggler",
            Action::Command(Command::ToggleJiggler),
        )));
        items.push(MenuItem::Action(ActionBinding::new(
            AppKey::W,
            "Win98 absolute HID fix",
            Action::Command(Command::ToggleWin98Workaround),
        )));
        Self {
            auto: true,
            sensitivity: DEFAULT_SENSITIVITY,
            layout: None,
            zoom: 1.0,
            panel: MenuPanel::new(ActionMenu {
                title: "Mouse".into(),
                body: String::new(),
                items,
            }),
        }
    }
}

impl RelativeMouse {
    pub(super) fn auto(&self) -> bool {
        self.auto
    }

    pub(super) fn toggle_auto(&mut self) {
        self.auto = !self.auto;
    }

    pub(super) fn set_sensitivity(&mut self, index: u8) {
        self.sensitivity = usize::from(index).min(SENSITIVITY_STEPS.len() - 1);
    }

    #[cfg(test)]
    pub(super) fn sensitivity_percent(&self) -> String {
        format!("{}%", percent(self.sensitivity()))
    }

    /// Annotate only the presentation copy; panel identity stays stable.
    pub(super) fn present(&self, menu: Arc<ActionMenu>) -> Arc<ActionMenu> {
        if !self.panel.is_visible(Some(&menu)) {
            return menu;
        }
        let mut menu = menu;
        let definition = Arc::make_mut(&mut menu);
        for binding in definition.bindings_mut() {
            if binding.action == Action::Command(Command::ToggleMouseAutoScale) {
                binding.name = format!("Auto speed ({})", self.auto_label());
            }
        }
        menu.with_checks(|action| match action {
            Action::Command(Command::ToggleMouseAutoScale) => Some(self.auto()),
            Action::Command(Command::SetMouseSensitivity(index)) => {
                Some(usize::from(*index) == self.sensitivity)
            }
            _ => None,
        })
    }

    /// The auto value is displayed even when auto is disabled.
    pub(super) fn auto_label(&self) -> String {
        let scale = self.auto_scale().unwrap_or_else(|| self.zoom_scale());
        let x = percent(scale.x);
        let y = percent(scale.y);
        if x == y {
            format!("{x}%")
        } else {
            format!("x={x}%, y={y}%")
        }
    }

    /// A missing rectangle or geometry retains the last usable layout.
    pub(super) fn update_layout(
        &mut self,
        rectangle: Option<Rectangle>,
        geometry: Option<VideoGeometry>,
    ) {
        if let (Some(rectangle), Some(geometry)) = (rectangle, geometry) {
            self.layout = Some(Layout {
                rectangle,
                geometry,
            });
        }
    }

    pub(super) fn set_zoom(&mut self, zoom: f64) {
        if zoom.is_finite() && zoom >= 1.0 {
            self.zoom = zoom;
        }
    }

    pub(super) fn motion_scale(&self) -> MotionScale {
        let zoom_scale = self.zoom_scale();
        let base = if self.auto {
            self.auto_scale().unwrap_or(zoom_scale)
        } else {
            zoom_scale
        };
        let sensitivity = self.sensitivity();
        MotionScale {
            x: base.x * sensitivity,
            y: base.y * sensitivity,
        }
    }

    fn zoom_scale(&self) -> MotionScale {
        MotionScale {
            x: 1.0 / self.zoom,
            y: 1.0 / self.zoom,
        }
    }

    #[cfg(test)]
    fn apply(&self, motion: RelativeMotion) -> RelativeMotion {
        self.motion_scale().apply(motion)
    }

    fn sensitivity(&self) -> f64 {
        SENSITIVITY_STEPS[self.sensitivity]
    }

    fn auto_scale(&self) -> Option<MotionScale> {
        let layout = self.layout?;
        let (_, _, video_width, video_height) = layout.rectangle.bounds();
        let (_, _, area_width, area_height) =
            layout.geometry.transformation.abs_mouse_area().bounds();
        let (source_width, source_height) = layout.geometry.source_dimensions;

        let video_width = f64::from(video_width);
        let video_height = f64::from(video_height);
        let source_width = f64::from(source_width);
        let source_height = f64::from(source_height);
        if ![
            video_width,
            video_height,
            area_width,
            area_height,
            source_width,
            source_height,
        ]
        .into_iter()
        .all(f64::is_finite)
            || video_width <= 0.0
            || video_height <= 0.0
            || area_width <= 0.0
            || area_height <= 0.0
            || source_width <= 0.0
            || source_height <= 0.0
        {
            return None;
        }

        let x = source_width / (video_width * area_width * self.zoom);
        let y = source_height / (video_height * area_height * self.zoom);
        (x.is_finite() && x > 0.0 && y.is_finite() && y > 0.0).then_some(MotionScale { x, y })
    }
}

fn percent(value: f64) -> i64 {
    (value * 100.0).round() as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::actions::Binding;
    use crate::application::geometry::{AbsMouseArea, AspectRatio, Transformation};
    use crate::video_geometry::TargetGeometry;

    fn rectangle(width: i32, height: i32) -> Rectangle {
        Rectangle::new(0, 0, width, height).unwrap()
    }

    fn geometry(full: (f64, f64, f64, f64), source: (u32, u32)) -> VideoGeometry {
        VideoGeometry {
            transformation: Transformation::new(
                AbsMouseArea::new(full.0, full.1, full.2, full.3).unwrap(),
                AspectRatio::SIXTEEN_NINE,
            )
            .unwrap(),
            source_dimensions: source,
        }
    }

    fn geometry_with_visible(
        full: (f64, f64, f64, f64),
        visible: (f64, f64, f64, f64),
        source: (u32, u32),
    ) -> VideoGeometry {
        VideoGeometry {
            transformation: Transformation::with_geometry(
                TargetGeometry {
                    full_area: AbsMouseArea::new(full.0, full.1, full.2, full.3).unwrap(),
                    visible_area: AbsMouseArea::new(visible.0, visible.1, visible.2, visible.3)
                        .unwrap(),
                },
                AspectRatio::SIXTEEN_NINE,
            )
            .unwrap(),
            source_dimensions: source,
        }
    }

    fn assert_scale(actual: MotionScale, expected: (f64, f64)) {
        assert!((actual.x - expected.0).abs() < 1e-12, "{actual:?}");
        assert!((actual.y - expected.1).abs() < 1e-12, "{actual:?}");
    }

    #[test]
    fn auto_scale_tracks_host_logical_size_and_target_resolution() {
        let mut mouse = RelativeMouse::default();
        for (width, height, expected) in [
            (3840, 2160, (0.5, 0.5)),
            (2560, 1440, (0.75, 0.75)),
            (1920, 1080, (1.0, 1.0)),
        ] {
            mouse.update_layout(
                Some(rectangle(width, height)),
                Some(geometry((0.0, 0.0, 1.0, 1.0), (1920, 1080))),
            );
            assert_scale(mouse.auto_scale().unwrap(), expected);
        }
    }

    #[test]
    fn auto_scale_uses_the_full_area_instead_of_visible_crop() {
        let mut mouse = RelativeMouse::default();
        mouse.update_layout(
            Some(rectangle(1920, 1080)),
            Some(geometry_with_visible(
                (0.0, 0.0, 1.0, 1.0),
                (0.25, 0.25, 0.5, 0.5),
                (1920, 1080),
            )),
        );
        assert_scale(mouse.auto_scale().unwrap(), (1.0, 1.0));

        mouse.update_layout(
            Some(rectangle(1920, 1080)),
            Some(geometry((0.125, 0.0, 0.75, 1.0), (1920, 1080))),
        );
        assert_scale(mouse.auto_scale().unwrap(), (4.0 / 3.0, 1.0));
    }

    #[test]
    fn invalid_dimensions_fall_back_to_one_and_display_hundred_percent() {
        let mut mouse = RelativeMouse::default();
        mouse.update_layout(
            Some(rectangle(1920, 1080)),
            Some(geometry((0.0, 0.0, 1.0, 1.0), (0, 0))),
        );
        assert_eq!(mouse.auto_scale(), None);
        assert_eq!(mouse.auto_label(), "100%");
        assert_eq!(
            mouse.apply(RelativeMotion { dx: 4.0, dy: -2.0 }),
            RelativeMotion { dx: 4.0, dy: -2.0 }
        );
    }

    #[test]
    fn stale_layout_is_retained_when_new_geometry_is_unavailable() {
        let mut mouse = RelativeMouse::default();
        mouse.update_layout(
            Some(rectangle(2560, 1440)),
            Some(geometry((0.0, 0.0, 1.0, 1.0), (1920, 1080))),
        );
        mouse.update_layout(Some(rectangle(800, 600)), None);
        assert_scale(mouse.auto_scale().unwrap(), (0.75, 0.75));
        mouse.update_layout(None, Some(geometry((0.0, 0.0, 1.0, 1.0), (640, 480))));
        assert_scale(mouse.auto_scale().unwrap(), (0.75, 0.75));
    }

    #[test]
    fn zoom_scales_relative_motion_and_auto_label() {
        let geometry = geometry((0.0, 0.0, 1.0, 1.0), (1920, 1080));
        let rectangle = rectangle(1920, 1080);
        let motion = RelativeMotion { dx: 12.0, dy: -8.0 };

        let mut automatic = RelativeMouse::default();
        automatic.update_layout(Some(rectangle), Some(geometry));
        automatic.set_zoom(2.0);
        assert_eq!(automatic.auto_label(), "50%");
        assert_eq!(
            automatic.apply(motion),
            RelativeMotion { dx: 6.0, dy: -4.0 }
        );

        let mut manual = RelativeMouse::default();
        manual.update_layout(Some(rectangle), Some(geometry));
        manual.toggle_auto();
        manual.set_zoom(2.0);
        assert_eq!(manual.auto_label(), "50%");
        assert_eq!(manual.apply(motion), RelativeMotion { dx: 6.0, dy: -4.0 });
    }

    #[test]
    fn auto_off_keeps_the_auto_label_but_applies_only_sensitivity() {
        let mut mouse = RelativeMouse::default();
        mouse.update_layout(
            Some(rectangle(3840, 2160)),
            Some(geometry((0.0, 0.0, 1.0, 1.0), (1920, 1080))),
        );
        assert_eq!(mouse.auto_label(), "50%");
        assert_eq!(
            mouse.apply(RelativeMotion { dx: 10.0, dy: 20.0 }),
            RelativeMotion { dx: 5.0, dy: 10.0 }
        );

        mouse.toggle_auto();
        assert_eq!(mouse.auto_label(), "50%");
        assert_eq!(
            mouse.apply(RelativeMotion { dx: 10.0, dy: 20.0 }),
            RelativeMotion { dx: 10.0, dy: 20.0 }
        );

        mouse.set_sensitivity(2);
        assert_eq!(mouse.sensitivity_percent(), "75%");
        assert_eq!(
            mouse.apply(RelativeMotion { dx: 10.0, dy: 20.0 }),
            RelativeMotion { dx: 7.5, dy: 15.0 }
        );
    }

    #[test]
    fn auto_off_with_matching_sensitivity_matches_auto_on() {
        let geometry = geometry((0.0, 0.0, 1.0, 1.0), (1920, 1080));
        let rectangle = rectangle(3840, 2160);
        let motion = RelativeMotion { dx: 12.0, dy: -8.0 };

        let mut automatic = RelativeMouse::default();
        automatic.update_layout(Some(rectangle), Some(geometry));
        let mut manual = RelativeMouse::default();
        manual.update_layout(Some(rectangle), Some(geometry));
        manual.toggle_auto();
        manual.set_sensitivity(0);
        assert_eq!(manual.sensitivity_percent(), "50%");
        assert_eq!(
            automatic.apply(motion),
            RelativeMotion { dx: 6.0, dy: -4.0 }
        );
        assert_eq!(manual.apply(motion), automatic.apply(motion));
    }

    #[test]
    fn percent_comparison_happens_after_rounding_each_axis() {
        let mut mouse = RelativeMouse::default();
        mouse.update_layout(
            Some(rectangle(2000, 2000)),
            Some(geometry((0.0, 0.0, 1.0, 1.0), (1492, 1508))),
        );
        assert_eq!(mouse.auto_label(), "75%");

        mouse.update_layout(
            Some(rectangle(2000, 2000)),
            Some(geometry((0.0, 0.0, 1.0, 1.0), (1492, 1540))),
        );
        assert_eq!(mouse.auto_label(), "x=75%, y=77%");
    }

    #[test]
    fn sensitivity_steps_use_the_agreed_values_and_clamp() {
        let mut mouse = RelativeMouse::default();
        assert_eq!(mouse.sensitivity_percent(), "100%");
        mouse.set_sensitivity(3);
        assert_eq!(mouse.sensitivity_percent(), "80%");
        mouse.set_sensitivity(0);
        assert_eq!(mouse.sensitivity_percent(), "50%");
        mouse.set_sensitivity(8);
        assert_eq!(mouse.sensitivity_percent(), "300%");
        mouse.set_sensitivity(100);
        assert_eq!(mouse.sensitivity_percent(), "300%");
    }

    #[test]
    fn panel_lists_cursor_jiggler_and_win98_fix_in_order() {
        let mouse = RelativeMouse::default();
        let bindings: Vec<_> = mouse.panel.definition.bindings().collect();
        let cursor = bindings
            .iter()
            .position(|binding| binding.action == Action::Command(Command::ToggleLocalMouseCursor))
            .unwrap();
        let win98 = bindings
            .iter()
            .position(|binding| binding.action == Action::Command(Command::ToggleWin98Workaround))
            .unwrap();
        assert_eq!(cursor + 2, win98);
        assert_eq!(bindings[cursor + 1].shortcut, Binding::key(AppKey::J));
        assert_eq!(
            bindings[cursor + 1].action,
            Action::Command(Command::ToggleJiggler)
        );
        assert_eq!(bindings[cursor].shortcut, Binding::key(AppKey::C));
        assert_eq!(bindings[cursor].name, "Show local mouse cursor");
    }

    #[test]
    fn panel_marks_auto_and_selected_sensitivity() {
        let mut mouse = RelativeMouse::default();
        let menu = mouse.present(Arc::clone(&mouse.panel.definition));
        let auto = menu
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::ToggleMouseAutoScale))
            .unwrap();
        assert_eq!(menu.title, "Mouse");
        assert!(
            menu.items
                .iter()
                .any(|item| matches!(item, MenuItem::Text(text) if text == "Sensitivity"))
        );
        assert_eq!(auto.name, "Auto speed (100%)");
        assert_eq!(auto.checked, Some(true));
        let selected = menu
            .bindings()
            .find(|binding| {
                binding.checked == Some(true)
                    && matches!(
                        binding.action,
                        Action::Command(Command::SetMouseSensitivity(_))
                    )
            })
            .unwrap();
        assert_eq!(selected.name, "100%");

        mouse.toggle_auto();
        mouse.set_sensitivity(2);
        let menu = mouse.present(Arc::clone(&mouse.panel.definition));
        let auto = menu
            .bindings()
            .find(|binding| binding.action == Action::Command(Command::ToggleMouseAutoScale))
            .unwrap();
        assert_eq!(auto.checked, Some(false));
        let selected = menu
            .bindings()
            .find(|binding| {
                binding.checked == Some(true)
                    && matches!(
                        binding.action,
                        Action::Command(Command::SetMouseSensitivity(_))
                    )
            })
            .unwrap();
        assert_eq!(selected.name, "75%");
    }
}
