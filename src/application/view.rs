//! Zoom/pan presentation state and the persistent Zoom panel.

use super::{
    actions::{ActionMenu, PanStep},
    keyboard::MenuPanel,
};
use crate::video_geometry::Viewport;
use std::sync::Arc;
use wayland_video::Rectangle;

const PAN_FRACTION: f64 = 0.25;
const PAN_FRACTION_CTRL: f64 = 0.5;
const PAN_FRACTION_CTRL_SHIFT: f64 = 1.0;
const WHEEL_PAN_FRACTION: f64 = PAN_FRACTION;
const MAX_WHEEL_ZOOM_STEPS: usize = 10;

#[derive(Clone, Copy, Debug)]
struct MouseDrag {
    last: Option<(f64, f64)>,
}

pub(super) struct View {
    viewport: Viewport,
    last_zoomed: Option<Viewport>,
    pub(super) panel: MenuPanel,
    drag: Option<MouseDrag>,
    zoom_wheel_remainder: f64,
}

impl Default for View {
    fn default() -> Self {
        Self {
            viewport: Viewport::fit(),
            last_zoomed: None,
            panel: MenuPanel::new(super::actions::zoom_menu()),
            drag: None,
            zoom_wheel_remainder: 0.0,
        }
    }
}

impl View {
    pub(super) fn viewport(&self) -> Viewport {
        self.viewport
    }

    pub(super) fn zoom(&self) -> f64 {
        self.viewport.zoom()
    }

    pub(super) fn controls_visible(&self, menu: Option<&Arc<ActionMenu>>) -> bool {
        self.panel.is_visible(menu)
    }

    pub(super) fn zoom_in(&mut self) {
        self.zoom_in_at(None);
    }

    pub(super) fn zoom_in_at(&mut self, view_point: Option<(f64, f64)>) {
        self.set(self.viewport.zoom_in_at(view_point));
    }

    pub(super) fn zoom_out(&mut self) {
        self.zoom_out_at(None);
    }

    pub(super) fn zoom_out_at(&mut self, view_point: Option<(f64, f64)>) {
        self.set(self.viewport.zoom_out_at(view_point));
    }

    pub(super) fn scroll_left(&mut self, step: PanStep) {
        self.pan(-pan_step_fraction(step), 0.0);
    }

    pub(super) fn scroll_right(&mut self, step: PanStep) {
        self.pan(pan_step_fraction(step), 0.0);
    }

    pub(super) fn scroll_up(&mut self, step: PanStep) {
        self.pan(0.0, -pan_step_fraction(step));
    }

    pub(super) fn scroll_down(&mut self, step: PanStep) {
        self.pan(0.0, pan_step_fraction(step));
    }

    pub(super) fn fit(&mut self) {
        self.viewport = Viewport::fit();
    }

    pub(super) fn toggle_fit(&mut self) {
        if self.viewport.is_fit() {
            if let Some(last) = self.last_zoomed {
                self.viewport = last;
            }
        } else {
            self.viewport = Viewport::fit();
        }
    }

    /// Wheel scrolling pans in the direction opposite the delivered wheel
    /// delta, matching the keyboard scroll directions.
    pub(super) fn wheel_scroll(&mut self, delta: f64) {
        if !delta.is_finite() || delta == 0.0 {
            return;
        }
        self.pan(0.0, -delta * WHEEL_PAN_FRACTION);
    }

    /// Ctrl+wheel steps through the fixed zoom levels. Fractional wheel
    /// deltas accumulate so touchpads do not zoom on every tiny motion event.
    pub(super) fn wheel_zoom(&mut self, delta: f64, view_point: Option<(f64, f64)>) {
        if !delta.is_finite() || delta == 0.0 {
            return;
        }
        let steps = if delta.abs() >= 1.0 {
            self.zoom_wheel_remainder = 0.0;
            delta.trunc()
        } else {
            self.zoom_wheel_remainder += delta;
            let steps = self.zoom_wheel_remainder.trunc();
            self.zoom_wheel_remainder -= steps;
            steps
        };
        if steps == 0.0 {
            return;
        }
        let count = (steps.abs() as usize).clamp(1, MAX_WHEEL_ZOOM_STEPS);
        for _ in 0..count {
            if steps > 0.0 {
                self.zoom_in_at(view_point);
            } else {
                self.zoom_out_at(view_point);
            }
        }
    }

    pub(super) fn start_drag(&mut self, position: Option<(f64, f64)>) {
        self.drag = Some(MouseDrag { last: position });
    }

    pub(super) fn end_drag(&mut self) {
        self.drag = None;
    }

    pub(super) fn drag_absolute(&mut self, position: (f64, f64), rectangle: (i32, i32, i32, i32)) {
        let (_, _, width, height) = rectangle;
        if width <= 0 || height <= 0 {
            return;
        }
        let delta = {
            let Some(drag) = self.drag.as_mut() else {
                return;
            };
            let previous = drag.last.replace(position);
            previous.map(|previous| {
                (
                    (position.0 - previous.0) / f64::from(width),
                    (position.1 - previous.1) / f64::from(height),
                )
            })
        };
        if let Some((dx, dy)) = delta {
            // Drag content with the pointer: moving right reveals the left side.
            self.pan(-dx, -dy);
        }
    }

    pub(super) fn drag_relative(&mut self, delta: (f64, f64), rectangle: Option<Rectangle>) {
        if self.drag.is_none() {
            return;
        }
        let Some(rectangle) = rectangle else {
            return;
        };
        let (_, _, width, height) = rectangle.bounds();
        if width <= 0 || height <= 0 {
            return;
        }
        if !delta.0.is_finite() || !delta.1.is_finite() {
            return;
        }
        self.pan(-delta.0 / f64::from(width), -delta.1 / f64::from(height));
    }

    /// Clear transient mouse interaction when Zoom controls are not visible.
    pub(super) fn cancel_mouse_interaction(&mut self) {
        self.drag = None;
        self.zoom_wheel_remainder = 0.0;
    }

    /// Annotate only the presentation copy; panel identity stays stable.
    pub(super) fn present(&self, menu: Arc<ActionMenu>) -> Arc<ActionMenu> {
        if !self.panel.is_visible(Some(&menu)) {
            return menu;
        }
        let mut menu = menu;
        let definition = Arc::make_mut(&mut menu);
        definition.body = if self.viewport.is_fit() {
            format!("Fit ({}%)", percent(self.viewport.zoom()))
        } else {
            format!("Zoom: {}%", percent(self.viewport.zoom()))
        };
        menu
    }

    fn pan(&mut self, dx: f64, dy: f64) {
        let next = self.viewport.pan(dx, dy);
        if next != self.viewport {
            self.viewport = next;
            if !next.is_fit() {
                self.last_zoomed = Some(next);
            }
        }
    }

    fn set(&mut self, viewport: Viewport) {
        self.viewport = viewport;
        if !viewport.is_fit() {
            self.last_zoomed = Some(viewport);
        }
    }
}

fn pan_step_fraction(step: PanStep) -> f64 {
    match step {
        PanStep::Normal => PAN_FRACTION,
        PanStep::Ctrl => PAN_FRACTION_CTRL,
        PanStep::CtrlShift => PAN_FRACTION_CTRL_SHIFT,
    }
}

fn percent(zoom: f64) -> i64 {
    (zoom * 100.0).round() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggle_restores_last_zoom_and_fit_remembers_it() {
        let mut view = View::default();
        assert!(view.viewport().is_fit());
        view.fit();
        view.toggle_fit();
        assert!(view.viewport().is_fit());

        view.zoom_in();
        let zoomed = view.viewport();
        assert!(!zoomed.is_fit());
        view.scroll_right(PanStep::Normal);
        let panned = view.viewport();
        assert_ne!(panned, zoomed);

        view.fit();
        assert!(view.viewport().is_fit());
        view.toggle_fit();
        assert_eq!(view.viewport(), panned);
        view.toggle_fit();
        assert!(view.viewport().is_fit());
    }

    #[test]
    fn zoom_out_to_fit_keeps_last_zoomed_view_for_toggle() {
        let mut view = View::default();
        view.zoom_in();
        view.zoom_in();
        view.zoom_out();
        let last_zoomed = view.viewport();
        view.zoom_out();
        assert!(view.viewport().is_fit());
        view.toggle_fit();
        assert_eq!(view.viewport(), last_zoomed);
    }

    #[test]
    fn zoom_panel_body_tracks_current_zoom() {
        let mut view = View::default();
        let definition = Arc::clone(&view.panel.definition);
        assert_eq!(view.present(definition).body, "Fit (100%)");
        view.zoom_in();
        let definition = Arc::clone(&view.panel.definition);
        assert_eq!(view.present(definition).body, "Zoom: 125%");
        view.fit();
        let definition = Arc::clone(&view.panel.definition);
        assert_eq!(view.present(definition).body, "Fit (100%)");
    }

    #[test]
    fn pan_steps_scale_with_ctrl_and_ctrl_shift() {
        let zoomed_view = || {
            let mut view = View::default();
            for _ in 0..4 {
                view.zoom_in();
            }
            view
        };
        let mut normal = zoomed_view();
        normal.scroll_right(PanStep::Normal);
        assert!((normal.viewport().crop().bounds().0 - 0.4).abs() < 1e-9);

        let mut ctrl = zoomed_view();
        ctrl.scroll_right(PanStep::Ctrl);
        assert!((ctrl.viewport().crop().bounds().0 - 0.5).abs() < 1e-9);

        let mut ctrl_shift = zoomed_view();
        ctrl_shift.scroll_right(PanStep::CtrlShift);
        assert!((ctrl_shift.viewport().crop().bounds().0 - 0.6).abs() < 1e-9);
    }

    #[test]
    fn wheel_scroll_and_ctrl_wheel_zoom_step_presets() {
        let mut view = View::default();
        view.wheel_zoom(1.0, None);
        assert_eq!(view.zoom(), 1.25);
        for expected in [1.5, 2.0, 2.5, 3.0, 3.5, 4.0, 6.0, 8.0] {
            view.wheel_zoom(1.0, None);
            assert_eq!(view.zoom(), expected);
        }
        view.wheel_zoom(0.2, None);
        assert_eq!(view.zoom(), 8.0);
        view.wheel_zoom(-1.0, None);
        assert_eq!(view.zoom(), 6.0);
        view.wheel_zoom(-1.0, None);
        assert_eq!(view.zoom(), 4.0);

        let (_, y0, _, _) = view.viewport().crop().bounds();
        view.wheel_scroll(1.0);
        let (_, y1, _, _) = view.viewport().crop().bounds();
        assert!(y1 <= y0);
        view.wheel_scroll(-1.0);
        assert_eq!(view.viewport().crop().bounds().1, y0);

        let mut anchored = View::default();
        let anchor = (0.25, 0.75);
        let frame_point = anchored.viewport().view_point_to_frame(anchor.0, anchor.1);
        let close = |view: &View| {
            let point = view.viewport().view_point_to_frame(anchor.0, anchor.1);
            (point.0 - frame_point.0).abs() < 1e-12 && (point.1 - frame_point.1).abs() < 1e-12
        };
        anchored.wheel_zoom(1.0, Some(anchor));
        assert!(close(&anchored));
        anchored.wheel_zoom(1.0, Some(anchor));
        assert!(close(&anchored));
        anchored.wheel_zoom(-1.0, Some(anchor));
        assert!(close(&anchored));
    }

    #[test]
    fn mouse_drag_pans_opposite_the_pointer_and_clears_on_menu_close() {
        let mut view = View::default();
        view.cancel_mouse_interaction();
        view.wheel_zoom(1.0, None);
        view.wheel_zoom(1.0, None);
        view.wheel_zoom(1.0, None);
        let (x0, y0, _, _) = view.viewport().crop().bounds();
        let rectangle = Rectangle::new(100, 100, 800, 600).unwrap().bounds();
        view.start_drag(Some((400.0, 300.0)));
        view.drag_absolute((500.0, 350.0), rectangle);
        let (x1, y1, _, _) = view.viewport().crop().bounds();
        assert!(x1 < x0);
        assert!(y1 < y0);
        view.end_drag();
        view.drag_absolute((600.0, 400.0), rectangle);
        assert_eq!(view.viewport().crop().bounds().0, x1);
        view.start_drag(None);
        view.drag_relative((50.0, -25.0), Some(Rectangle::new(0, 0, 800, 600).unwrap()));
        assert_ne!(view.viewport().crop().bounds().0, x1);
        view.cancel_mouse_interaction();
        let before = view.viewport();
        view.drag_relative((50.0, -25.0), Some(Rectangle::new(0, 0, 800, 600).unwrap()));
        assert_eq!(view.viewport(), before);
    }
}
