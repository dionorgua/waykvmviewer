//! Focused-seat clipboard reads and writes with bounded, event-driven transfers.

use super::Ui;
use crate::{
    application::paste::{ClipboardText, PasteMode},
    text_input::MAX_TEXT_BYTES,
};
use smithay_client_toolkit::{
    data_device_manager::{
        DataDeviceManagerState, WritePipe,
        data_device::{DataDevice, DataDeviceHandler},
        data_offer::{DataOfferHandler, DragOffer},
        data_source::{CopyPasteSource, DataSourceHandler},
    },
    reexports::calloop::{LoopHandle, PostAction, RegistrationToken},
};
use std::{
    collections::HashMap,
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsRawFd, RawFd},
    sync::Arc,
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, QueueHandle,
    globals::GlobalList,
    protocol::{
        wl_data_device::WlDataDevice, wl_data_device_manager::DndAction,
        wl_data_source::WlDataSource, wl_seat::WlSeat, wl_surface::WlSurface,
    },
};

const MAX_OUTGOING_TRANSFERS: usize = 4;
const CLIPBOARD_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
// Per-callback work limit; the descriptor is set nonblocking before use.
const CLIPBOARD_WRITE_CHUNK: usize = 4096;

pub(super) struct Clipboard {
    manager: Option<DataDeviceManagerState>,
    devices: Vec<(WlSeat, DataDevice)>,
    qh: QueueHandle<Ui>,
    handle: LoopHandle<'static, Ui>,
    pending: Option<Transfer>,
    completed: Option<Result<ClipboardText, String>>,
    selection: Option<ClipboardSelection>,
    next_write: u64,
    outgoing: HashMap<u64, OutgoingWrite>,
}

struct ClipboardSelection {
    source: CopyPasteSource,
    mimes: &'static [&'static str],
    bytes: Arc<Vec<u8>>,
}

struct OutgoingWrite {
    token: RegistrationToken,
    deadline: Instant,
    bytes: Arc<Vec<u8>>,
    offset: usize,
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
            qh: qh.clone(),
            handle,
            pending: None,
            completed: None,
            selection: None,
            next_write: 0,
            outgoing: HashMap::new(),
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

    pub(super) fn write_image(
        &mut self,
        seat: &WlSeat,
        serial: u32,
        bytes: Vec<u8>,
    ) -> Result<(), String> {
        self.write_selection(seat, serial, &["image/png"], bytes)
    }

    pub(super) fn write_text(
        &mut self,
        seat: &WlSeat,
        serial: u32,
        text: String,
    ) -> Result<(), String> {
        self.write_selection(
            seat,
            serial,
            &["text/plain;charset=utf-8", "UTF8_STRING", "text/plain"],
            text.into_bytes(),
        )
    }

    fn write_selection(
        &mut self,
        seat: &WlSeat,
        serial: u32,
        mimes: &'static [&'static str],
        bytes: Vec<u8>,
    ) -> Result<(), String> {
        if self.manager.is_none() {
            return Err("Wayland clipboard is unavailable".into());
        }
        let device = self
            .devices
            .iter()
            .position(|(existing, _)| existing == seat)
            .ok_or("Wayland clipboard is unavailable for the focused seat")?;
        self.cancel_outgoing();
        let manager = self
            .manager
            .as_ref()
            .ok_or("Wayland clipboard is unavailable")?;
        let source = manager.create_copy_paste_source(&self.qh, mimes.iter().copied());
        source.set_selection(&self.devices[device].1, serial);
        self.selection = Some(ClipboardSelection {
            source,
            mimes,
            bytes: Arc::new(bytes),
        });
        Ok(())
    }

    fn send_data(&mut self, source: &WlDataSource, mime: &str, pipe: WritePipe) {
        let Some(selection) = self.selection.as_ref().filter(|selection| {
            selection.source.inner() == source && selection.mimes.contains(&mime)
        }) else {
            return;
        };
        if self.outgoing.len() >= MAX_OUTGOING_TRANSFERS {
            log::warn!("Clipboard transfer limit reached; rejecting request");
            return;
        }
        let Some(id) = self.next_write.checked_add(1) else {
            log::warn!("Clipboard transfer identifiers exhausted");
            return;
        };
        let Some(deadline) = Instant::now().checked_add(CLIPBOARD_WRITE_TIMEOUT) else {
            log::warn!("Clipboard transfer deadline is out of range");
            return;
        };
        if let Err(error) = set_nonblocking(pipe.as_raw_fd()) {
            log::warn!("Cannot make clipboard transfer nonblocking: {error}");
            return;
        }
        let bytes = Arc::clone(&selection.bytes);
        let token = match self
            .handle
            .insert_source(pipe, move |(), file, ui: &mut Ui| {
                ui.clipboard.write_ready(id, file)
            }) {
            Ok(token) => token,
            Err(error) => {
                log::warn!("Cannot watch clipboard transfer: {}", error.error);
                return;
            }
        };
        self.next_write = id;
        self.outgoing.insert(
            id,
            OutgoingWrite {
                token,
                deadline,
                bytes,
                offset: 0,
            },
        );
    }

    fn write_ready(&mut self, id: u64, file: &File) -> PostAction {
        let Some(write) = self.outgoing.get_mut(&id) else {
            return PostAction::Remove;
        };
        match write_chunk(&mut &*file, &write.bytes, &mut write.offset) {
            Ok(true) => {
                self.outgoing.remove(&id);
                PostAction::Remove
            }
            Ok(false) => PostAction::Continue,
            Err(error) => {
                log::warn!("Cannot send clipboard selection: {error}");
                self.outgoing.remove(&id);
                PostAction::Remove
            }
        }
    }

    fn cancel_outgoing(&mut self) {
        for (_, write) in self.outgoing.drain() {
            self.handle.remove(write.token);
        }
    }

    fn cancel_source(&mut self, source: &WlDataSource) {
        if self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.source.inner() == source)
        {
            self.selection = None;
            self.cancel_outgoing();
        }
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
        self.pending
            .iter()
            .map(|transfer| transfer.deadline)
            .chain(self.outgoing.values().map(|write| write.deadline))
            .min()
    }

    pub(super) fn expire(&mut self, now: Instant) {
        if self
            .pending
            .as_ref()
            .is_some_and(|transfer| now >= transfer.deadline)
        {
            self.stop("Clipboard read timed out");
        }
        let expired: Vec<u64> = self
            .outgoing
            .iter()
            .filter(|(_, write)| now >= write.deadline)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            if let Some(write) = self.outgoing.remove(&id) {
                log::warn!("Clipboard transfer timed out");
                self.handle.remove(write.token);
            }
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
        self.cancel_outgoing();
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    use nix::fcntl::{FcntlArg, OFlag, fcntl};
    let flags = fcntl(fd, FcntlArg::F_GETFL).map_err(io::Error::from)?;
    let flags = OFlag::from_bits_truncate(flags) | OFlag::O_NONBLOCK;
    fcntl(fd, FcntlArg::F_SETFL(flags)).map_err(io::Error::from)?;
    Ok(())
}

fn write_chunk(writer: &mut impl Write, bytes: &[u8], offset: &mut usize) -> io::Result<bool> {
    if *offset >= bytes.len() {
        return Ok(true);
    }
    loop {
        let end = offset
            .saturating_add(CLIPBOARD_WRITE_CHUNK)
            .min(bytes.len());
        match writer.write(&bytes[*offset..end]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "clipboard receiver closed the transfer pipe",
                ));
            }
            Ok(count) => {
                *offset += count;
                return Ok(*offset == bytes.len());
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(error) => return Err(error),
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

impl DataSourceHandler for Ui {
    fn accept_mime(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &WlDataSource,
        _: Option<String>,
    ) {
    }

    fn send_request(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        source: &WlDataSource,
        mime: String,
        pipe: WritePipe,
    ) {
        self.clipboard.send_data(source, &mime, pipe);
    }

    fn cancelled(&mut self, _: &Connection, _: &QueueHandle<Self>, source: &WlDataSource) {
        self.clipboard.cancel_source(source);
    }

    fn dnd_dropped(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
    fn dnd_finished(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource) {}
    fn action(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &WlDataSource, _: DndAction) {}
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
    use std::{fs::File, io::Cursor, os::fd::AsRawFd};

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

    fn read_available(reader: &mut File, received: &mut Vec<u8>) {
        let mut buffer = [0; 4096];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => received.extend_from_slice(&buffer[..count]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
                Err(error) => panic!("cannot read clipboard test pipe: {error}"),
            }
        }
    }

    #[test]
    fn writes_clipboard_payload_in_bounded_nonblocking_chunks() {
        let (read_fd, write_fd) = nix::unistd::pipe().unwrap();
        set_nonblocking(read_fd.as_raw_fd()).unwrap();
        set_nonblocking(write_fd.as_raw_fd()).unwrap();
        let mut writer = File::from(write_fd);
        let mut reader = File::from(read_fd);
        let payload = vec![7u8; CLIPBOARD_WRITE_CHUNK * 4 + 17];
        let mut offset = 0;
        let mut received = Vec::new();
        while offset < payload.len() {
            let before = offset;
            let complete = write_chunk(&mut writer, &payload, &mut offset).unwrap();
            assert!(offset - before <= CLIPBOARD_WRITE_CHUNK);
            read_available(&mut reader, &mut received);
            assert_eq!(complete, offset == payload.len());
        }
        while received.len() < payload.len() {
            read_available(&mut reader, &mut received);
        }
        assert_eq!(received, payload);
    }

    #[test]
    fn full_pipe_reports_would_block_without_advancing_offset() {
        let (read_fd, write_fd) = nix::unistd::pipe().unwrap();
        set_nonblocking(read_fd.as_raw_fd()).unwrap();
        set_nonblocking(write_fd.as_raw_fd()).unwrap();
        let mut writer = File::from(write_fd);
        let _reader = File::from(read_fd);
        let payload = vec![3u8; 2 << 20];
        let mut offset = 0;
        loop {
            let before = offset;
            assert!(!write_chunk(&mut writer, &payload, &mut offset).unwrap());
            if offset == before {
                break;
            }
        }
        assert!(offset > 0);
        let before = offset;
        assert!(!write_chunk(&mut writer, &payload, &mut offset).unwrap());
        assert_eq!(offset, before);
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
