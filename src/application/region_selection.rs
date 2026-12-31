//! Reusable rectangular region selection interaction.
//!
//! Callers supply the hint and accent color; the dialog owns only normalized
//! selection geometry and pointer interaction so screenshots, monitors, and
//! future OCR can reuse the same workflow.

use super::{
    key_repeat::KeyRepeat,
    pointer::{Location, PointerEvent},
    ui_status::{SelectionFocus, SelectionHandle},
};
use crate::{
    hid_input::{ButtonState, MouseButton},
    hid_key::HidKey,
    video_geometry::NormalizedRect,
};
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};

pub(crate) const SCREENSHOT_ACCENT: u32 = 0x44ddee;
const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_DISTANCE: f64 = 16.0;
const MIN_SELECTION_LOGICAL: f64 = 4.0;
const MIN_SELECTION_TARGET_PIXELS: f64 = 4.0;
const STEP_SHIFT_PIXELS: f64 = 1.0;
const STEP_NORMAL_PIXELS: f64 = 5.0;
const STEP_CTRL_PIXELS: f64 = 30.0;
const STEP_CTRL_SHIFT_PIXELS: f64 = 150.0;
const MOVE_THRESHOLD_LOGICAL: f64 = 3.0;
const HANDLE_HIT_LOGICAL: f64 = 8.0;
const MIN_INTERIOR_LOGICAL: f64 = 8.0;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Request {
    /// RGB accent color (`0xRRGGBB`).
    pub accent: u32,
    pub hint: String,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Outcome {
    Confirmed(NormalizedRect),
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Drag {
    Draw {
        anchor: (f64, f64),
        current: (f64, f64),
    },
    Move {
        origin: (f64, f64),
        original: NormalizedRect,
        moved: bool,
    },
    Resize {
        handle: SelectionHandle,
        origin: (f64, f64),
        original: NormalizedRect,
        moved: bool,
    },
}

#[derive(Clone, Copy, Debug)]
struct InsideClick {
    at: Instant,
    position: (f64, f64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Direction {
    Left,
    Right,
    Up,
    Down,
}

impl Direction {
    fn from_key(key: HidKey) -> Option<Self> {
        match key {
            HidKey::Left | HidKey::H => Some(Self::Left),
            HidKey::Right | HidKey::L => Some(Self::Right),
            HidKey::Up | HidKey::K => Some(Self::Up),
            HidKey::Down | HidKey::J => Some(Self::Down),
            _ => None,
        }
    }
}

pub(crate) struct RegionSelection {
    request: Request,
    target: (u32, u32),
    rect: Option<NormalizedRect>,
    drag: Option<Drag>,
    last_inside_click: Option<InsideClick>,
    focus: SelectionFocus,
    show_readout: bool,
    modifiers: BTreeSet<HidKey>,
    repeat: KeyRepeat<HidKey>,
    hover_handle: Option<SelectionHandle>,
}

impl RegionSelection {
    /// Start the dialog with a previously confirmed normalized rectangle and
    /// the source/target pixel dimensions used for keyboard steps and readout.
    pub(crate) fn with_rect(
        request: Request,
        rect: Option<NormalizedRect>,
        target: (u32, u32),
    ) -> Self {
        Self::with_rect_and_focus(request, rect, target, SelectionFocus::TopLeft)
    }

    pub(crate) fn with_rect_and_focus(
        request: Request,
        rect: Option<NormalizedRect>,
        target: (u32, u32),
        focus: SelectionFocus,
    ) -> Self {
        Self {
            request,
            target,
            rect,
            drag: None,
            last_inside_click: None,
            focus,
            show_readout: true,
            modifiers: BTreeSet::new(),
            repeat: KeyRepeat::default(),
            hover_handle: None,
        }
    }

    pub(crate) fn accent(&self) -> u32 {
        self.request.accent
    }

    pub(crate) fn rect(&self) -> Option<NormalizedRect> {
        self.rect
    }

    pub(crate) fn focus(&self) -> SelectionFocus {
        self.focus
    }

    pub(crate) fn target_dimensions(&self) -> (u32, u32) {
        self.target
    }

    pub(crate) fn pointer_handle(&self) -> Option<SelectionHandle> {
        self.hover_handle
    }

    #[cfg(test)]
    pub(crate) fn hint(&self) -> Option<&str> {
        (self.show_readout && self.rect.is_none() && self.drag.is_none())
            .then_some(self.request.hint.as_str())
    }

    /// One-line OSD readout, or the static hint before a selection exists.
    pub(crate) fn osd_line(&self) -> Option<String> {
        if !self.show_readout {
            return None;
        }
        if let Some(rect) = self.rect {
            let (x, y, width, height) = rect.pixel_bounds(self.target)?;
            let mode = match self.focus {
                SelectionFocus::TopLeft => "TL",
                SelectionFocus::BottomRight => "BR",
                SelectionFocus::Move => "Move",
            };
            Some(format!("({x}, {y}) {width}x{height}  {mode}"))
        } else {
            Some(self.request.hint.clone())
        }
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.repeat.deadline()
    }

    pub(crate) fn process_deadline(&mut self, now: Instant) {
        if let Some(key) = self.repeat.take_due(now)
            && let Some(direction) = Direction::from_key(key)
        {
            self.adjust(direction);
        }
    }

    pub(crate) fn handle_pointer(&mut self, event: PointerEvent, now: Instant) -> Option<Outcome> {
        match event {
            PointerEvent::Motion(location) => {
                let hover = match &self.drag {
                    Some(Drag::Resize { handle, .. }) => Some(*handle),
                    Some(Drag::Draw { .. } | Drag::Move { .. }) => None,
                    None => self.rect.and_then(|rect| hit_handle(location, rect)),
                };
                self.hover_handle = hover;
                let Some(drag) = &mut self.drag else {
                    return None;
                };
                let point = normalized_point_clamped(location)?;
                match drag {
                    Drag::Draw { current, .. } => {
                        *current = point;
                        self.rect = rect_from_draw(*drag);
                    }
                    Drag::Move {
                        origin,
                        original,
                        moved,
                    } => {
                        let (ox, oy, width, height) = original.bounds();
                        let (view_width, view_height) = logical_view_size(location);
                        let moved_logical = ((point.0 - origin.0) * view_width)
                            .hypot((point.1 - origin.1) * view_height);
                        if *moved || moved_logical >= MOVE_THRESHOLD_LOGICAL {
                            *moved = true;
                            let x = (ox + point.0 - origin.0).clamp(0.0, 1.0 - width);
                            let y = (oy + point.1 - origin.1).clamp(0.0, 1.0 - height);
                            self.rect = NormalizedRect::new(x, y, width, height);
                        }
                    }
                    Drag::Resize {
                        handle,
                        origin,
                        original,
                        moved,
                    } => {
                        let (view_width, view_height) = logical_view_size(location);
                        let moved_logical = ((point.0 - origin.0) * view_width)
                            .hypot((point.1 - origin.1) * view_height);
                        if *moved || moved_logical >= MOVE_THRESHOLD_LOGICAL {
                            *moved = true;
                            let min_width = (MIN_SELECTION_LOGICAL / view_width).min(1.0);
                            let min_height = (MIN_SELECTION_LOGICAL / view_height).min(1.0);
                            self.rect = resize_rect(
                                *original,
                                *handle,
                                point.0 - origin.0,
                                point.1 - origin.1,
                                min_width,
                                min_height,
                            );
                        }
                    }
                }
                None
            }
            PointerEvent::Button {
                location,
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            } => {
                self.stop_repeat();
                let location = location?;
                let point = normalized_point_inside(location)?;
                if let Some(rect) = self.rect
                    && let Some(handle) = hit_handle(location, rect)
                {
                    self.last_inside_click = None;
                    self.hover_handle = Some(handle);
                    self.drag = Some(Drag::Resize {
                        handle,
                        origin: point,
                        original: rect,
                        moved: false,
                    });
                    return None;
                }
                if let Some(rect) = self.rect.filter(|rect| contains(*rect, point)) {
                    if let Some(last) = self.last_inside_click
                        && now.saturating_duration_since(last.at) <= DOUBLE_CLICK_TIME
                        && distance(last.position, location.position) <= DOUBLE_CLICK_DISTANCE
                    {
                        self.last_inside_click = None;
                        return Some(Outcome::Confirmed(rect));
                    }
                    self.last_inside_click = Some(InsideClick {
                        at: now,
                        position: location.position,
                    });
                    self.hover_handle = None;
                    self.drag = Some(Drag::Move {
                        origin: point,
                        original: rect,
                        moved: false,
                    });
                    return None;
                }
                self.last_inside_click = None;
                self.hover_handle = None;
                self.rect = None;
                self.drag = Some(Drag::Draw {
                    anchor: point,
                    current: point,
                });
                None
            }
            PointerEvent::Button {
                location,
                button: MouseButton::Left,
                state: ButtonState::Released,
            } => {
                self.finish_drag(location);
                self.hover_handle = location
                    .and_then(|location| self.rect.and_then(|rect| hit_handle(location, rect)));
                None
            }
            PointerEvent::Button { .. }
            | PointerEvent::Wheel { .. }
            | PointerEvent::Relative { .. } => None,
            PointerEvent::Leave => {
                if let Some(drag) = self.drag.take() {
                    match drag {
                        Drag::Draw { .. } => {
                            self.rect = rect_from_draw(drag);
                        }
                        Drag::Move { .. } | Drag::Resize { .. } => {}
                    }
                }
                self.last_inside_click = None;
                self.hover_handle = None;
                None
            }
        }
    }

    /// Keep the current rectangle and mode when the window loses focus, but
    /// stop any local key repeat/drag and forget transient modifier state.
    pub(crate) fn focus_lost(&mut self) {
        self.stop_repeat();
        self.modifiers.clear();
        self.last_inside_click = None;
        if let Some(drag) = self.drag.take()
            && matches!(drag, Drag::Draw { .. })
        {
            self.rect = rect_from_draw(drag);
        }
        self.hover_handle = None;
    }

    pub(crate) fn handle_key(
        &mut self,
        key: HidKey,
        state: ButtonState,
        now: Instant,
    ) -> Option<Outcome> {
        match key {
            HidKey::LeftShift | HidKey::RightShift | HidKey::LeftCtrl | HidKey::RightCtrl => {
                match state {
                    ButtonState::Pressed => {
                        self.modifiers.insert(key);
                    }
                    ButtonState::Released => {
                        self.modifiers.remove(&key);
                    }
                }
                return None;
            }
            _ => {}
        }
        if state != ButtonState::Pressed {
            self.repeat.stop_if_key(&key);
            return None;
        }
        if self.drag.is_some() && !matches!(key, HidKey::Escape | HidKey::O) {
            return None;
        }
        match key {
            HidKey::Escape => {
                self.stop_repeat();
                Some(Outcome::Cancelled)
            }
            HidKey::Enter => {
                if self.rect.is_none() {
                    self.ensure_default_rect();
                    return None;
                }
                let outcome = self.rect.map(Outcome::Confirmed);
                if outcome.is_some() {
                    self.stop_repeat();
                }
                outcome
            }
            HidKey::Tab => {
                self.stop_repeat();
                self.ensure_default_rect();
                self.hover_handle = None;
                self.focus = if self.shift_held() {
                    match self.focus {
                        SelectionFocus::TopLeft => SelectionFocus::Move,
                        SelectionFocus::BottomRight => SelectionFocus::TopLeft,
                        SelectionFocus::Move => SelectionFocus::BottomRight,
                    }
                } else {
                    match self.focus {
                        SelectionFocus::TopLeft => SelectionFocus::BottomRight,
                        SelectionFocus::BottomRight => SelectionFocus::Move,
                        SelectionFocus::Move => SelectionFocus::TopLeft,
                    }
                };
                None
            }
            HidKey::O => {
                self.stop_repeat();
                self.show_readout = !self.show_readout;
                None
            }
            _ => {
                let direction = Direction::from_key(key)?;
                self.ensure_default_rect();
                self.adjust(direction);
                self.repeat.start(key, now);
                None
            }
        }
    }

    fn ensure_default_rect(&mut self) {
        if self.rect.is_none() {
            self.rect = NormalizedRect::new(0.25, 0.25, 0.5, 0.5);
        }
    }

    fn stop_repeat(&mut self) {
        self.repeat.stop();
    }

    fn adjust(&mut self, direction: Direction) {
        let Some(rect) = self.rect else {
            return;
        };
        let adjusted = adjust_rect(rect, direction, self.focus, self.step_pixels(), self.target);
        if let Some(adjusted) = adjusted {
            self.rect = Some(adjusted);
            self.last_inside_click = None;
            self.hover_handle = None;
        }
    }

    fn shift_held(&self) -> bool {
        self.modifiers.contains(&HidKey::LeftShift) || self.modifiers.contains(&HidKey::RightShift)
    }

    fn step_pixels(&self) -> f64 {
        let shift = self.shift_held();
        let ctrl = self.modifiers.contains(&HidKey::LeftCtrl)
            || self.modifiers.contains(&HidKey::RightCtrl);
        match (ctrl, shift) {
            (true, true) => STEP_CTRL_SHIFT_PIXELS,
            (true, false) => STEP_CTRL_PIXELS,
            (false, true) => STEP_SHIFT_PIXELS,
            (false, false) => STEP_NORMAL_PIXELS,
        }
    }

    fn finish_drag(&mut self, location: Option<Location>) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        match drag {
            Drag::Move { moved, .. } | Drag::Resize { moved, .. } => {
                if moved {
                    self.last_inside_click = None;
                }
            }
            Drag::Draw { anchor, .. } => {
                let Some(location) = location else {
                    let rect = rect_from_draw(Drag::Draw {
                        anchor,
                        current: anchor,
                    });
                    self.rect = rect;
                    self.last_inside_click = None;
                    return;
                };
                let Some(point) = normalized_point_clamped(location) else {
                    self.rect = None;
                    self.last_inside_click = None;
                    return;
                };
                let rect = rect_from_draw(Drag::Draw {
                    anchor,
                    current: point,
                })
                .filter(|rect| meets_minimum(*rect, location));
                self.rect = rect;
                self.last_inside_click = None;
            }
        }
    }
}

fn view_point_raw(location: Location) -> Option<(f64, f64)> {
    let (left, top, width, height) = location.rectangle;
    if width <= 0
        || height <= 0
        || !location.position.0.is_finite()
        || !location.position.1.is_finite()
    {
        return None;
    }
    Some((
        (location.position.0 - f64::from(left)) / f64::from(width),
        (location.position.1 - f64::from(top)) / f64::from(height),
    ))
}

fn normalized_point_clamped(location: Location) -> Option<(f64, f64)> {
    let (x, y) = view_point_raw(location)?;
    let (x, y) = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
    Some(location.viewport.view_point_to_frame(x, y))
}

fn normalized_point_inside(location: Location) -> Option<(f64, f64)> {
    let (x, y) = view_point_raw(location)?;
    (0.0..=1.0)
        .contains(&x)
        .then_some(())
        .and_then(|()| (0.0..=1.0).contains(&y).then_some((x, y)))
        .map(|(x, y)| location.viewport.view_point_to_frame(x, y))
}

fn logical_view_size(location: Location) -> (f64, f64) {
    let (_, _, width, height) = location.rectangle;
    let (_, _, crop_width, crop_height) = location.viewport.crop().bounds();
    (
        f64::from(width) / crop_width,
        f64::from(height) / crop_height,
    )
}

fn rect_from_draw(drag: Drag) -> Option<NormalizedRect> {
    let Drag::Draw { anchor, current } = drag else {
        return None;
    };
    let x = anchor.0.min(current.0);
    let y = anchor.1.min(current.1);
    let width = (anchor.0 - current.0).abs();
    let height = (anchor.1 - current.1).abs();
    NormalizedRect::new(x, y, width, height)
}

fn contains(rect: NormalizedRect, point: (f64, f64)) -> bool {
    let (x, y, width, height) = rect.bounds();
    point.0 >= x && point.0 <= x + width && point.1 >= y && point.1 <= y + height
}

fn meets_minimum(rect: NormalizedRect, location: Location) -> bool {
    let (_, _, width, height) = rect.bounds();
    let (view_width, view_height) = logical_view_size(location);
    width * view_width >= MIN_SELECTION_LOGICAL && height * view_height >= MIN_SELECTION_LOGICAL
}

fn hit_handle(location: Location, rect: NormalizedRect) -> Option<SelectionHandle> {
    let (vx, vy, vw, vh) = location.rectangle;
    if vw <= 0 || vh <= 0 {
        return None;
    }
    let (px, py) = location.position;
    if !px.is_finite() || !py.is_finite() {
        return None;
    }
    let vx = f64::from(vx);
    let vy = f64::from(vy);
    let video_right = vx + f64::from(vw);
    let video_bottom = vy + f64::from(vh);
    if px < vx || px > video_right || py < vy || py > video_bottom {
        return None;
    }
    let (nx, ny, nw, nh) = location.viewport.frame_rect_to_view(rect)?.bounds();
    let left = vx + nx * f64::from(vw);
    let top = vy + ny * f64::from(vh);
    let right = vx + (nx + nw) * f64::from(vw);
    let bottom = vy + (ny + nh) * f64::from(vh);
    let width = right - left;
    let height = bottom - top;
    let inward_x = ((width - MIN_INTERIOR_LOGICAL) / 2.0).clamp(0.0, HANDLE_HIT_LOGICAL);
    let inward_y = ((height - MIN_INTERIOR_LOGICAL) / 2.0).clamp(0.0, HANDLE_HIT_LOGICAL);
    let near_left = px >= left - HANDLE_HIT_LOGICAL && px <= left + inward_x;
    let near_right = px >= right - inward_x && px <= right + HANDLE_HIT_LOGICAL;
    let near_top = py >= top - HANDLE_HIT_LOGICAL && py <= top + inward_y;
    let near_bottom = py >= bottom - inward_y && py <= bottom + HANDLE_HIT_LOGICAL;
    if near_left && near_top {
        return Some(SelectionHandle::TopLeft);
    }
    if near_right && near_top {
        return Some(SelectionHandle::TopRight);
    }
    if near_left && near_bottom {
        return Some(SelectionHandle::BottomLeft);
    }
    if near_right && near_bottom {
        return Some(SelectionHandle::BottomRight);
    }
    if near_top && px >= left && px <= right {
        return Some(SelectionHandle::Top);
    }
    if near_bottom && px >= left && px <= right {
        return Some(SelectionHandle::Bottom);
    }
    if near_left && py >= top && py <= bottom {
        return Some(SelectionHandle::Left);
    }
    if near_right && py >= top && py <= bottom {
        return Some(SelectionHandle::Right);
    }
    None
}

fn resize_rect(
    rect: NormalizedRect,
    handle: SelectionHandle,
    dx: f64,
    dy: f64,
    min_width: f64,
    min_height: f64,
) -> Option<NormalizedRect> {
    let (x, y, width, height) = rect.bounds();
    let mut left = x;
    let mut right = x + width;
    let mut top = y;
    let mut bottom = y + height;
    let max_left = (right - min_width).max(0.0);
    let max_top = (bottom - min_height).max(0.0);
    let min_right = (left + min_width).min(1.0);
    let min_bottom = (top + min_height).min(1.0);
    match handle {
        SelectionHandle::TopLeft => {
            left = (left + dx).clamp(0.0, max_left);
            top = (top + dy).clamp(0.0, max_top);
        }
        SelectionHandle::Top => {
            top = (top + dy).clamp(0.0, max_top);
        }
        SelectionHandle::TopRight => {
            right = (right + dx).clamp(min_right, 1.0);
            top = (top + dy).clamp(0.0, max_top);
        }
        SelectionHandle::Right => {
            right = (right + dx).clamp(min_right, 1.0);
        }
        SelectionHandle::BottomRight => {
            right = (right + dx).clamp(min_right, 1.0);
            bottom = (bottom + dy).clamp(min_bottom, 1.0);
        }
        SelectionHandle::Bottom => {
            bottom = (bottom + dy).clamp(min_bottom, 1.0);
        }
        SelectionHandle::BottomLeft => {
            left = (left + dx).clamp(0.0, max_left);
            bottom = (bottom + dy).clamp(min_bottom, 1.0);
        }
        SelectionHandle::Left => {
            left = (left + dx).clamp(0.0, max_left);
        }
    }
    NormalizedRect::new(left, top, right - left, bottom - top)
}

fn adjust_rect(
    rect: NormalizedRect,
    direction: Direction,
    focus: SelectionFocus,
    step_pixels: f64,
    target: (u32, u32),
) -> Option<NormalizedRect> {
    let target_width = f64::from(target.0.max(1));
    let target_height = f64::from(target.1.max(1));
    let (x, y, width, height) = rect.bounds();
    let (dx, dy) = match direction {
        Direction::Left => (-step_pixels / target_width, 0.0),
        Direction::Right => (step_pixels / target_width, 0.0),
        Direction::Up => (0.0, -step_pixels / target_height),
        Direction::Down => (0.0, step_pixels / target_height),
    };
    let min_width = (MIN_SELECTION_TARGET_PIXELS / target_width).min(1.0);
    let min_height = (MIN_SELECTION_TARGET_PIXELS / target_height).min(1.0);
    let (nx, ny, nw, nh) = match focus {
        SelectionFocus::TopLeft => {
            let right = x + width;
            let bottom = y + height;
            let nx = if dx != 0.0 {
                (x + dx).clamp(0.0, (right - min_width).max(0.0))
            } else {
                x
            };
            let ny = if dy != 0.0 {
                (y + dy).clamp(0.0, (bottom - min_height).max(0.0))
            } else {
                y
            };
            (nx, ny, right - nx, bottom - ny)
        }
        SelectionFocus::BottomRight => {
            let nw = if dx != 0.0 {
                (width + dx).clamp(min_width, (1.0 - x).max(min_width))
            } else {
                width
            };
            let nh = if dy != 0.0 {
                (height + dy).clamp(min_height, (1.0 - y).max(min_height))
            } else {
                height
            };
            (x, y, nw, nh)
        }
        SelectionFocus::Move => {
            let nx = if dx != 0.0 {
                (x + dx).clamp(0.0, (1.0 - width).max(0.0))
            } else {
                x
            };
            let ny = if dy != 0.0 {
                (y + dy).clamp(0.0, (1.0 - height).max(0.0))
            } else {
                y
            };
            (nx, ny, width, height)
        }
    };
    NormalizedRect::new(nx, ny, nw, nh)
}

fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::{
        geometry::VideoGeometry,
        key_repeat::{KEY_REPEAT_DELAY, KEY_REPEAT_INTERVAL},
    };

    fn location(x: f64, y: f64) -> Location {
        Location {
            position: (x, y),
            rectangle: (0, 0, 800, 600),
            geometry: VideoGeometry::capture((800, 600)).unwrap(),
            viewport: crate::video_geometry::Viewport::fit(),
        }
    }

    fn motion(x: f64, y: f64) -> PointerEvent {
        PointerEvent::Motion(location(x, y))
    }

    fn button(x: f64, y: f64, state: ButtonState) -> PointerEvent {
        PointerEvent::Button {
            location: Some(location(x, y)),
            button: MouseButton::Left,
            state,
        }
    }

    fn selection() -> RegionSelection {
        RegionSelection::with_rect(
            Request {
                accent: SCREENSHOT_ACCENT,
                hint: "Drag to select".into(),
            },
            None,
            (800, 600),
        )
    }

    fn drag(selection: &mut RegionSelection, from: (f64, f64), to: (f64, f64), now: Instant) {
        selection.handle_pointer(button(from.0, from.1, ButtonState::Pressed), now);
        selection.handle_pointer(motion(to.0, to.1), now);
        selection.handle_pointer(button(to.0, to.1, ButtonState::Released), now);
    }

    #[test]
    fn drag_creates_a_normalized_rectangle_and_hides_the_hint() {
        let now = Instant::now();
        let mut selection = selection();
        assert_eq!(selection.hint(), Some("Drag to select"));
        drag(&mut selection, (100.0, 60.0), (500.0, 360.0), now);
        let (x, y, width, height) = selection.rect().unwrap().bounds();
        assert!((x - 0.125).abs() < 1e-12);
        assert!((y - 0.1).abs() < 1e-12);
        assert!((width - 0.5).abs() < 1e-12);
        assert!((height - 0.5).abs() < 1e-12);
        assert_eq!(selection.hint(), None);
    }

    #[test]
    fn restores_previous_normalized_rect_and_confirms_it_directly() {
        let now = Instant::now();
        let rect = NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap();
        let mut selection = RegionSelection::with_rect(
            Request {
                accent: SCREENSHOT_ACCENT,
                hint: "Drag to select".into(),
            },
            Some(rect),
            (800, 600),
        );
        assert_eq!(selection.rect(), Some(rect));
        assert_eq!(selection.hint(), None);
        selection.handle_pointer(button(400.0, 300.0, ButtonState::Pressed), now);
        selection.handle_pointer(button(400.0, 300.0, ButtonState::Released), now);
        let outcome = selection.handle_pointer(
            button(402.0, 301.0, ButtonState::Pressed),
            now + Duration::from_millis(100),
        );
        assert_eq!(outcome, Some(Outcome::Confirmed(rect)));
    }

    #[test]
    fn enter_creates_default_then_confirms_on_second_press() {
        let now = Instant::now();
        let mut selection = selection();
        assert_eq!(
            selection.handle_key(HidKey::Enter, ButtonState::Pressed, now),
            None
        );
        assert_eq!(
            selection.rect(),
            Some(NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap())
        );
        assert_eq!(
            selection.handle_key(HidKey::Enter, ButtonState::Released, now),
            None
        );
        let expected = selection.rect().unwrap();
        assert_eq!(
            selection.handle_key(HidKey::Enter, ButtonState::Pressed, now),
            Some(Outcome::Confirmed(expected))
        );
    }

    #[test]
    fn restored_rect_can_be_confirmed_without_mouse() {
        let now = Instant::now();
        let rect = NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap();
        let mut selection = RegionSelection::with_rect(
            Request {
                accent: SCREENSHOT_ACCENT,
                hint: "Drag to select".into(),
            },
            Some(rect),
            (800, 600),
        );
        assert_eq!(
            selection.handle_key(HidKey::Enter, ButtonState::Pressed, now),
            Some(Outcome::Confirmed(rect))
        );
    }

    #[test]
    fn pressing_outside_clears_the_old_rectangle_immediately() {
        let now = Instant::now();
        let mut selection = selection();
        drag(&mut selection, (100.0, 60.0), (500.0, 360.0), now);
        assert!(selection.rect().is_some());
        selection.handle_pointer(button(700.0, 500.0, ButtonState::Pressed), now);
        assert_eq!(selection.rect(), None);
        assert_eq!(selection.hint(), None);
        selection.handle_pointer(button(700.0, 500.0, ButtonState::Released), now);
        assert_eq!(selection.rect(), None);
        assert_eq!(selection.hint(), Some("Drag to select"));
    }

    #[test]
    fn pressing_inside_does_not_replace_and_double_click_confirms() {
        let now = Instant::now();
        let mut selection = selection();
        drag(&mut selection, (100.0, 60.0), (500.0, 360.0), now);
        let expected = selection.rect().unwrap();
        selection.handle_pointer(button(300.0, 200.0, ButtonState::Pressed), now);
        assert_eq!(selection.rect(), Some(expected));
        selection.handle_pointer(button(300.0, 200.0, ButtonState::Released), now);
        let outcome = selection.handle_pointer(
            button(302.0, 201.0, ButtonState::Pressed),
            now + Duration::from_millis(100),
        );
        assert_eq!(outcome, Some(Outcome::Confirmed(expected)));
    }

    #[test]
    fn zoomed_pointer_points_map_to_full_frame_coordinates() {
        let mut loc = location(0.0, 0.0);
        loc.rectangle = (0, 0, 800, 600);
        loc.viewport = crate::video_geometry::Viewport::with_center_and_zoom((0.5, 0.5), 2.0);
        assert_eq!(normalized_point_inside(loc), Some((0.25, 0.25)));
        let loc = Location {
            position: (800.0, 600.0),
            ..loc
        };
        assert_eq!(normalized_point_inside(loc), Some((0.75, 0.75)));
        let outside = Location {
            position: (-1.0, 0.0),
            ..loc
        };
        assert_eq!(normalized_point_inside(outside), None);
        let clamped = Location {
            position: (-100.0, -100.0),
            ..loc
        };
        assert_eq!(normalized_point_clamped(clamped), Some((0.25, 0.25)));
    }

    #[test]
    fn letterbox_presses_are_rejected_and_do_not_confirm() {
        let now = Instant::now();
        let mut selection = selection();
        let video = (100, 0, 800, 600);
        let loc = |x: f64, y: f64| Location {
            position: (x, y),
            rectangle: video,
            geometry: VideoGeometry::capture((800, 600)).unwrap(),
            viewport: crate::video_geometry::Viewport::fit(),
        };
        let button_at = |x: f64, y: f64, state| PointerEvent::Button {
            location: Some(loc(x, y)),
            button: MouseButton::Left,
            state,
        };
        selection.handle_pointer(button_at(100.0, 0.0, ButtonState::Pressed), now);
        selection.handle_pointer(PointerEvent::Motion(loc(900.0, 600.0)), now);
        selection.handle_pointer(button_at(900.0, 600.0, ButtonState::Released), now);
        let selected = selection.rect().unwrap();
        assert_eq!(selected.bounds(), (0.0, 0.0, 1.0, 1.0));

        // Clicking in the letterbox bar must neither replace nor confirm.
        assert_eq!(
            selection.handle_pointer(button_at(50.0, 300.0, ButtonState::Pressed), now),
            None
        );
        selection.handle_pointer(button_at(50.0, 300.0, ButtonState::Released), now);
        assert_eq!(
            selection.handle_pointer(button_at(52.0, 301.0, ButtonState::Pressed), now),
            None
        );
        assert_eq!(selection.rect(), Some(selected));
    }

    #[test]
    fn dragging_inside_moves_the_rectangle_without_resizing() {
        let now = Instant::now();
        let mut selection = selection();
        drag(&mut selection, (100.0, 60.0), (500.0, 360.0), now);
        let before = selection.rect().unwrap().bounds();
        selection.handle_pointer(
            button(300.0, 200.0, ButtonState::Pressed),
            now + Duration::from_millis(100),
        );
        selection.handle_pointer(motion(380.0, 260.0), now + Duration::from_millis(120));
        selection.handle_pointer(
            button(380.0, 260.0, ButtonState::Released),
            now + Duration::from_millis(130),
        );
        let after = selection.rect().unwrap().bounds();
        assert!((after.0 - (before.0 + 0.1)).abs() < 1e-12);
        assert!((after.1 - (before.1 + 0.1)).abs() < 1e-12);
        assert!((after.2 - before.2).abs() < 1e-12);
        assert!((after.3 - before.3).abs() < 1e-12);
    }

    #[test]
    fn slow_inside_clicks_do_not_confirm() {
        let now = Instant::now();
        let mut selection = selection();
        drag(&mut selection, (100.0, 60.0), (500.0, 360.0), now);
        let expected = selection.rect().unwrap();
        selection.handle_pointer(button(300.0, 200.0, ButtonState::Pressed), now);
        selection.handle_pointer(button(300.0, 200.0, ButtonState::Released), now);
        let outcome = selection.handle_pointer(
            button(300.0, 200.0, ButtonState::Pressed),
            now + Duration::from_millis(600),
        );
        assert_eq!(outcome, None);
        assert_eq!(selection.rect(), Some(expected));
    }

    #[test]
    fn escape_cancels_and_tiny_drags_are_discarded() {
        let now = Instant::now();
        let mut selection = selection();
        assert_eq!(
            selection.handle_key(HidKey::Escape, ButtonState::Pressed, now),
            Some(Outcome::Cancelled)
        );
        drag(&mut selection, (100.0, 60.0), (101.0, 61.0), now);
        assert_eq!(selection.rect(), None);
        assert_eq!(selection.hint(), Some("Drag to select"));
    }
    fn target_rect(rect: NormalizedRect, target: (u32, u32)) -> (u32, u32, u32, u32) {
        rect.pixel_bounds(target).unwrap()
    }

    fn keyboard_selection(target: (u32, u32)) -> RegionSelection {
        RegionSelection::with_rect(
            Request {
                accent: SCREENSHOT_ACCENT,
                hint: "Drag to select".into(),
            },
            None,
            target,
        )
    }

    fn press(selection: &mut RegionSelection, key: HidKey, now: Instant) -> Option<Outcome> {
        key_press(selection, key, now)
    }

    fn key_press(selection: &mut RegionSelection, key: HidKey, now: Instant) -> Option<Outcome> {
        selection.handle_key(key, ButtonState::Pressed, now)
    }

    fn release(selection: &mut RegionSelection, key: HidKey, now: Instant) {
        let _ = selection.handle_key(key, ButtonState::Released, now);
    }

    #[test]
    fn arrow_or_vim_starts_with_centered_half_size_selection() {
        let now = Instant::now();
        let mut selection = keyboard_selection((640, 480));
        assert_eq!(selection.osd_line(), Some("Drag to select".into()));
        assert_eq!(press(&mut selection, HidKey::Right, now), None);
        assert_eq!(
            target_rect(selection.rect().unwrap(), (640, 480)),
            (165, 120, 315, 240)
        );
        assert_eq!(selection.osd_line(), Some("(165, 120) 315x240  TL".into()));

        let mut vim = keyboard_selection((640, 480));
        press(&mut vim, HidKey::L, now);
        assert_eq!(vim.rect(), selection.rect());
        assert_eq!(vim.focus(), SelectionFocus::TopLeft);
    }

    #[test]
    fn tab_cycles_corner_move_modes_and_shows_mode_in_readout() {
        let now = Instant::now();
        let mut selection = keyboard_selection((640, 480));
        assert_eq!(selection.focus(), SelectionFocus::TopLeft);
        press(&mut selection, HidKey::Tab, now);
        assert_eq!(
            selection.rect(),
            Some(NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap())
        );
        assert_eq!(selection.focus(), SelectionFocus::BottomRight);
        press(&mut selection, HidKey::Tab, now);
        assert_eq!(selection.focus(), SelectionFocus::Move);
        press(&mut selection, HidKey::Tab, now);
        assert_eq!(selection.focus(), SelectionFocus::TopLeft);

        press(&mut selection, HidKey::Tab, now);
        press(&mut selection, HidKey::Left, now);
        let rect = selection.rect().unwrap();
        assert!(selection.osd_line().unwrap().ends_with("  BR"));
        // Pressing Left on the bottom-right corner shrinks width from the right.
        assert_eq!(target_rect(rect, (640, 480)), (160, 120, 315, 240));
    }

    #[test]
    fn shift_tab_reverses_handle_cycle_and_creates_default_when_empty() {
        let now = Instant::now();
        let mut selection = keyboard_selection((640, 480));
        press(&mut selection, HidKey::LeftShift, now);
        press(&mut selection, HidKey::Tab, now);
        assert!(selection.rect().is_some());
        assert_eq!(selection.focus(), SelectionFocus::Move);
        press(&mut selection, HidKey::Tab, now);
        assert_eq!(selection.focus(), SelectionFocus::BottomRight);
        press(&mut selection, HidKey::Tab, now);
        assert_eq!(selection.focus(), SelectionFocus::TopLeft);
        release(&mut selection, HidKey::LeftShift, now);
        press(&mut selection, HidKey::Tab, now);
        assert_eq!(selection.focus(), SelectionFocus::BottomRight);
    }

    #[test]
    fn top_left_bottom_right_and_move_adjust_expected_edges() {
        let now = Instant::now();
        let centered = NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap();
        let initial = |mode| {
            let mut selection = RegionSelection::with_rect(
                Request {
                    accent: SCREENSHOT_ACCENT,
                    hint: "Drag to select".into(),
                },
                Some(centered),
                (640, 480),
            );
            while selection.focus() != mode {
                press(&mut selection, HidKey::Tab, now);
            }
            selection
        };

        let mut tl = initial(SelectionFocus::TopLeft);
        press(&mut tl, HidKey::Left, now);
        assert_eq!(
            target_rect(tl.rect().unwrap(), (640, 480)),
            (155, 120, 325, 240)
        );

        let mut br = initial(SelectionFocus::BottomRight);
        press(&mut br, HidKey::Down, now);
        assert_eq!(
            target_rect(br.rect().unwrap(), (640, 480)),
            (160, 120, 320, 245)
        );

        let mut moving = initial(SelectionFocus::Move);
        press(&mut moving, HidKey::Up, now);
        assert_eq!(
            target_rect(moving.rect().unwrap(), (640, 480)),
            (160, 115, 320, 240)
        );
    }

    #[test]
    fn modifiers_use_fine_normal_coarse_and_very_coarse_steps() {
        let now = Instant::now();
        let centered = NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap();
        let case = |modifiers: &[HidKey]| {
            let mut selection = RegionSelection::with_rect(
                Request {
                    accent: SCREENSHOT_ACCENT,
                    hint: "Drag to select".into(),
                },
                Some(centered),
                (640, 480),
            );
            while selection.focus() != SelectionFocus::Move {
                press(&mut selection, HidKey::Tab, now);
            }
            for &modifier in modifiers {
                press(&mut selection, modifier, now);
            }
            press(&mut selection, HidKey::Left, now);
            target_rect(selection.rect().unwrap(), (640, 480)).0
        };
        assert_eq!(case(&[HidKey::LeftShift]), 159);
        assert_eq!(case(&[]), 155);
        assert_eq!(case(&[HidKey::LeftCtrl]), 130);
        assert_eq!(case(&[HidKey::LeftCtrl, HidKey::LeftShift]), 10);
    }

    #[test]
    fn keyboard_movement_repeats_until_key_release() {
        let now = Instant::now();
        let mut selection = keyboard_selection((640, 480));
        while selection.focus() != SelectionFocus::Move {
            press(&mut selection, HidKey::Tab, now);
        }
        press(&mut selection, HidKey::Right, now);
        assert_eq!(target_rect(selection.rect().unwrap(), (640, 480)).0, 165);
        assert!(selection.deadline().is_some());
        selection.process_deadline(now + KEY_REPEAT_DELAY);
        assert_eq!(target_rect(selection.rect().unwrap(), (640, 480)).0, 170);
        release(&mut selection, HidKey::Right, now + KEY_REPEAT_DELAY);
        assert_eq!(selection.deadline(), None);
        selection.process_deadline(now + KEY_REPEAT_DELAY + KEY_REPEAT_INTERVAL);
        assert_eq!(target_rect(selection.rect().unwrap(), (640, 480)).0, 170);
    }

    #[test]
    fn o_toggles_the_one_line_readout_and_target_coordinates() {
        let now = Instant::now();
        let mut selection = keyboard_selection((640, 480));
        assert!(selection.osd_line().is_some());
        press(&mut selection, HidKey::O, now);
        assert_eq!(selection.osd_line(), None);
        press(&mut selection, HidKey::O, now);
        assert!(selection.osd_line().is_some());
        press(&mut selection, HidKey::Tab, now);
        press(&mut selection, HidKey::Tab, now);
        press(&mut selection, HidKey::Right, now);
        assert_eq!(
            selection.osd_line(),
            Some("(165, 120) 320x240  Move".into())
        );
    }
    #[test]
    fn mouse_handles_cover_corners_and_edges_with_corner_priority() {
        let rect = NormalizedRect::new(0.125, 0.1, 0.5, 0.5).unwrap();
        let hit = |x, y| hit_handle(location(x, y), rect);
        assert_eq!(hit(100.0, 60.0), Some(SelectionHandle::TopLeft));
        assert_eq!(hit(500.0, 360.0), Some(SelectionHandle::BottomRight));
        assert_eq!(hit(500.0, 60.0), Some(SelectionHandle::TopRight));
        assert_eq!(hit(100.0, 360.0), Some(SelectionHandle::BottomLeft));
        assert_eq!(hit(300.0, 60.0), Some(SelectionHandle::Top));
        assert_eq!(hit(300.0, 360.0), Some(SelectionHandle::Bottom));
        assert_eq!(hit(100.0, 200.0), Some(SelectionHandle::Left));
        assert_eq!(hit(500.0, 200.0), Some(SelectionHandle::Right));
        assert_eq!(hit(300.0, 200.0), None);
        assert_eq!(hit(900.0, 200.0), None);
    }

    #[test]
    fn mouse_drag_resizes_from_corner_and_edge_and_updates_hover() {
        let now = Instant::now();
        let mut selection = selection();
        drag(&mut selection, (100.0, 60.0), (500.0, 360.0), now);
        selection.handle_pointer(motion(600.0, 200.0), now);
        assert_eq!(selection.pointer_handle(), None);

        // Drag the right edge from x=500 to x=600.
        selection.handle_pointer(button(500.0, 200.0, ButtonState::Pressed), now);
        selection.handle_pointer(motion(600.0, 200.0), now);
        selection.handle_pointer(button(600.0, 200.0, ButtonState::Released), now);
        assert_eq!(
            target_rect(selection.rect().unwrap(), (800, 600)),
            (100, 60, 500, 300)
        );
        assert_eq!(selection.pointer_handle(), Some(SelectionHandle::Right));

        // Drag the top-left corner from (100, 60) to (50, 30).
        selection.handle_pointer(button(100.0, 60.0, ButtonState::Pressed), now);
        selection.handle_pointer(motion(50.0, 30.0), now);
        selection.handle_pointer(button(50.0, 30.0, ButtonState::Released), now);
        assert_eq!(
            target_rect(selection.rect().unwrap(), (800, 600)),
            (50, 30, 550, 330)
        );
        assert_eq!(selection.pointer_handle(), Some(SelectionHandle::TopLeft));
    }

    #[test]
    fn mouse_inside_move_uses_distance_threshold_and_preserves_double_click() {
        let now = Instant::now();
        let mut clicked = selection();
        drag(&mut clicked, (100.0, 60.0), (500.0, 360.0), now);
        let original = clicked.rect().unwrap();

        // A sub-threshold jitter must not start a move or cancel double-click.
        clicked.handle_pointer(button(300.0, 200.0, ButtonState::Pressed), now);
        clicked.handle_pointer(motion(301.0, 201.0), now);
        clicked.handle_pointer(button(301.0, 201.0, ButtonState::Released), now);
        assert_eq!(clicked.rect(), Some(original));
        let outcome = clicked.handle_pointer(
            button(302.0, 202.0, ButtonState::Pressed),
            now + Duration::from_millis(100),
        );
        assert_eq!(outcome, Some(Outcome::Confirmed(original)));

        // A real inside drag moves the rectangle and does not confirm until a
        // fresh pair of clicks.
        let mut moving = selection();
        drag(&mut moving, (100.0, 60.0), (500.0, 360.0), now);
        moving.handle_pointer(button(300.0, 200.0, ButtonState::Pressed), now);
        moving.handle_pointer(motion(350.0, 230.0), now);
        moving.handle_pointer(button(350.0, 230.0, ButtonState::Released), now);
        assert_eq!(
            target_rect(moving.rect().unwrap(), (800, 600)),
            (150, 90, 400, 300)
        );
        assert_eq!(
            moving.handle_pointer(
                button(350.0, 230.0, ButtonState::Pressed),
                now + Duration::from_millis(100),
            ),
            None
        );
    }
    #[test]
    fn focus_loss_keeps_rect_and_mode_but_clears_repeat_and_modifiers() {
        let now = Instant::now();
        let mut selection = keyboard_selection((640, 480));
        press(&mut selection, HidKey::Tab, now); // creates centered rect, focus BR
        press(&mut selection, HidKey::LeftShift, now);
        press(&mut selection, HidKey::Left, now);
        assert_eq!(selection.focus(), SelectionFocus::BottomRight);
        let rect = selection.rect().unwrap();
        assert_eq!(target_rect(rect, (640, 480)), (160, 120, 319, 240));
        assert!(selection.deadline().is_some());

        selection.focus_lost();
        assert_eq!(selection.focus(), SelectionFocus::BottomRight);
        assert_eq!(selection.rect(), Some(rect));
        assert_eq!(selection.deadline(), None);

        // Shift state was cleared, so the next move uses the plain 5 px step.
        press(&mut selection, HidKey::Left, now);
        assert_eq!(
            target_rect(selection.rect().unwrap(), (640, 480)),
            (160, 120, 314, 240)
        );
    }
    #[test]
    fn narrow_selection_keeps_interior_for_move_and_double_click() {
        let now = Instant::now();
        let mut selection = selection();
        let narrow =
            NormalizedRect::new(100.0 / 800.0, 100.0 / 600.0, 300.0 / 800.0, 12.0 / 600.0).unwrap();
        selection.rect = Some(narrow);
        let center_y = 106.0;
        assert_eq!(hit_handle(location(250.0, center_y), narrow), None);
        assert_eq!(
            hit_handle(location(250.0, 95.0), narrow),
            Some(SelectionHandle::Top)
        );
        assert_eq!(
            hit_handle(location(250.0, 115.0), narrow),
            Some(SelectionHandle::Bottom)
        );
        assert_eq!(
            hit_handle(location(95.0, center_y), narrow),
            Some(SelectionHandle::Left)
        );
        // Double-click in the preserved interior confirms instead of resizing.
        selection.handle_pointer(button(250.0, center_y, ButtonState::Pressed), now);
        selection.handle_pointer(button(250.0, center_y, ButtonState::Released), now);
        let outcome = selection.handle_pointer(
            button(250.0, center_y, ButtonState::Pressed),
            now + Duration::from_millis(100),
        );
        assert_eq!(outcome, Some(Outcome::Confirmed(narrow)));
    }

    #[test]
    fn keyboard_adjustments_are_blocked_during_pointer_drag_except_o_and_escape() {
        let now = Instant::now();
        let mut selection = selection();
        drag(&mut selection, (100.0, 60.0), (500.0, 360.0), now);
        let original = selection.rect().unwrap();
        selection.handle_pointer(button(500.0, 200.0, ButtonState::Pressed), now);
        assert!(selection.drag.is_some());
        press(&mut selection, HidKey::Right, now);
        press(&mut selection, HidKey::Tab, now);
        press(&mut selection, HidKey::Enter, now);
        assert_eq!(selection.rect(), Some(original));
        assert_eq!(selection.focus(), SelectionFocus::TopLeft);
        press(&mut selection, HidKey::O, now);
        assert_eq!(selection.osd_line(), None);
        assert_eq!(
            selection.handle_key(HidKey::Escape, ButtonState::Pressed, now),
            Some(Outcome::Cancelled)
        );
    }

    #[test]
    fn osd_readout_uses_capture_floor_ceil_pixel_bounds() {
        let rect =
            NormalizedRect::new(10.6 / 640.0, 10.6 / 480.0, 50.0 / 640.0, 30.0 / 480.0).unwrap();
        let selection = RegionSelection::with_rect(
            Request {
                accent: SCREENSHOT_ACCENT,
                hint: "Drag to select".into(),
            },
            Some(rect),
            (640, 480),
        );
        assert_eq!(selection.osd_line(), Some("(10, 10) 51x31  TL".into()));
        assert_eq!(rect.pixel_bounds((640, 480)), Some((10, 10, 51, 31)));
    }
}
