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
    Connection, Dispatch, Proxy, QueueHandle, WEnum,
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_keyboard, wl_registry, wl_seat},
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
    serial: Option<u32>,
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
        let keyboard = self.focused_keyboard("No focused keyboard for clipboard access")?;
        Ok((keyboard.seat.clone(), keyboard.keymap.clone()?))
    }

    pub(super) fn clipboard_write_target(&self) -> Result<(wl_seat::WlSeat, u32), String> {
        let keyboard = self.focused_keyboard("No focused keyboard for clipboard write")?;
        let serial = keyboard
            .serial
            .ok_or("No recent input serial for clipboard write")?;
        Ok((keyboard.seat.clone(), serial))
    }

    fn focused_keyboard(&self, missing: &str) -> Result<&Keyboard, String> {
        let mut focused = self.devices.iter().filter(|keyboard| keyboard.focused);
        let keyboard = focused.next().ok_or(missing)?;
        if focused.next().is_some() {
            return Err("Clipboard seat is ambiguous: multiple keyboards have focus".into());
        }
        Ok(keyboard)
    }

    /// Keymap used to select the session app layout, preferring focus and then
    /// the first keyboard with a usable keymap.
    pub(super) fn layout_keymap(&self) -> Option<&Arc<str>> {
        self.devices
            .iter()
            .filter(|keyboard| keyboard.focused)
            .chain(self.devices.iter().filter(|keyboard| !keyboard.focused))
            .find_map(|keyboard| keyboard.keymap.as_ref().ok())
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
            serial: None,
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
            wl_keyboard::Event::Enter {
                surface, serial, ..
            } => {
                keyboard.focused = surface == *ui.window.wl_surface();
                if keyboard.focused {
                    keyboard.serial = Some(serial);
                }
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
            wl_keyboard::Event::Key {
                key, state, serial, ..
            } if keyboard.focused => {
                keyboard.serial = Some(serial);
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
                        log::warn!("Unsupported physical keyboard code: {key}");
                        None
                    }
                }
            }
            wl_keyboard::Event::Key { .. } => {
                log::debug!("Keyboard key ignored: viewer window is not focused");
                None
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
        if keymap_changed || matches!(event, Some(KeyboardEvent::Enter(_))) {
            ui.select_app_layout_once();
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

/// Read-only Wayland connection used to list configured XKB layouts for
/// `--app-layout list`. It binds one seat and keyboard and prints no UI.
pub(super) fn configured_layout_names() -> io::Result<String> {
    let connection = Connection::connect_to_env().map_err(|error| {
        io::Error::new(
            io::ErrorKind::NotConnected,
            format!("Cannot connect to the Wayland compositor: {error}"),
        )
    })?;
    let (globals, mut queue) =
        registry_queue_init::<KeymapProbe>(&connection).map_err(io::Error::other)?;
    let qh = queue.handle();
    let seat = globals
        .bind::<wl_seat::WlSeat, _, _>(&qh, 1..=1, ())
        .map_err(|error| {
            io::Error::other(format!("No Wayland seat for layout discovery: {error}"))
        })?;
    let _keyboard = seat.get_keyboard(&qh, ());
    let mut probe = KeymapProbe::default();
    queue.roundtrip(&mut probe).map_err(io::Error::other)?;
    let keymap = probe.keymap.ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "The compositor sent no XKB keymap",
        )
    })?;
    let keymap = crate::text_input::TextKeymap::parse(&keymap)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error.to_string()))?;
    let mut names = String::new();
    for name in crate::application::app_layout::layout_names(&keymap) {
        names.push_str(name);
        names.push('\n');
    }
    Ok(names)
}

#[derive(Default)]
struct KeymapProbe {
    keymap: Option<Arc<str>>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for KeymapProbe {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for KeymapProbe {
    fn event(
        _: &mut Self,
        _: &wl_seat::WlSeat,
        _: wl_seat::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for KeymapProbe {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format, fd, size } = event {
            state.keymap = if format == WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                read_keymap(File::from(fd), size).ok()
            } else {
                None
            };
        }
    }
}
