//! Physical Wayland keys only: no host layout translation or typematic repeat.

use super::Ui;
use crate::{
    application::keyboard::{KeyboardEvent, KeyboardId},
    hid_input::ButtonState,
    hid_key::HidKey,
};
use smithay_client_toolkit::{dispatch2::Dispatch2, shell::WaylandSurface};
use std::io;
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
        let event = match event {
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
            // Keymap's owned fd is dropped here. Modifiers are physical key
            // transitions; host lock state and text composition are not input.
            _ => None,
        };
        let seat = keyboard.seat.clone();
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

/// Linux input-event codes supplied by wl_keyboard, without XKB's +8 offset.
fn physical_key(code: u32) -> Option<HidKey> {
    use HidKey::*;
    Some(match code {
        1 => Escape,
        2 => Digit1,
        3 => Digit2,
        4 => Digit3,
        5 => Digit4,
        6 => Digit5,
        7 => Digit6,
        8 => Digit7,
        9 => Digit8,
        10 => Digit9,
        11 => Digit0,
        12 => Minus,
        13 => Equal,
        14 => Backspace,
        15 => Tab,
        16 => Q,
        17 => W,
        18 => E,
        19 => R,
        20 => T,
        21 => Y,
        22 => U,
        23 => I,
        24 => O,
        25 => P,
        26 => LeftBracket,
        27 => RightBracket,
        28 => Enter,
        29 => LeftCtrl,
        30 => A,
        31 => S,
        32 => D,
        33 => F,
        34 => G,
        35 => H,
        36 => J,
        37 => K,
        38 => L,
        39 => Semicolon,
        40 => Apostrophe,
        41 => Grave,
        42 => LeftShift,
        43 => Backslash,
        44 => Z,
        45 => X,
        46 => C,
        47 => V,
        48 => B,
        49 => N,
        50 => M,
        51 => Comma,
        52 => Period,
        53 => Slash,
        54 => RightShift,
        55 => KeypadMultiply,
        56 => LeftAlt,
        57 => Space,
        58 => CapsLock,
        59 => F1,
        60 => F2,
        61 => F3,
        62 => F4,
        63 => F5,
        64 => F6,
        65 => F7,
        66 => F8,
        67 => F9,
        68 => F10,
        69 => NumLock,
        70 => ScrollLock,
        71 => Keypad7,
        72 => Keypad8,
        73 => Keypad9,
        74 => KeypadSubtract,
        75 => Keypad4,
        76 => Keypad5,
        77 => Keypad6,
        78 => KeypadAdd,
        79 => Keypad1,
        80 => Keypad2,
        81 => Keypad3,
        82 => Keypad0,
        83 => KeypadPeriod,
        86 => NonUsBackslash,
        87 => F11,
        88 => F12,
        96 => KeypadEnter,
        97 => RightCtrl,
        98 => KeypadDivide,
        99 => PrintScreen,
        100 => RightAlt,
        102 => Home,
        103 => Up,
        104 => PageUp,
        105 => Left,
        106 => Right,
        107 => End,
        108 => Down,
        109 => PageDown,
        110 => Insert,
        111 => Delete,
        117 => KeypadEqual,
        119 => Pause,
        125 => LeftMeta,
        126 => RightMeta,
        127 => Application,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use evdev::KeyCode;

    #[test]
    fn maps_physical_positions_without_xkb_offset_or_host_layout() {
        for (code, key, usage) in [
            (KeyCode::KEY_A, HidKey::A, 0x04),
            (KeyCode::KEY_Q, HidKey::Q, 0x14),
            (KeyCode::KEY_1, HidKey::Digit1, 0x1e),
            (KeyCode::KEY_F12, HidKey::F12, 0x45),
            (KeyCode::KEY_SCROLLLOCK, HidKey::ScrollLock, 0x47),
            (KeyCode::KEY_KPENTER, HidKey::KeypadEnter, 0x58),
            (KeyCode::KEY_102ND, HidKey::NonUsBackslash, 0x64),
            (KeyCode::KEY_LEFTCTRL, HidKey::LeftCtrl, 0xe0),
            (KeyCode::KEY_RIGHTCTRL, HidKey::RightCtrl, 0xe4),
            (KeyCode::KEY_RIGHTALT, HidKey::RightAlt, 0xe6),
        ] {
            assert_eq!(physical_key(u32::from(code.code())), Some(key));
            assert_eq!(key as u8, usage);
        }
        assert_eq!(physical_key(u32::from(KeyCode::KEY_VOLUMEUP.code())), None);
        assert_eq!(physical_key(u32::MAX), None);
    }
}
