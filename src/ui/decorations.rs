//! SCTK's window frame, seat capabilities, and local pointer controls.

use super::{Ui, buffers::SurfaceBuffer, text::TextRenderer};
use crate::{
    application::{
        input_capture::CaptureId,
        pointer::{
            Layout as PointerLayout, Location, PointerEvent as ApplicationPointerEvent,
            RelativeEvent,
        },
        ui_status::{RegionSelectionStatus, SelectionHandle},
    },
    hid_input::{ButtonState, MouseButton},
};
use smithay_client_toolkit::{
    compositor::{CompositorState, Region},
    reexports::{
        csd_frame::{DecorationsFrame, FrameAction, FrameClick, ResizeEdge},
        protocols::xdg::shell::client::xdg_toplevel,
    },
    seat::{
        Capability, SeatHandler, SeatState,
        pointer::{
            AxisScroll, BTN_LEFT, BTN_MIDDLE, BTN_RIGHT, CursorIcon, PointerData, PointerEvent,
            PointerEventKind, PointerHandler, ThemeSpec, ThemedPointer,
        },
    },
    shell::{
        WaylandSurface,
        xdg::{
            fallback_frame::FallbackFrame,
            window::{DecorationMode, Window, WindowConfigure},
        },
    },
    shm::Shm,
    subcompositor::SubcompositorState,
};
use std::{io, num::NonZeroU32, sync::Arc, time::Duration};
use wayland_client::{
    Connection, Proxy, QueueHandle,
    protocol::{wl_pointer, wl_seat, wl_shm, wl_subsurface, wl_surface},
};

pub(super) fn content_cursor_hidden(status: &crate::application::ui_status::UiStatus) -> bool {
    status.video_problem.is_none() && !status.show_local_mouse_cursor && !status.zoom_controls
}

/// Per-seat focus and last applied cursor. Settings/video changes can update a
/// stationary pointer, while decoration cursors keep their normal shapes.
pub(super) struct LocalPointer {
    themed: ThemedPointer,
    focus: Option<CursorFocus>,
    applied: Option<Option<CursorIcon>>,
}

#[derive(Clone, Copy)]
enum CursorFocus {
    Content((f64, f64)),
    Decoration(CursorIcon),
}

impl CursorFocus {
    fn icon(
        self,
        hide_content: bool,
        layout: Option<PointerLayout>,
        relative_capture: bool,
    ) -> Option<CursorIcon> {
        match self {
            Self::Content(position)
                if hide_content
                    && (relative_capture
                        || pointer_location(position, layout)
                            .is_some_and(Location::is_in_target_area)) =>
            {
                None
            }
            Self::Content(_) => Some(CursorIcon::Default),
            Self::Decoration(icon) => Some(icon),
        }
    }

    fn icon_with_selection(
        self,
        hide_content: bool,
        layout: Option<PointerLayout>,
        relative_capture: bool,
        region_selection: Option<RegionSelectionStatus>,
    ) -> Option<CursorIcon> {
        if let Some(selection) = region_selection
            && let Self::Content(position) = self
        {
            if let Some(handle) = selection.pointer_handle {
                return Some(selection_handle_cursor(handle));
            }
            let inside = selection.rect.is_some_and(|rect| {
                layout.is_some_and(|layout| selection_contains(position, layout, rect))
            });
            return Some(if inside {
                CursorIcon::Move
            } else {
                CursorIcon::Crosshair
            });
        }
        self.icon(hide_content, layout, relative_capture)
    }
}

fn selection_handle_cursor(handle: SelectionHandle) -> CursorIcon {
    match handle {
        SelectionHandle::TopLeft | SelectionHandle::BottomRight => CursorIcon::NwseResize,
        SelectionHandle::TopRight | SelectionHandle::BottomLeft => CursorIcon::NeswResize,
        SelectionHandle::Left | SelectionHandle::Right => CursorIcon::EwResize,
        SelectionHandle::Top | SelectionHandle::Bottom => CursorIcon::NsResize,
    }
}

fn selection_contains(
    position: (f64, f64),
    layout: PointerLayout,
    selection: crate::video_geometry::NormalizedRect,
) -> bool {
    let (left, top, width, height) = layout.rectangle.bounds();
    if width <= 0 || height <= 0 {
        return false;
    }
    let Some(view_selection) = layout.viewport.frame_rect_to_view(selection) else {
        return false;
    };
    let x = (position.0 - f64::from(left)) / f64::from(width);
    let y = (position.1 - f64::from(top)) / f64::from(height);
    let (x0, y0, width, height) = view_selection.bounds();
    (0.0..=1.0).contains(&x)
        && (0.0..=1.0).contains(&y)
        && x >= x0
        && x <= x0 + width
        && y >= y0
        && y <= y0 + height
}

fn pointer_location(position: (f64, f64), layout: Option<PointerLayout>) -> Option<Location> {
    layout.map(|layout| layout.location(position))
}

impl LocalPointer {
    pub(super) fn pointer(&self) -> &wl_pointer::WlPointer {
        self.themed.pointer()
    }

    fn refresh(
        &mut self,
        conn: &Connection,
        hide_content: bool,
        layout: Option<PointerLayout>,
        relative_capture: bool,
        region_selection: Option<RegionSelectionStatus>,
    ) {
        let Some(focus) = self.focus else { return };
        let icon =
            focus.icon_with_selection(hide_content, layout, relative_capture, region_selection);
        if self.applied == Some(icon) {
            return;
        }
        let result = match icon {
            Some(icon) => self.themed.set_cursor(conn, icon),
            None => self.themed.hide_cursor(),
        };
        match result {
            Ok(()) => self.applied = Some(icon),
            Err(error) => log::debug!("Cannot set window cursor: {error}"),
        }
    }
}

struct TitleOverlay {
    subsurface: wl_subsurface::WlSubsurface,
    surface: wl_surface::WlSurface,
    buffer: Option<SurfaceBuffer>,
    renderer: TextRenderer,
    shm: Shm,
    scale: i32,
    header_height: u32,
    position: (i32, i32),
    dirty: bool,
    shown: bool,
}

impl TitleOverlay {
    fn new(
        window: &Window,
        compositor: &CompositorState,
        subcompositor: &SubcompositorState,
        shm: &Shm,
        qh: &QueueHandle<Ui>,
    ) -> io::Result<Self> {
        let (subsurface, surface) =
            subcompositor.create_subsurface(window.wl_surface().clone(), qh);
        subsurface.set_sync();
        let region = Region::new(compositor).map_err(io::Error::other)?;
        surface.set_input_region(Some(region.wl_region()));
        let renderer = TextRenderer::new()?;
        Ok(Self {
            subsurface,
            surface,
            buffer: None,
            renderer,
            shm: Shm::from(shm.wl_shm().clone()),
            scale: 1,
            header_height: 0,
            position: (0, 0),
            dirty: true,
            shown: false,
        })
    }

    fn configure(
        &mut self,
        scale: i32,
        header_height: u32,
        position: (i32, i32),
    ) -> io::Result<()> {
        let dirty =
            self.scale != scale || self.header_height != header_height || self.buffer.is_none();
        self.scale = scale;
        self.header_height = header_height;
        if self.position != position {
            self.position = position;
            self.dirty = true;
        }
        if dirty {
            self.render()?;
        }
        Ok(())
    }

    fn set_scale(&mut self, scale: i32) {
        if self.scale != scale {
            self.scale = scale;
            let _ = self.render();
        }
    }

    fn render(&mut self) -> io::Result<()> {
        if self.header_height == 0 {
            log::debug!("TitleOverlay::render: header_height is 0!");
            return Ok(());
        }
        let (text_width, mut shaped) =
            self.renderer
                .layout_title("waykvmviewer", self.header_height, self.scale);
        let logical_size = (text_width.max(1) + 4, self.header_height.max(1));
        log::debug!(
            "TitleOverlay::render: logical_size={logical_size:?}, scale={}",
            self.scale
        );
        let mut buffer = SurfaceBuffer::new(
            &self.shm,
            logical_size,
            self.scale,
            wl_shm::Format::Argb8888,
        )?;
        buffer.paint(|pixels, size| self.renderer.paint_title(&mut shaped, pixels, size))?;
        self.buffer = Some(buffer);
        self.dirty = true;
        Ok(())
    }

    fn draw(&mut self) -> io::Result<()> {
        if !self.dirty && self.shown {
            return Ok(());
        }
        let Some(buffer) = &self.buffer else {
            log::debug!("TitleOverlay::draw: buffer is None!");
            return Ok(());
        };
        log::debug!(
            "TitleOverlay::draw: pos={:?}, scale={}",
            self.position,
            self.scale,
        );
        if self.surface.version() >= 3 {
            self.surface.set_buffer_scale(self.scale);
        }
        self.subsurface
            .set_position(self.position.0, self.position.1);
        buffer.attach(&self.surface)?;
        if self.surface.version() >= 4 {
            self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        } else {
            self.surface.damage(0, 0, i32::MAX, i32::MAX);
        }
        self.surface.commit();
        self.shown = true;
        self.dirty = false;
        Ok(())
    }

    fn hide(&mut self) {
        if self.shown {
            self.surface.attach(None, 0, 0);
            self.surface.commit();
            self.shown = false;
        }
    }
}

impl Drop for TitleOverlay {
    fn drop(&mut self) {
        self.subsurface.destroy();
        self.surface.destroy();
    }
}

pub(super) struct Decorations {
    subcompositor: Arc<SubcompositorState>,
    frame: Option<FallbackFrame<Ui>>,
    title: Option<TitleOverlay>,
    size: (u32, u32),
    last_header_click: Option<(Duration, (f64, f64))>,
}

impl Decorations {
    pub(super) fn new(subcompositor: Arc<SubcompositorState>) -> Self {
        Self {
            subcompositor,
            frame: None,
            title: None,
            size: (0, 0),
            last_header_click: None,
        }
    }

    /// Convert the compositor's outer dimensions to content dimensions before
    /// WindowSize remembers them, so changing decoration mode preserves content.
    pub(super) fn configure(
        &mut self,
        window: &Window,
        compositor: &CompositorState,
        shm: &Shm,
        qh: &QueueHandle<Ui>,
        configure: &mut WindowConfigure,
        scale: i32,
    ) -> io::Result<()> {
        log::debug!(
            "Decorations configure: mode={:?}, state={:?}, new_size={:?}",
            configure.decoration_mode,
            configure.state,
            configure.new_size,
        );
        if configure.decoration_mode == DecorationMode::Server {
            self.frame = None;
            self.title = None;
            self.last_header_click = None;
            return Ok(());
        }
        if self.frame.is_none() {
            self.frame = Some(
                FallbackFrame::new(window, shm, self.subcompositor.clone(), qh.clone()).map_err(
                    |error| io::Error::other(format!("Cannot create window decorations: {error}")),
                )?,
            );
            self.title = Some(TitleOverlay::new(
                window,
                compositor,
                &self.subcompositor,
                shm,
                qh,
            )?);
            self.size = (0, 0);
        }
        if let Some(frame) = &mut self.frame {
            frame.update_state(configure.state);
            frame.update_wm_capabilities(configure.capabilities);
            frame.set_scaling_factor(f64::from(scale));
            let borders = frame.add_borders(0, 0);
            configure.new_size = (
                content_dimension(configure.new_size.0, borders.0),
                content_dimension(configure.new_size.1, borders.1),
            );

            if configure.is_fullscreen() {
                if let Some(title) = &mut self.title {
                    title.hide();
                }
            } else if let Some(title) = &mut self.title {
                let border = (borders.0 / 2) as i32;
                let header_h = borders.1.saturating_sub(borders.0);
                let loc = frame.location();
                let header_y = loc.1 + border;
                let title_x = 8;
                title.configure(scale, header_h, (title_x, header_y))?;
            }
        }
        Ok(())
    }

    pub(super) fn set_scale(&mut self, scale: i32) {
        if let Some(frame) = &mut self.frame {
            frame.set_scaling_factor(f64::from(scale));
        }
        if let Some(title) = &mut self.title {
            title.set_scale(scale);
        }
    }

    /// Draw synchronized decoration surfaces only after a content buffer is
    /// ready. The caller commits the matching outer geometry and root surface.
    pub(super) fn draw(&mut self, size: (u32, u32)) -> io::Result<(i32, i32, i32, i32)> {
        let invalid =
            || io::Error::new(io::ErrorKind::InvalidData, "Invalid decorated window size");
        let mut outer = size;
        let mut position = (0, 0);
        if let Some(frame) = &mut self.frame {
            let width = NonZeroU32::new(size.0).ok_or_else(invalid)?;
            let height = NonZeroU32::new(size.1).ok_or_else(invalid)?;
            if self.size != size {
                frame.resize(width, height);
                self.size = size;
            }
            outer = frame.add_borders(size.0, size.1);
            position = frame.location();
            if frame.is_dirty() {
                frame.draw();
            }
            if let Some(title) = &mut self.title {
                title.draw()?;
            }
        }
        Ok((
            position.0,
            position.1,
            i32::try_from(outer.0).map_err(|_| invalid())?,
            i32::try_from(outer.1).map_err(|_| invalid())?,
        ))
    }
}

fn content_dimension(outer: Option<NonZeroU32>, border: u32) -> Option<NonZeroU32> {
    outer.and_then(|size| NonZeroU32::new(size.get().saturating_sub(border).max(1)))
}

const DOUBLE_CLICK_THRESHOLD: Duration = Duration::from_millis(500);
const DOUBLE_CLICK_DISTANCE: f64 = 16.0;

impl SeatHandler for Ui {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seats
    }

    fn new_seat(&mut self, _: &Connection, qh: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.clipboard.add_seat(seat, qh);
    }

    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Keyboard {
            if let Err(error) = self.keyboards.add(seat, qh) {
                self.fail(error);
            }
            return;
        }
        if capability != Capability::Pointer
            || self.pointers.iter().any(|pointer| {
                pointer
                    .pointer()
                    .data::<PointerData<()>>()
                    .is_some_and(|data| data.seat() == &seat)
            })
        {
            return;
        }
        let surface = self.compositor.create_surface(qh);
        match self.seats.get_pointer_with_theme::<_, ()>(
            qh,
            &seat,
            self.shm.wl_shm(),
            surface,
            ThemeSpec::default(),
        ) {
            Ok(themed) => self.pointers.push(LocalPointer {
                themed,
                focus: None,
                applied: None,
            }),
            Err(error) => log::warn!("Cannot create window pointer: {error}"),
        }
    }

    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            self.remove_pointer(&seat);
        } else if capability == Capability::Keyboard {
            self.remove_keyboard(&seat);
        }
    }

    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, seat: wl_seat::WlSeat) {
        self.clipboard.remove_seat(&seat);
        self.remove_pointer(&seat);
        self.remove_keyboard(&seat);
    }
}

impl Ui {
    pub(super) fn refresh_cursors(&mut self, conn: &Connection) {
        for pointer in &mut self.pointers {
            let relative_capture = self.input_capture.relative_id(pointer.pointer()).is_some();
            pointer.refresh(
                conn,
                self.hide_content_cursor,
                self.pointer_layout,
                relative_capture,
                self.status.region_selection,
            );
        }
    }

    fn remove_keyboard(&mut self, seat: &wl_seat::WlSeat) {
        self.clipboard.cancel(seat);
        self.input_capture.seat_lost(
            seat,
            crate::application::input_capture::EndReason::FocusLost,
        );
        if let Some(id) = self.keyboards.remove(seat) {
            (self.keyboard_event)(crate::application::keyboard::KeyboardEvent::Leave(id));
        }
    }

    fn remove_pointer(&mut self, seat: &wl_seat::WlSeat) {
        self.input_capture.seat_lost(
            seat,
            crate::application::input_capture::EndReason::PointerLost,
        );
        (self.pointer_event)(crate::application::pointer::PointerEvent::Leave);
        self.pointers.retain(|pointer| {
            !pointer
                .pointer()
                .data::<PointerData<()>>()
                .is_some_and(|data| data.seat() == seat)
        });
        if let Some(frame) = &mut self.decorations.frame {
            frame.click_point_left();
            self.redraw |= frame.is_dirty();
        }
        self.decorations.last_header_click = None;
    }

    fn frame_action(&mut self, pointer: &wl_pointer::WlPointer, serial: u32, action: FrameAction) {
        let Some(data) = pointer.data::<PointerData<()>>() else {
            return;
        };
        let seat = data.seat();
        match action {
            FrameAction::Close => self.close = true,
            FrameAction::Minimize => self.window.set_minimized(),
            FrameAction::Maximize => self.window.set_maximized(),
            FrameAction::UnMaximize => self.window.unset_maximized(),
            FrameAction::Move => self.window.move_(seat, serial),
            FrameAction::ShowMenu(x, y) => self.window.show_window_menu(seat, serial, (x, y)),
            FrameAction::Resize(edge) => {
                let edge = match edge {
                    ResizeEdge::None => xdg_toplevel::ResizeEdge::None,
                    ResizeEdge::Top => xdg_toplevel::ResizeEdge::Top,
                    ResizeEdge::Bottom => xdg_toplevel::ResizeEdge::Bottom,
                    ResizeEdge::Left => xdg_toplevel::ResizeEdge::Left,
                    ResizeEdge::Right => xdg_toplevel::ResizeEdge::Right,
                    ResizeEdge::TopLeft => xdg_toplevel::ResizeEdge::TopLeft,
                    ResizeEdge::TopRight => xdg_toplevel::ResizeEdge::TopRight,
                    ResizeEdge::BottomLeft => xdg_toplevel::ResizeEdge::BottomLeft,
                    ResizeEdge::BottomRight => xdg_toplevel::ResizeEdge::BottomRight,
                    _ => return,
                };
                self.window.resize(seat, serial, edge);
            }
            _ => (),
        }
    }
}

impl PointerHandler for Ui {
    fn pointer_frame(
        &mut self,
        conn: &Connection,
        _: &QueueHandle<Self>,
        pointer: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            if event.surface == *self.window.wl_surface() {
                if matches!(event.kind, PointerEventKind::Leave { .. }) {
                    self.input_capture.pointer_lost(pointer);
                }
                let location = pointer_location(event.position, self.pointer_layout);
                if let Some(input) = pointer_input(
                    &event.kind,
                    location,
                    self.input_capture.relative_id(pointer),
                ) {
                    (self.pointer_event)(input);
                }
            }
            let (x, y) = event.position;
            let mut cursor = None;
            match event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    cursor = Some(
                        self.decorations
                            .frame
                            .as_mut()
                            .and_then(|frame| {
                                frame.click_point_moved(Duration::ZERO, &event.surface.id(), x, y)
                            })
                            .unwrap_or(CursorIcon::Default),
                    );
                }
                PointerEventKind::Leave { .. } => {
                    // Do not reset last_header_click here: window managers (e.g. Mutter) emit
                    // pointer Leave when beginning an interactive move grab on click 1.
                    if let Some(frame) = &mut self.decorations.frame {
                        frame.click_point_left();
                    }
                }
                PointerEventKind::Press {
                    button,
                    serial,
                    time,
                }
                | PointerEventKind::Release {
                    button,
                    serial,
                    time,
                } => {
                    if event.surface == *self.window.wl_surface() {
                        continue;
                    }
                    let click = match button {
                        BTN_LEFT => FrameClick::Normal,
                        BTN_RIGHT => FrameClick::Alternate,
                        _ => continue,
                    };
                    let pressed = matches!(event.kind, PointerEventKind::Press { .. });
                    let time = Duration::from_millis(u64::from(time));
                    let action = self.decorations.frame.as_mut().and_then(|frame| {
                        frame.click_point_moved(time, &event.surface.id(), x, y)?;
                        frame.on_click(time, click, pressed)
                    });
                    if let Some(action) = action {
                        log::debug!(
                            "Decoration click: pressed={pressed}, action={action:?}, pos=({x:.1}, {y:.1})"
                        );
                        if matches!(action, FrameAction::Move) {
                            if let Some((last_time, (last_x, last_y))) =
                                self.decorations.last_header_click
                                && time.saturating_sub(last_time) <= DOUBLE_CLICK_THRESHOLD
                                && (x - last_x).hypot(y - last_y) <= DOUBLE_CLICK_DISTANCE
                            {
                                self.decorations.last_header_click = None;
                                log::debug!(
                                    "Title bar double-click: toggling maximized (currently {})",
                                    self.maximized
                                );
                                if self.maximized {
                                    self.window.unset_maximized();
                                } else {
                                    self.window.set_maximized();
                                }
                                continue;
                            }
                            self.decorations.last_header_click = Some((time, (x, y)));
                        } else {
                            self.decorations.last_header_click = None;
                        }
                        self.frame_action(pointer, serial, action);
                    }
                }
                PointerEventKind::Axis { .. } => (),
            }
            if let Some(local) = self
                .pointers
                .iter_mut()
                .find(|local| local.pointer() == pointer)
            {
                if matches!(
                    event.kind,
                    PointerEventKind::Enter { .. } | PointerEventKind::Leave { .. }
                ) {
                    // Each enter carries a new serial, even if the icon is unchanged.
                    local.applied = None;
                }
                if matches!(event.kind, PointerEventKind::Leave { .. }) {
                    local.focus = None;
                } else if let Some(icon) = cursor {
                    local.focus = Some(if event.surface == *self.window.wl_surface() {
                        CursorFocus::Content(event.position)
                    } else {
                        CursorFocus::Decoration(icon)
                    });
                }
                local.refresh(
                    conn,
                    self.hide_content_cursor,
                    self.pointer_layout,
                    self.input_capture.relative_id(pointer).is_some(),
                    self.status.region_selection,
                );
            }
            if let Some(frame) = &self.decorations.frame {
                self.redraw |= frame.is_dirty();
            }
        }
    }
}

fn pointer_input(
    kind: &PointerEventKind,
    location: Option<Location>,
    capture: Option<CaptureId>,
) -> Option<ApplicationPointerEvent> {
    Some(match *kind {
        PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
            if capture.is_some() {
                return None;
            }
            location.map_or(
                ApplicationPointerEvent::Leave,
                ApplicationPointerEvent::Motion,
            )
        }
        PointerEventKind::Leave { .. } => ApplicationPointerEvent::Leave,
        PointerEventKind::Press { button, .. } | PointerEventKind::Release { button, .. } => {
            let button = match button {
                BTN_LEFT => MouseButton::Left,
                BTN_MIDDLE => MouseButton::Middle,
                BTN_RIGHT => MouseButton::Right,
                _ => return None,
            };
            let state = if matches!(kind, PointerEventKind::Press { .. }) {
                ButtonState::Pressed
            } else {
                ButtonState::Released
            };
            match capture {
                Some(capture) => ApplicationPointerEvent::Relative {
                    capture,
                    event: RelativeEvent::Button { button, state },
                },
                None => ApplicationPointerEvent::Button {
                    location,
                    button,
                    state,
                },
            }
        }
        PointerEventKind::Axis { vertical, .. } => {
            let delta = vertical_scroll(vertical)?;
            match capture {
                Some(capture) => ApplicationPointerEvent::Relative {
                    capture,
                    event: RelativeEvent::Wheel { delta },
                },
                None => ApplicationPointerEvent::Wheel {
                    location: location?,
                    delta,
                },
            }
        }
    })
}

// Continuous axes use pixels rather than detents. This conversion is application
// policy; discrete and value120 wheel data take precedence when available.
const SCROLL_PIXELS_PER_STEP: f64 = 15.0;

fn vertical_scroll(axis: AxisScroll) -> Option<f64> {
    let steps = if axis.value120 != 0 {
        f64::from(axis.value120) / 120.0
    } else if axis.discrete != 0 {
        f64::from(axis.discrete)
    } else {
        axis.absolute / SCROLL_PIXELS_PER_STEP
    };
    // Wayland's delivered positive vertical direction is down; HID is up.
    // Axis relative_direction describes physical orientation, not pointer mode.
    (steps.is_finite() && steps != 0.0).then_some(-steps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{application::geometry::VideoGeometry, video_geometry::Viewport};
    use std::num::NonZeroU32;
    use wayland_video::Rectangle;

    fn pointer_layout(rectangle: Rectangle, geometry: VideoGeometry) -> Option<PointerLayout> {
        Some(PointerLayout {
            rectangle,
            geometry,
            viewport: Viewport::fit(),
        })
    }

    #[test]
    fn cursor_visibility_follows_video_and_option_but_preserves_decoration_shapes() {
        use crate::application::ui_status::{UiStatus, VideoProblem};
        let layout = pointer_layout(
            Rectangle::new(0, 0, 800, 600).unwrap(),
            VideoGeometry::capture((800, 600)).unwrap(),
        );
        for problem in [
            None,
            Some(VideoProblem::NoSignal),
            Some(VideoProblem::NoFrames),
            Some(VideoProblem::CaptureUnavailable),
        ] {
            for show in [false, true] {
                let status = UiStatus {
                    video_problem: problem,
                    show_local_mouse_cursor: show,
                    ..UiStatus::default()
                };
                let hidden = content_cursor_hidden(&status);
                assert_eq!(
                    CursorFocus::Content((400.0, 300.0)).icon(hidden, layout, false),
                    if problem.is_some() || show {
                        Some(CursorIcon::Default)
                    } else {
                        None
                    }
                );
                for icon in [
                    CursorIcon::Default,
                    CursorIcon::NResize,
                    CursorIcon::SeResize,
                ] {
                    assert_eq!(
                        CursorFocus::Decoration(icon).icon(hidden, layout, false),
                        Some(icon)
                    );
                }
            }
        }
    }

    #[test]
    fn selection_handles_choose_resize_cursors() {
        let layout = pointer_layout(
            Rectangle::new(100, 50, 800, 600).unwrap(),
            VideoGeometry::capture((800, 600)).unwrap(),
        );
        let base = RegionSelectionStatus {
            accent: 0x44ddee,
            rect: Some(crate::video_geometry::NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap()),
            focus: None,
            pointer_handle: None,
        };
        for (handle, cursor) in [
            (SelectionHandle::TopLeft, CursorIcon::NwseResize),
            (SelectionHandle::BottomRight, CursorIcon::NwseResize),
            (SelectionHandle::TopRight, CursorIcon::NeswResize),
            (SelectionHandle::BottomLeft, CursorIcon::NeswResize),
            (SelectionHandle::Left, CursorIcon::EwResize),
            (SelectionHandle::Right, CursorIcon::EwResize),
            (SelectionHandle::Top, CursorIcon::NsResize),
            (SelectionHandle::Bottom, CursorIcon::NsResize),
        ] {
            let selection = RegionSelectionStatus {
                pointer_handle: Some(handle),
                ..base
            };
            assert_eq!(
                CursorFocus::Content((100.0, 100.0)).icon_with_selection(
                    true,
                    layout,
                    false,
                    Some(selection)
                ),
                Some(cursor)
            );
        }
    }

    #[test]
    fn selection_cursor_is_crosshair_outside_and_move_inside_the_rectangle() {
        let layout = pointer_layout(
            Rectangle::new(100, 50, 800, 600).unwrap(),
            VideoGeometry::capture((800, 600)).unwrap(),
        );
        let selection = RegionSelectionStatus {
            accent: 0x44ddee,
            rect: Some(crate::video_geometry::NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap()),
            focus: None,
            pointer_handle: None,
        };
        let inside = CursorFocus::Content((400.0, 300.0)).icon_with_selection(
            true,
            layout,
            false,
            Some(selection),
        );
        assert_eq!(inside, Some(CursorIcon::Move));
        let outside = CursorFocus::Content((200.0, 150.0)).icon_with_selection(
            true,
            layout,
            false,
            Some(selection),
        );
        assert_eq!(outside, Some(CursorIcon::Crosshair));
        let no_rect = RegionSelectionStatus {
            rect: None,
            ..selection
        };
        let before_selection = CursorFocus::Content((400.0, 300.0)).icon_with_selection(
            true,
            layout,
            false,
            Some(no_rect),
        );
        assert_eq!(before_selection, Some(CursorIcon::Crosshair));
    }

    #[test]
    fn cursor_is_visible_in_bars_and_hidden_only_over_the_active_target() {
        use crate::{
            application::geometry::{AspectRatio, Transformation},
            video_geometry::{NormalizedRect, TargetGeometry},
        };

        let geometry = VideoGeometry {
            transformation: Transformation::with_geometry(
                TargetGeometry {
                    full_area: NormalizedRect::new(0.2, 0.2, 0.6, 0.6).unwrap(),
                    visible_area: NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap(),
                },
                AspectRatio::SIXTEEN_NINE,
            )
            .unwrap(),
            source_dimensions: (1920, 1080),
        };
        let layout = pointer_layout(Rectangle::new(100, 50, 800, 600).unwrap(), geometry);
        // The active target occupies [300,700) x [200,500), excluding the
        // cropped-away margins of the full desktop and the window's outer bars.
        for (position, in_target) in [
            ((300.0, 200.0), true),
            ((400.0, 300.0), true),
            ((699.999, 499.999), true),
            ((299.999, 300.0), false),
            ((700.0, 300.0), false),
            ((400.0, 199.999), false),
            ((400.0, 500.0), false),
            ((0.0, 0.0), false),
            ((f64::NAN, 300.0), false),
            ((400.0, f64::INFINITY), false),
        ] {
            assert_eq!(
                pointer_location(position, layout)
                    .unwrap()
                    .is_in_target_area(),
                in_target
            );
            assert_eq!(
                CursorFocus::Content(position).icon(true, layout, false),
                if in_target {
                    None
                } else {
                    Some(CursorIcon::Default)
                }
            );
        }

        // Reevaluate the saved pointer position when layout changes, without
        // requiring a new motion event to restore the host cursor.
        let stationary = CursorFocus::Content((400.0, 300.0));
        assert_eq!(stationary.icon(true, layout, false), None);
        for area in [
            NormalizedRect::new(0.0, 0.0, 0.25, 0.25).unwrap(),
            NormalizedRect::new(2.0, 0.0, 0.5, 0.5).unwrap(),
        ] {
            let changed = VideoGeometry {
                transformation: Transformation::with_geometry(
                    TargetGeometry::uncropped(area),
                    AspectRatio::SIXTEEN_NINE,
                )
                .unwrap(),
                ..geometry
            };
            assert_eq!(
                stationary.icon(
                    true,
                    pointer_layout(Rectangle::new(100, 50, 800, 600).unwrap(), changed),
                    false
                ),
                Some(CursorIcon::Default)
            );
        }
        assert_eq!(
            stationary.icon(
                true,
                pointer_layout(Rectangle::new(0, 0, 200, 100).unwrap(), geometry),
                false
            ),
            Some(CursorIcon::Default)
        );
        assert_eq!(
            stationary.icon(true, None, false),
            Some(CursorIcon::Default)
        );
    }

    #[test]
    fn relative_capture_hides_the_cursor_independently_of_the_frozen_absolute_position() {
        let outside = CursorFocus::Content((-1.0, -1.0));
        assert_eq!(outside.icon(true, None, true), None);
        assert_eq!(outside.icon(false, None, true), Some(CursorIcon::Default));
        assert_eq!(outside.icon(true, None, false), Some(CursorIcon::Default));
    }

    #[test]
    fn captured_buttons_and_wheel_use_relative_events_without_video_geometry() {
        let capture = crate::application::input_capture::Request::default().id;
        for (code, button) in [
            (BTN_LEFT, MouseButton::Left),
            (BTN_MIDDLE, MouseButton::Middle),
            (BTN_RIGHT, MouseButton::Right),
        ] {
            for (kind, state) in [
                (
                    PointerEventKind::Press {
                        time: 1,
                        serial: 1,
                        button: code,
                    },
                    ButtonState::Pressed,
                ),
                (
                    PointerEventKind::Release {
                        time: 2,
                        serial: 2,
                        button: code,
                    },
                    ButtonState::Released,
                ),
            ] {
                assert_eq!(
                    pointer_input(&kind, None, Some(capture)),
                    Some(ApplicationPointerEvent::Relative {
                        capture,
                        event: RelativeEvent::Button { button, state }
                    })
                );
                assert!(matches!(
                    pointer_input(&kind, None, None),
                    Some(ApplicationPointerEvent::Button { location: None, .. })
                ));
            }
        }
        let axis = PointerEventKind::Axis {
            time: 3,
            horizontal: AxisScroll::default(),
            vertical: AxisScroll {
                value120: 60,
                ..AxisScroll::default()
            },
            source: None,
        };
        assert_eq!(
            pointer_input(&axis, None, Some(capture)),
            Some(ApplicationPointerEvent::Relative {
                capture,
                event: RelativeEvent::Wheel { delta: -0.5 }
            })
        );
        assert_eq!(pointer_input(&axis, None, None), None);
    }

    #[test]
    fn captured_pointer_does_not_send_duplicate_absolute_motion() {
        let capture = crate::application::input_capture::Request::default().id;
        let location = Location {
            position: (100.0, 50.0),
            rectangle: (0, 0, 960, 540),
            geometry: VideoGeometry::capture((1920, 1080)).unwrap(),
            viewport: crate::video_geometry::Viewport::fit(),
        };
        for kind in [
            PointerEventKind::Enter { serial: 1 },
            PointerEventKind::Motion { time: 2 },
        ] {
            assert_eq!(pointer_input(&kind, Some(location), Some(capture)), None);
            assert_eq!(
                pointer_input(&kind, Some(location), None),
                Some(ApplicationPointerEvent::Motion(location))
            );
        }
    }

    #[test]
    fn vertical_wheel_prefers_value120_then_discrete_then_continuous_pixels() {
        assert_eq!(
            vertical_scroll(AxisScroll {
                value120: 60,
                discrete: 1,
                absolute: 15.0,
                ..AxisScroll::default()
            }),
            Some(-0.5)
        );
        assert_eq!(
            vertical_scroll(AxisScroll {
                discrete: -2,
                absolute: -30.0,
                ..AxisScroll::default()
            }),
            Some(2.0)
        );
        assert_eq!(
            vertical_scroll(AxisScroll {
                absolute: 7.5,
                ..AxisScroll::default()
            }),
            Some(-0.5)
        );
        for absolute in [0.0, f64::NAN, f64::INFINITY] {
            assert_eq!(
                vertical_scroll(AxisScroll {
                    absolute,
                    ..AxisScroll::default()
                }),
                None
            );
        }
        assert_eq!(
            vertical_scroll(AxisScroll {
                stop: true,
                ..AxisScroll::default()
            }),
            None
        );
    }

    #[test]
    fn decoration_extents_are_removed_and_tiny_configures_still_have_content() {
        for (outer, border, expected) in [
            (None, 32, None),
            (Some(1080), 32, Some(1048)),
            (Some(1080), 0, Some(1080)),
            (Some(32), 32, Some(1)),
            (Some(1), 32, Some(1)),
        ] {
            assert_eq!(
                content_dimension(outer.and_then(NonZeroU32::new), border).map(NonZeroU32::get),
                expected
            );
        }
    }
}
