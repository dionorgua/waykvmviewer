//! Runtime scaling settings and the persistent keyboard-driven Scale panel.

use super::{
    actions::{Action, ActionBinding, ActionMenu, Command, MenuItem},
    geometry::{
        AspectSelection, ScaleMode, ScaleSettings, ScalerGeometryStatus, VideoGeometry,
        aspect_ratio,
    },
    keyboard::MenuPanel,
};
use crate::{hid_key::HidKey, video_geometry::NormalizedRect};
use std::{fmt, sync::Arc};

/// Round only display values; input and presentation retain fractional geometry.
#[derive(PartialEq, Eq)]
struct PixelRect {
    x: i64,
    y: i64,
    width: i64,
    height: i64,
}

fn pixel_rect(area: NormalizedRect, dimensions: (u32, u32)) -> PixelRect {
    let (x, y, width, height) = area.bounds();
    let pixels = |fraction: f64, size: u32| (fraction * f64::from(size)).round() as i64;
    PixelRect {
        x: pixels(x, dimensions.0),
        y: pixels(y, dimensions.1),
        width: pixels(width, dimensions.0),
        height: pixels(height, dimensions.1),
    }
}

impl fmt::Display for PixelRect {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "{}x{} px at ({}, {})",
            self.width, self.height, self.x, self.y,
        )
    }
}

impl ScalerGeometryStatus {
    fn describe(self, model: &str) -> String {
        let geometry = match self {
            Self::Unavailable => return String::new(),
            Self::Current(geometry) | Self::Retained(geometry) => geometry,
        };
        let (source_width, source_height) = geometry.source_dimensions;
        let (output_width, output_height) = geometry.output_dimensions;
        let mut text = format!("{model}:\n  Resolution: {source_width}x{source_height}");
        if geometry.source_dimensions != geometry.output_dimensions {
            text.push_str(&format!(" → {output_width}x{output_height}"));
        }
        text.push_str(" px\n");
        if let Some(cropped) = geometry
            .cropped_source()
            .map(|area| pixel_rect(area, geometry.source_dimensions))
            .filter(|area| {
                *area != pixel_rect(NormalizedRect::WHOLE_FRAME, geometry.source_dimensions)
            })
        {
            text.push_str(&format!("  Overscan  : {cropped}\n"));
        }
        let content = pixel_rect(geometry.mapping.visible_area, geometry.output_dimensions);
        if content != pixel_rect(NormalizedRect::WHOLE_FRAME, geometry.output_dimensions) {
            text.push_str(&format!("  Content   : {content}\n"));
        }
        text
    }
}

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
                    MenuItem::Action(ActionBinding::new(
                        [HidKey::Digit3],
                        "16:10",
                        Action::Command(Command::SetAspect(AspectSelection::SixteenTen)),
                    )),
                    MenuItem::Action(ActionBinding::new(
                        [HidKey::Digit4],
                        "5:4",
                        Action::Command(Command::SetAspect(AspectSelection::FiveFour)),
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
        scaler: Option<(&str, ScalerGeometryStatus)>,
    ) -> Arc<ActionMenu> {
        if !self.panel.is_visible(Some(&menu)) {
            return menu;
        }
        let mut menu = menu;
        let definition = Arc::make_mut(&mut menu);
        definition.body = if geometry.is_none() {
            "Geometry unavailable".into()
        } else {
            String::new()
        };
        if let Some(details) = scaler
            .map(|(model, scaler)| scaler.describe(model))
            .filter(|details| !details.is_empty())
        {
            definition.items.push(MenuItem::Separator);
            definition
                .items
                .extend(details.lines().map(|line| MenuItem::Text(line.into())));
        }
        if let Some((width, height)) =
            geometry.and_then(|geometry| aspect_ratio(geometry.source_dimensions))
        {
            let (width, height) = match (width, height) {
                (8, 5) => (16, 10),
                (9, 5) => (18, 10),
                ratio => ratio,
            };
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
    use crate::application::geometry::{AspectRatio, ScalerGeometry};
    use crate::application::keyboard::Keyboard;
    use crate::video_geometry::TargetGeometry;

    #[test]
    fn presentation_refreshes_geometry_and_checks_without_replacing_keyboard_identity() {
        let mut scale = Scale::default();
        let mut keyboard = Keyboard::default();
        scale.panel.request();
        scale.panel.show_requested(&mut keyboard);
        let original = keyboard.menu().unwrap();
        assert!(scale.panel.is_visible(Some(&original)));
        for (dimensions, expected) in [
            (None, "16:9"),
            (Some((800, 600)), "4:3"),
            (Some((1920, 1200)), "16:10"),
            (Some((1800, 1000)), "18:10"),
        ] {
            let geometry = VideoGeometry {
                transformation: scale
                    .settings
                    .calculate(
                        (1920, 1080),
                        dimensions.and_then(|(width, height)| AspectRatio::new(width, height)),
                    )
                    .unwrap(),
                source_dimensions: dimensions.unwrap_or((1920, 1080)),
            };
            let menu = scale.present(Arc::clone(&original), Some(geometry), None);
            assert_eq!(
                menu.bindings().next().unwrap().name,
                format!("Auto ({expected})")
            );
            assert!(!menu.body.contains("Content aspect:"));
            assert!(!menu.body.contains("Scaler mapping"));
            assert!(!menu.body.contains("Cropped source"));
            assert!(!menu.body.contains("Image on output:"));
            assert_eq!(
                menu.bindings()
                    .map(|binding| binding.checked)
                    .collect::<Vec<_>>(),
                [
                    Some(true),
                    Some(false),
                    Some(false),
                    Some(false),
                    Some(false),
                    Some(true)
                ]
            );
            assert!(Arc::ptr_eq(&keyboard.menu().unwrap(), &original));
            assert!(original.body.is_empty());
        }
        let controls = super::super::actions::main_menu();
        assert!(Arc::ptr_eq(
            &scale.present(Arc::clone(&controls), None, None),
            &controls
        ));
        assert!(!scale.panel.is_visible(Some(&controls)));
        assert!(!scale.panel.is_visible(None));
    }

    #[test]
    fn manual_settings_update_geometry_and_menu_even_without_source_metadata() {
        let mut scale = Scale::default();
        let mut keyboard = Keyboard::default();
        scale.set_aspect(AspectSelection::FiveFour);
        scale.toggle_scaling();
        scale.panel.show_requested(&mut keyboard);
        let geometry = VideoGeometry {
            transformation: scale.settings.calculate((1920, 1080), None).unwrap(),
            source_dimensions: (1920, 1080),
        };
        assert_eq!(
            geometry.transformation.abs_mouse_area().bounds(),
            (0.1484375, 0.0, 0.703125, 1.0)
        );
        let menu = scale.present(keyboard.menu().unwrap(), Some(geometry), None);
        assert!(menu.body.is_empty());
        assert_eq!(menu.bindings().next().unwrap().name, "Auto (16:9)");
        assert!(!menu.body.contains("Content aspect:"));
        assert_eq!(
            menu.bindings()
                .map(|binding| binding.checked)
                .collect::<Vec<_>>(),
            [
                Some(false),
                Some(false),
                Some(false),
                Some(false),
                Some(true),
                Some(false)
            ]
        );
        scale.set_aspect(AspectSelection::Auto);
        let fallback = scale.settings.calculate((1280, 1024), None).unwrap();
        assert_eq!(fallback.content_aspect_ratio().components(), (5, 4));
        assert_eq!(
            fallback.abs_mouse_area(),
            crate::application::geometry::AbsMouseArea::WHOLE_FRAME
        );
    }

    #[test]
    fn inactive_auto_label_tracks_the_source_instead_of_the_selected_preset() {
        let mut scale = Scale::default();
        scale.set_aspect(AspectSelection::SixteenTen);
        for (dimensions, expected) in [
            ((1280, 1024), "Auto (5:4)"),
            ((1920, 1200), "Auto (16:10)"),
            ((1800, 1000), "Auto (18:10)"),
            ((800, 600), "Auto (4:3)"),
        ] {
            let geometry = VideoGeometry {
                transformation: scale
                    .settings
                    .calculate((1920, 1080), AspectRatio::new(dimensions.0, dimensions.1))
                    .unwrap(),
                source_dimensions: dimensions,
            };
            let menu = scale.present(Arc::clone(&scale.panel.definition), Some(geometry), None);
            assert_eq!(menu.bindings().next().unwrap().name, expected);
            let selected = menu
                .bindings()
                .find(|binding| {
                    binding.checked == Some(true)
                        && matches!(binding.action, Action::Command(Command::SetAspect(_)))
                })
                .unwrap();
            assert_eq!(selected.name, "16:10");
        }
    }

    fn scaler_geometry(mapping: TargetGeometry) -> ScalerGeometry {
        ScalerGeometry {
            source_dimensions: (1920, 1080),
            output_dimensions: (1920, 1080),
            mapping,
        }
    }

    fn overscanned_mapping() -> TargetGeometry {
        TargetGeometry {
            full_area: NormalizedRect::new(-1.0 / 18.0, -1.0 / 18.0, 10.0 / 9.0, 10.0 / 9.0)
                .unwrap(),
            visible_area: NormalizedRect::WHOLE_FRAME,
        }
    }

    fn details(menu: &ActionMenu) -> String {
        let mut text = String::new();
        for item in &menu.items {
            if let MenuItem::Text(line) = item {
                text.push_str(line);
                text.push('\n');
            }
        }
        text
    }

    #[test]
    fn scaler_section_names_the_model_and_only_shows_non_default_geometry() {
        use super::super::geometry::Transformation;

        let scale = Scale::default();
        for (info, expected_rows) in [
            (
                scaler_geometry(TargetGeometry::uncropped(NormalizedRect::WHOLE_FRAME)),
                "  Resolution: 1920x1080 px\n",
            ),
            (
                scaler_geometry(overscanned_mapping()),
                "  Resolution: 1920x1080 px\n  Overscan  : 1728x972 px at (96, 54)\n",
            ),
            (
                ScalerGeometry {
                    source_dimensions: (1280, 1024),
                    ..scaler_geometry(TargetGeometry::uncropped(
                        NormalizedRect::new(
                            449.0 / 1920.0,
                            464.0 / 1080.0,
                            1395.0 / 1920.0,
                            517.0 / 1080.0,
                        )
                        .unwrap(),
                    ))
                },
                "  Resolution: 1280x1024 → 1920x1080 px\n  Content   : 1395x517 px at (449, 464)\n",
            ),
            (
                scaler_geometry(TargetGeometry {
                    full_area: NormalizedRect::new(2.0 / 9.0, 2.0 / 9.0, 5.0 / 9.0, 5.0 / 9.0)
                        .unwrap(),
                    visible_area: NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap(),
                }),
                "  Resolution: 1920x1080 px\n  Overscan  : 1728x972 px at (96, 54)\n  Content   : 960x540 px at (480, 270)\n",
            ),
            (
                scaler_geometry(TargetGeometry {
                    full_area: NormalizedRect::new(
                        -23.0 / 180.0,
                        13.0 / 90.0,
                        5.0 / 9.0,
                        10.0 / 9.0,
                    )
                    .unwrap(),
                    visible_area: NormalizedRect::new(-0.1, 0.2, 0.5, 1.0).unwrap(),
                }),
                "  Resolution: 1920x1080 px\n  Overscan  : 1728x972 px at (96, 54)\n  Content   : 960x1080 px at (-192, 216)\n",
            ),
            (
                scaler_geometry(TargetGeometry {
                    full_area: NormalizedRect::new(1.0, 0.0, 10.0 / 9.0, 10.0 / 9.0).unwrap(),
                    visible_area: NormalizedRect::new(19.0 / 18.0, 1.0 / 18.0, 1.0, 1.0).unwrap(),
                }),
                "  Resolution: 1920x1080 px\n  Overscan  : 1728x972 px at (96, 54)\n  Content   : 1920x1080 px at (2027, 60)\n",
            ),
        ] {
            let video = VideoGeometry {
                transformation: Transformation::with_geometry(
                    info.mapping,
                    AspectRatio::new(info.source_dimensions.0, info.source_dimensions.1).unwrap(),
                )
                .unwrap(),
                source_dimensions: info.source_dimensions,
            };
            let menu = scale.present(
                Arc::clone(&scale.panel.definition),
                Some(video),
                Some(("Example scaler", ScalerGeometryStatus::Current(info))),
            );
            let text = details(&menu);
            assert_eq!(text, format!("Example scaler:\n{expected_rows}"));
            assert!(menu.body.is_empty());
            assert!(!text.contains("Esc or Scroll Lock"));
            let last_setting = menu
                .items
                .iter()
                .rposition(|item| matches!(item, MenuItem::Action(_)))
                .unwrap();
            let first_detail = menu
                .items
                .iter()
                .position(|item| matches!(item, MenuItem::Text(_)))
                .unwrap();
            assert!(last_setting < first_detail);
        }
    }

    #[test]
    fn scale_details_keep_the_same_rows_when_aspect_or_freshness_changes() {
        let mut scale = Scale::default();
        let info = scaler_geometry(overscanned_mapping());
        let menu = |scale: &Scale, video, scaler| {
            scale.present(
                Arc::clone(&scale.panel.definition),
                video,
                Some(("Example scaler", scaler)),
            )
        };
        let retained = details(&menu(&scale, None, ScalerGeometryStatus::Retained(info)));
        assert!(!retained.contains("Scaler mapping"));
        let unknown = menu(&scale, None, ScalerGeometryStatus::Unavailable);
        assert!(details(&unknown).is_empty());
        assert_eq!(unknown.items.len(), scale.panel.definition.items.len());

        scale.set_aspect(AspectSelection::FourThree);
        scale.toggle_scaling();
        let video = VideoGeometry {
            transformation: scale.settings.calculate((1280, 720), None).unwrap(),
            source_dimensions: info.source_dimensions,
        };
        let overridden = details(&menu(
            &scale,
            Some(video),
            ScalerGeometryStatus::Current(info),
        ));
        assert!(!overridden.contains("Scaler mapping"));
        assert_eq!(overridden, retained);
        assert_eq!(
            details(&menu(
                &scale,
                Some(video),
                ScalerGeometryStatus::Retained(info)
            )),
            overridden
        );
        assert!(
            details(&menu(
                &scale,
                Some(video),
                ScalerGeometryStatus::Unavailable
            ))
            .is_empty()
        );
    }
}
