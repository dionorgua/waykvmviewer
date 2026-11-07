//! Focused-seat clipboard reception with bounded, event-driven pipe reads.

use super::Ui;
use crate::{
    application::paste::{ClipboardText, PasteMode},
    text_input::MAX_TEXT_BYTES,
};
use smithay_client_toolkit::{
    data_device_manager::{
        DataDeviceManagerState,
        data_device::{DataDevice, DataDeviceHandler},
        data_offer::{DataOfferHandler, DragOffer},
    },
    reexports::calloop::{LoopHandle, PostAction, RegistrationToken},
};
use std::{
    io::{self, Read},
    sync::Arc,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, QueueHandle,
    globals::GlobalList,
    protocol::{
        wl_data_device::WlDataDevice, wl_data_device_manager::DndAction, wl_seat::WlSeat,
        wl_surface::WlSurface,
    },
};

pub(super) struct Clipboard {
    manager: Option<DataDeviceManagerState>,
    devices: Vec<(WlSeat, DataDevice)>,
    handle: LoopHandle<'static, Ui>,
    pending: Option<Transfer>,
    completed: Option<Result<ClipboardText, String>>,
}

struct Transfer {
    seat: WlSeat,
    token: RegistrationToken,
    deadline: Instant,
    keymap: Arc<str>,
    mode: PasteMode,
    bytes: Vec<u8>,
}

impl Clipboard {
    pub(super) fn new(
        globals: &GlobalList,
        qh: &QueueHandle<Ui>,
        handle: LoopHandle<'static, Ui>,
    ) -> Self {
        Self {
            manager: DataDeviceManagerState::bind(globals, qh).ok(),
            devices: Vec::new(),
            handle,
            pending: None,
            completed: None,
        }
    }

    pub(super) fn add_seat(&mut self, seat: WlSeat, qh: &QueueHandle<Ui>) {
        if let Some(manager) = &self.manager
            && !self.devices.iter().any(|(existing, _)| *existing == seat)
        {
            self.devices
                .push((seat.clone(), manager.get_data_device(qh, &seat)));
        }
    }

    pub(super) fn remove_seat(&mut self, seat: &WlSeat) {
        self.cancel(seat);
        self.devices.retain(|(existing, _)| existing != seat);
    }

    pub(super) fn request(&mut self, mode: PasteMode, source: Result<(WlSeat, Arc<str>), String>) {
        if let Some(pending) = &self.pending {
            if pending.mode == mode {
                log::debug!("Clipboard read already in progress");
                return;
            }
            self.stop("Clipboard paste mode changed");
        }
        self.completed = None;
        if let Err(error) = source.and_then(|(seat, keymap)| self.start(seat, keymap, mode)) {
            self.completed = Some(Err(error));
        }
    }

    fn start(&mut self, seat: WlSeat, keymap: Arc<str>, mode: PasteMode) -> Result<(), String> {
        let device = self
            .devices
            .iter()
            .find(|(existing, _)| *existing == seat)
            .ok_or("Wayland clipboard is unavailable for the focused seat")?;
        let offer = device
            .1
            .data()
            .selection_offer()
            .ok_or("Clipboard has no selection")?;
        let mime = offer
            .with_mime_types(text_mime)
            .ok_or("Clipboard does not offer UTF-8 plain text")?;
        let pipe = offer.receive(mime).map_err(|error| error.to_string())?;
        let token = self
            .handle
            .insert_source(pipe, |_, file, ui| {
                let Some(transfer) = ui.clipboard.pending.as_mut() else {
                    return PostAction::Remove;
                };
                // Read through &File, which implements Read. No mutable/raw handle
                // access is needed. One bounded read per readiness notification.
                let mut reader = &**file;
                let result = read_chunk(&mut reader, &mut transfer.bytes);
                let result = match result {
                    Ok(None) => return PostAction::Continue,
                    Ok(Some(text)) => Ok(ClipboardText {
                        text,
                        keymap: Arc::clone(&transfer.keymap),
                        mode: transfer.mode,
                    }),
                    Err(error) => Err(error),
                };
                ui.clipboard.pending = None;
                ui.clipboard.completed = Some(result);
                PostAction::Remove
            })
            .map_err(|error| error.error.to_string())?;
        self.pending = Some(Transfer {
            seat,
            token,
            keymap,
            mode,
            bytes: Vec::new(),
            deadline: Instant::now() + Duration::from_secs(3),
        });
        Ok(())
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.pending.as_ref().map(|transfer| transfer.deadline)
    }

    pub(super) fn expire(&mut self, now: Instant) {
        if self.deadline().is_some_and(|deadline| now >= deadline) {
            self.stop("Clipboard read timed out");
        }
    }

    pub(super) fn cancel(&mut self, seat: &WlSeat) {
        if self
            .pending
            .as_ref()
            .is_some_and(|transfer| &transfer.seat == seat)
        {
            self.stop("Clipboard read cancelled because keyboard focus or keymap changed");
        }
    }

    fn stop(&mut self, message: &str) {
        if let Some(transfer) = self.pending.take() {
            self.handle.remove(transfer.token);
            self.completed = Some(Err(message.into()));
        }
    }

    pub(super) fn take_completed(&mut self) -> Option<Result<ClipboardText, String>> {
        self.completed.take()
    }
}

impl Drop for Clipboard {
    fn drop(&mut self) {
        if let Some(transfer) = self.pending.take() {
            self.handle.remove(transfer.token);
        }
    }
}

fn text_mime(offered: &[String]) -> Option<String> {
    [
        "text/plain;charset=utf-8",
        "text/plain;charset=UTF-8",
        "UTF8_STRING",
        "text/plain",
    ]
    .into_iter()
    .find(|preferred| offered.iter().any(|mime| mime == preferred))
    .map(str::to_owned)
}

fn read_chunk(reader: &mut impl Read, bytes: &mut Vec<u8>) -> Result<Option<String>, String> {
    let mut buffer = [0; 4096];
    match reader.read(&mut buffer) {
        Ok(0) => String::from_utf8(std::mem::take(bytes))
            .map(Some)
            .map_err(|_| "Clipboard text is not valid UTF-8".into()),
        Ok(count) if bytes.len() + count > MAX_TEXT_BYTES => {
            Err(format!("Clipboard text exceeds {MAX_TEXT_BYTES} bytes"))
        }
        Ok(count) => {
            bytes.extend_from_slice(&buffer[..count]);
            Ok(None)
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(format!("Cannot read clipboard: {error}")),
    }
}

// Selection offers are retained by SCTK's DataDevice. Read only on an explicit
// paste request. Drag-and-drop offers are never accepted or read.
impl DataDeviceHandler for Ui {
    fn enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataDevice,
        _: f64,
        _: f64,
        _: &WlSurface,
    ) {
    }
    fn leave(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
    fn motion(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice, _: f64, _: f64) {}
    fn selection(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
    fn drop_performed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataDevice) {}
}

impl DataOfferHandler for Ui {
    fn source_actions(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
    fn selected_action(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &mut DragOffer,
        _: DndAction,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn prefers_utf8_plain_text_without_accepting_html_or_legacy_string() {
        let offered = ["text/html", "text/plain", "text/plain;charset=utf-8"].map(str::to_owned);
        assert_eq!(
            text_mime(&offered).as_deref(),
            Some("text/plain;charset=utf-8")
        );
        assert_eq!(text_mime(&["text/html".into(), "STRING".into()]), None);
    }

    #[test]
    fn handles_split_unicode_and_preserves_text_exactly_until_eof() {
        let mut bytes = Vec::new();
        let text = "Привіт\n  -";
        for byte in text.as_bytes() {
            assert_eq!(
                read_chunk(&mut Cursor::new([*byte]), &mut bytes).unwrap(),
                None
            );
        }
        assert_eq!(
            read_chunk(&mut io::empty(), &mut bytes).unwrap(),
            Some(text.into())
        );
    }

    #[test]
    fn rejects_invalid_utf8_and_oversized_clipboards() {
        let mut bytes = vec![0xff];
        assert!(read_chunk(&mut io::empty(), &mut bytes).is_err());
        let mut bytes = vec![b'a'; MAX_TEXT_BYTES];
        assert!(read_chunk(&mut Cursor::new(b"b"), &mut bytes).is_err());
        assert_eq!(bytes.len(), MAX_TEXT_BYTES);
        assert_eq!(
            read_chunk(&mut io::empty(), &mut bytes)
                .unwrap()
                .unwrap()
                .len(),
            MAX_TEXT_BYTES
        );
    }
}
