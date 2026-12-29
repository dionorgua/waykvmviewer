//! Reusable rectangular region selection interaction.
//!
//! Callers supply the hint and accent color; the dialog owns only normalized
//! selection geometry and pointer interaction so screenshots, monitors, and
//! future OCR can reuse the same workflow.

use super::pointer::{Location, PointerEvent};
use crate::{
    hid_input::{ButtonState, MouseButton},
    hid_key::HidKey,
    video_geometry::NormalizedRect,
};
use std::time::{Duration, Instant};

pub(crate) const SCREENSHOT_ACCENT: u32 = 0x44ddee;
const DOUBLE_CLICK_TIME: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_DISTANCE: f64 = 16.0;
const MIN_SELECTION_LOGICAL: f64 = 4.0;
const MOVE_THRESHOLD_LOGICAL: f64 = 3.0;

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
}

#[derive(Clone, Copy, Debug)]
struct InsideClick {
    at: Instant,
    position: (f64, f64),
}

pub(crate) struct RegionSelection {
    request: Request,
    rect: Option<NormalizedRect>,
    drag: Option<Drag>,
    last_inside_click: Option<InsideClick>,
}

impl RegionSelection {
    /// Start the dialog with a previously confirmed normalized rectangle.
    pub(crate) fn with_rect(request: Request, rect: Option<NormalizedRect>) -> Self {
        Self {
            request,
            rect,
            drag: None,
            last_inside_click: None,
        }
    }

    pub(crate) fn accent(&self) -> u32 {
        self.request.accent
    }

    pub(crate) fn rect(&self) -> Option<NormalizedRect> {
        self.rect
    }

    pub(crate) fn hint(&self) -> Option<&str> {
        (self.rect.is_none() && self.drag.is_none()).then_some(self.request.hint.as_str())
    }

    pub(crate) fn handle_pointer(&mut self, event: PointerEvent, now: Instant) -> Option<Outcome> {
        match event {
            PointerEvent::Motion(location) => {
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
                        let (_, _, video_width, video_height) = location.rectangle;
                        let moved_logical = ((point.0 - origin.0) * f64::from(video_width))
                            .hypot((point.1 - origin.1) * f64::from(video_height));
                        if *moved || moved_logical >= MOVE_THRESHOLD_LOGICAL {
                            *moved = true;
                            let x = (ox + point.0 - origin.0).clamp(0.0, 1.0 - width);
                            let y = (oy + point.1 - origin.1).clamp(0.0, 1.0 - height);
                            self.rect = NormalizedRect::new(x, y, width, height);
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
                let location = location?;
                let point = normalized_point_inside(location)?;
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
                    self.drag = Some(Drag::Move {
                        origin: point,
                        original: rect,
                        moved: false,
                    });
                    return None;
                }
                self.last_inside_click = None;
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
                        Drag::Move { .. } => {}
                    }
                }
                self.last_inside_click = None;
                None
            }
        }
    }

    pub(crate) fn handle_key(&mut self, key: HidKey, state: ButtonState) -> Option<Outcome> {
        (key == HidKey::Escape && state == ButtonState::Pressed).then_some(Outcome::Cancelled)
    }

    fn finish_drag(&mut self, location: Option<Location>) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        match drag {
            Drag::Move { moved, .. } => {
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
                .filter(|rect| meets_minimum(*rect, location.rectangle));
                self.rect = rect;
                self.last_inside_click = None;
            }
        }
    }
}

fn normalized_point_raw(location: Location) -> Option<(f64, f64)> {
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
    normalized_point_raw(location).map(|(x, y)| (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
}

fn normalized_point_inside(location: Location) -> Option<(f64, f64)> {
    let (x, y) = normalized_point_raw(location)?;
    (0.0..=1.0).contains(&x).then_some(()).and_then(|()| {
        (0.0..=1.0)
            .contains(&y)
            .then_some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)))
    })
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

fn meets_minimum(rect: NormalizedRect, video: (i32, i32, i32, i32)) -> bool {
    let (_, _, width, height) = rect.bounds();
    width * f64::from(video.2) >= MIN_SELECTION_LOGICAL
        && height * f64::from(video.3) >= MIN_SELECTION_LOGICAL
}

fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::geometry::VideoGeometry;

    fn location(x: f64, y: f64) -> Location {
        Location {
            position: (x, y),
            rectangle: (0, 0, 800, 600),
            geometry: VideoGeometry::capture((800, 600)).unwrap(),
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
    fn letterbox_presses_are_rejected_and_do_not_confirm() {
        let now = Instant::now();
        let mut selection = selection();
        let video = (100, 0, 800, 600);
        let loc = |x: f64, y: f64| Location {
            position: (x, y),
            rectangle: video,
            geometry: VideoGeometry::capture((800, 600)).unwrap(),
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
            selection.handle_key(HidKey::Escape, ButtonState::Pressed),
            Some(Outcome::Cancelled)
        );
        drag(&mut selection, (100.0, 60.0), (101.0, 61.0), now);
        assert_eq!(selection.rect(), None);
        assert_eq!(selection.hint(), Some("Drag to select"));
    }
}
