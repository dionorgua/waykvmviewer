//! Physical Wayland keys only: no host layout translation or typematic repeat.

use super::Ui;
use crate::{
    application::keyboard::{KeyboardEvent, KeyboardId},
    hid_input::ButtonState,
    hid_key::from_linux_keycode as physical_key,
};
use smithay_client_toolkit::{dispatch2::Dispatch2, shell::WaylandSurface};
use std::{fs::File, io, os::unix::fs::FileExt, sync::Arc};
use wayland_client::{
    Connection, Proxy, QueueHandle, WEnum,
    protocol::{wl_keyboard, wl_seat},
};

#[derive(Default)]
pub(super) struct Keyboards {
    next_id: u64,
    devices: Vec<Keyboard>,
}

struct Keyboard {
    id: KeyboardId,
    seat: wl_seat::WlSeat,
    object: wl_keyboard::WlKeyboard,
    focused: bool,
    keymap: Result<Arc<str>, String>,
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        if self.object.version() >= 3 {
            self.object.release();
        }
    }
}

impl Keyboards {
    pub(super) fn focused_seat(&self) -> Option<wl_seat::WlSeat> {
        let mut focused = self.devices.iter().filter(|keyboard| keyboard.focused);
        let seat = focused.next()?.seat.clone();
        focused.next().is_none().then_some(seat)
    }

    pub(super) fn clipboard_source(&self) -> Result<(wl_seat::WlSeat, Arc<str>), String> {
        let mut focused = self.devices.iter().filter(|keyboard| keyboard.focused);
        let keyboard = focused
            .next()
            .ok_or("No focused keyboard for clipboard access")?;
        if focused.next().is_some() {
            return Err("Clipboard seat is ambiguous: multiple keyboards have focus".into());
        }
        Ok((keyboard.seat.clone(), keyboard.keymap.clone()?))
    }

    pub(super) fn add(&mut self, seat: wl_seat::WlSeat, qh: &QueueHandle<Ui>) -> io::Result<()> {
        if self.devices.iter().any(|keyboard| keyboard.seat == seat) {
            return Ok(());
        }
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Keyboard identifiers exhausted"))?;
        let id = KeyboardId(self.next_id);
        let object = seat.get_keyboard(qh, KeyboardData(id));
        self.devices.push(Keyboard {
            id,
            seat,
            object,
            focused: false,
            keymap: Err("No XKB keymap received for the focused keyboard".into()),
        });
        Ok(())
    }

    pub(super) fn remove(&mut self, seat: &wl_seat::WlSeat) -> Option<KeyboardId> {
        let index = self
            .devices
            .iter()
            .position(|keyboard| &keyboard.seat == seat)?;
        Some(self.devices.remove(index).id)
    }
}

struct KeyboardData(KeyboardId);

impl Dispatch2<wl_keyboard::WlKeyboard, Ui> for KeyboardData {
    fn event(
        &self,
        ui: &mut Ui,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &Connection,
        _: &QueueHandle<Ui>,
    ) {
        let Some(keyboard) = ui
            .keyboards
            .devices
            .iter_mut()
            .find(|keyboard| keyboard.id == self.0)
        else {
            return;
        };
        let keymap_changed = matches!(event, wl_keyboard::Event::Keymap { .. });
        let event = match event {
            wl_keyboard::Event::Keymap { format, fd, size } => {
                keyboard.keymap = if format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                    read_keymap(File::from(fd), size).map_err(|error| error.to_string())
                } else {
                    Err(format!("Unsupported Wayland keymap format: {format:?}"))
                };
                None
            }
            wl_keyboard::Event::Enter { surface, .. } => {
                keyboard.focused = surface == *ui.window.wl_surface();
                // Wayland's enter-held list is deliberately not replayed.
                Some(if keyboard.focused {
                    KeyboardEvent::Enter(self.0)
                } else {
                    KeyboardEvent::Leave(self.0)
                })
            }
            wl_keyboard::Event::Leave { .. } => {
                keyboard.focused = false;
                Some(KeyboardEvent::Leave(self.0))
            }
            wl_keyboard::Event::Key { key, state, .. } if keyboard.focused => {
                let state = match state {
                    WEnum::Value(wl_keyboard::KeyState::Pressed) => ButtonState::Pressed,
                    WEnum::Value(wl_keyboard::KeyState::Released) => ButtonState::Released,
                    // Repeat belongs to TARGET, including compositor repeats.
                    _ => return,
                };
                match physical_key(key) {
                    Some(key) => Some(KeyboardEvent::Key {
                        keyboard: self.0,
                        key,
                        state,
                    }),
                    None => {
                        log::debug!("Unsupported physical keyboard code: {key}");
                        None
                    }
                }
            }
            // Host lock/modifier state does not alter physical forwarding.
            _ => None,
        };
        let seat = keyboard.seat.clone();
        if keymap_changed || matches!(event, Some(KeyboardEvent::Leave(_))) {
            ui.clipboard.cancel(&seat);
        }
        if matches!(event, Some(KeyboardEvent::Leave(_))) {
            ui.input_capture.seat_lost(
                &seat,
                crate::application::input_capture::EndReason::FocusLost,
            );
        }
        if let Some(event) = event {
            (ui.keyboard_event)(event);
        }
    }
}

fn read_keymap(file: File, size: u32) -> io::Result<Arc<str>> {
    if size == 0 || size > 4 * 1024 * 1024 || !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Expected an XKB keymap file of at most 4 MiB",
        ));
    }
    let mut bytes = vec![0; size as usize];
    file.read_exact_at(&mut bytes, 0)?;
    if bytes.pop() != Some(0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "XKB keymap is not NUL-terminated",
        ));
    }
    String::from_utf8(bytes)
        .map(Arc::from)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}
