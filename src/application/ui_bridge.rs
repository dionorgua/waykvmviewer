//! Bounded application/frontend messages. Wakeups only signal their event loops.

use super::{
    app_layout::AppLayout,
    geometry::VideoGeometry,
    input_capture,
    keyboard::KeyboardEvent,
    paste::{ClipboardText, PasteMode},
    pointer::PointerEvent,
    ui_status::UiStatus,
};
use crossbeam_channel::{Receiver, Sender, bounded};
use std::{
    collections::VecDeque,
    io,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};
use wayland_video::{
    ImageCaptureRequest, PlaybackFailure, PlaybackState, PlaybackStatus, Rectangle,
    ScreenshotRequest,
};

pub(super) const REQUEST_CAPACITY: usize = 4;
pub(super) const INPUT_CAPACITY: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct StreamId(u64);

#[derive(Debug, PartialEq, Eq)]
pub(super) enum UiRequest {
    StartPlayback { stream: StreamId, device: PathBuf },
    StopPlayback { stream: StreamId },
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct UiUpdate {
    /// Playback stream this update belongs to, or None before playback exists.
    pub stream: Option<StreamId>,
    pub status: UiStatus,
    /// None preserves the current layout until capture dimensions are available.
    pub video_geometry: Option<VideoGeometry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct PlaybackUpdate {
    pub stream: StreamId,
    pub status: PlaybackStatus,
    pub frame_hint: bool,
    /// Committed logical video area, also used by relative mouse normalization.
    pub video_rectangle: Option<Rectangle>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ImagePurpose {
    ClipboardImage,
    Ocr,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ImageRequest {
    pub request: ImageCaptureRequest,
    pub purpose: ImagePurpose,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ClipboardWriteKind {
    Image,
    Text,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum ClipboardContent {
    Image(Vec<u8>),
    Text(String),
}

impl ClipboardContent {
    pub(super) fn kind(&self) -> ClipboardWriteKind {
        match self {
            Self::Image(_) => ClipboardWriteKind::Image,
            Self::Text(_) => ClipboardWriteKind::Text,
        }
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum UiEvent {
    Playback(PlaybackUpdate),
    Capture(input_capture::Update),
    CompositorGpu(Option<String>),
    AppLayout(AppLayout),
    KeyboardLayouts(Vec<String>),
    Keyboard(KeyboardEvent),
    Pointer(PointerEvent),
    Clipboard(Result<ClipboardText, String>),
    Screenshot(Result<PathBuf, String>),
    ImageResult {
        purpose: ImagePurpose,
        result: Result<Vec<u8>, String>,
    },
    ClipboardWrite {
        kind: ClipboardWriteKind,
        result: Result<(), String>,
    },
    Closing,
}

enum Input {
    Keyboard(KeyboardEvent),
    Pointer(PointerEvent),
}

#[derive(Default, PartialEq, Eq)]
enum Closing {
    #[default]
    Open,
    Pending,
    Delivered,
}

struct Messages {
    requests: VecDeque<UiRequest>,
    update: Option<UiUpdate>,
    last_update: Option<UiUpdate>,
    playback: Option<PlaybackUpdate>,
    input: VecDeque<Input>,
    input_overflow: bool,
    fullscreen_toggle: bool,
    clipboard_requested: Option<PasteMode>,
    clipboard_result: Option<Result<ClipboardText, String>>,
    screenshot_requested: Option<ScreenshotRequest>,
    screenshot_result: Option<Result<PathBuf, String>>,
    image_requested: Option<ImageRequest>,
    image_result: Option<(ImagePurpose, Result<Vec<u8>, String>)>,
    clipboard_write_requested: Option<ClipboardContent>,
    clipboard_write_result: Option<(ClipboardWriteKind, Result<(), String>)>,
    capture_request: Option<input_capture::Request>,
    capture_update: Option<input_capture::Update>,
    compositor_gpu: Option<Option<String>>,
    app_layout: Option<AppLayout>,
    layout_names: Option<Vec<String>>,
    stream: Option<StreamId>,
    closing: Closing,
    // Called under the message lock: callbacks must only signal, never reenter.
    wake_ui: Option<Box<dyn Fn() + Send>>,
    wake_application: Sender<()>,
}

impl Messages {
    fn wake_ui(&self) {
        if let Some(wakeup) = &self.wake_ui {
            wakeup();
        }
    }

    fn wake_application(&self) {
        let _ = self.wake_application.try_send(());
    }

    fn input(&mut self, event: Input) {
        if self.closing != Closing::Open || self.input_overflow {
            return;
        }
        // Absolute motion may replace only adjacent positions. Relative deltas
        // stay ordered here; the HID worker merges them within report limits.
        if let (
            Input::Pointer(PointerEvent::Motion(location)),
            Some(Input::Pointer(PointerEvent::Motion(previous))),
        ) = (&event, self.input.back())
            && location.rectangle == previous.rectangle
            && location.geometry == previous.geometry
        {
            self.input.pop_back();
        }
        if self.input.len() == INPUT_CAPACITY {
            self.input.clear();
            self.input_overflow = true;
        } else {
            self.input.push_back(event);
        }
        self.wake_application();
    }

    fn enqueue(&mut self, request: UiRequest) -> io::Result<()> {
        if self.requests.len() == REQUEST_CAPACITY {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "UI request queue is full",
            ));
        }
        self.requests.push_back(request);
        // A presentation queued before this lifecycle request is obsolete.
        self.update = None;
        self.last_update = None;
        self.wake_ui();
        Ok(())
    }

    fn close(&mut self) {
        if self.closing == Closing::Open {
            self.closing = Closing::Pending;
            self.requests
                .retain(|request| matches!(request, UiRequest::StopPlayback { .. }));
            self.update = None;
            self.input.clear();
            self.input_overflow = false;
            self.fullscreen_toggle = false;
            self.clipboard_requested = None;
            self.clipboard_result = None;
            self.screenshot_requested = None;
            self.screenshot_result = None;
            self.image_requested = None;
            self.image_result = None;
            self.clipboard_write_requested = None;
            self.clipboard_write_result = None;
            self.capture_request = None;
            self.capture_update = None;
            self.compositor_gpu = None;
            self.app_layout = None;
            self.layout_names = None;
            self.wake_application();
        }
    }
}

fn lock(messages: &Mutex<Messages>) -> MutexGuard<'_, Messages> {
    messages
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) struct ApplicationSide {
    messages: Arc<Mutex<Messages>>,
    wakeups: Receiver<()>,
    next_stream: u64,
    playback: Option<PlaybackStatus>,
    stop_requested: bool,
}

pub(super) struct UiSide {
    messages: Arc<Mutex<Messages>>,
}

pub(super) fn bridge() -> (ApplicationSide, UiSide) {
    let (wake_application, wakeups) = bounded(1);
    let messages = Arc::new(Mutex::new(Messages {
        requests: VecDeque::new(),
        update: None,
        last_update: None,
        playback: None,
        input: VecDeque::new(),
        input_overflow: false,
        fullscreen_toggle: false,
        clipboard_requested: None,
        clipboard_result: None,
        screenshot_requested: None,
        screenshot_result: None,
        image_requested: None,
        image_result: None,
        clipboard_write_requested: None,
        clipboard_write_result: None,
        capture_request: None,
        capture_update: None,
        compositor_gpu: None,
        app_layout: None,
        layout_names: None,
        stream: None,
        closing: Closing::Open,
        wake_ui: None,
        wake_application,
    }));
    (
        ApplicationSide {
            messages: Arc::clone(&messages),
            wakeups,
            next_stream: 0,
            playback: None,
            stop_requested: false,
        },
        UiSide { messages },
    )
}

impl ApplicationSide {
    pub(super) fn request_capture(&self, request: input_capture::Request) {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Open {
            messages.capture_request = Some(request);
            messages.wake_ui();
        }
    }

    pub(super) fn request_clipboard(&self, mode: PasteMode) {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Open {
            messages.clipboard_requested = Some(mode);
            messages.wake_ui();
        }
    }

    pub(super) fn request_screenshot(&self, request: ScreenshotRequest) {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Open {
            messages.screenshot_requested = Some(request);
            messages.wake_ui();
        }
    }

    fn request_image(&self, request: ImageCaptureRequest, purpose: ImagePurpose) {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Open {
            messages.image_requested = Some(ImageRequest { request, purpose });
            messages.wake_ui();
        }
    }

    pub(super) fn request_clipboard_image(&self, request: ImageCaptureRequest) {
        self.request_image(request, ImagePurpose::ClipboardImage);
    }

    pub(super) fn request_ocr_image(&self, request: ImageCaptureRequest) {
        self.request_image(request, ImagePurpose::Ocr);
    }

    pub(super) fn request_clipboard_write(&self, content: ClipboardContent) {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Open {
            messages.clipboard_write_requested = Some(content);
            messages.wake_ui();
        }
    }

    pub(super) fn toggle_fullscreen(&self) {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Open {
            // Two toggles cancel. Repeated shortcuts cannot fill the playback
            // lifecycle queue or be lost when a new capture stream starts.
            messages.fullscreen_toggle = !messages.fullscreen_toggle;
            messages.wake_ui();
        }
    }

    pub(super) fn start_playback(&mut self, device: PathBuf) -> io::Result<()> {
        let mut messages = lock(&self.messages);
        if messages.closing != Closing::Open {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "UI is closing"));
        }
        if messages.stream.is_some()
            && self
                .playback
                .as_ref()
                .is_none_or(|status| status.state != PlaybackState::Stopped)
        {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "Previous playback is still pending or active",
            ));
        }
        if self
            .playback
            .as_ref()
            .is_some_and(|status| matches!(status.failure, Some(PlaybackFailure::CleanupFailed(_))))
        {
            return Err(io::Error::other(
                "Previous playback teardown failed; cannot start a replacement",
            ));
        }
        let next = self
            .next_stream
            .checked_add(1)
            .ok_or_else(|| io::Error::other("Playback stream identifiers exhausted"))?;
        let stream = StreamId(next);
        messages.enqueue(UiRequest::StartPlayback { stream, device })?;
        messages.stream = Some(stream);
        messages.playback = None;
        self.next_stream = next;
        self.playback = None;
        self.stop_requested = false;
        Ok(())
    }

    pub(super) fn stop_playback(&mut self) -> io::Result<()> {
        if self.stop_requested
            || self.playback.as_ref().is_some_and(|status| {
                matches!(
                    status.state,
                    PlaybackState::Stopping | PlaybackState::Stopped
                )
            })
        {
            return Ok(());
        }
        let mut messages = lock(&self.messages);
        if let Some(stream) = messages.stream {
            messages.enqueue(UiRequest::StopPlayback { stream })?;
            self.stop_requested = true;
        }
        Ok(())
    }

    pub(super) fn current_status(&self) -> Option<PlaybackStatus> {
        let mut status = self.playback.clone()?;
        if self.stop_requested
            && matches!(
                status.state,
                PlaybackState::Starting
                    | PlaybackState::WaitingForFirstFrame
                    | PlaybackState::Playing
            )
        {
            status.state = PlaybackState::Stopping;
        }
        Some(status)
    }

    pub(super) fn poll_event(&mut self) -> Option<UiEvent> {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Pending {
            messages.closing = Closing::Delivered;
            return Some(UiEvent::Closing);
        }
        if std::mem::take(&mut messages.input_overflow) {
            return Some(UiEvent::Keyboard(KeyboardEvent::Overflow));
        }
        if let Some(update) = messages.capture_update.take() {
            return Some(UiEvent::Capture(update));
        }
        if let Some(gpu) = messages.compositor_gpu.take() {
            return Some(UiEvent::CompositorGpu(gpu));
        }
        if let Some(update) = messages.playback.take() {
            self.playback = Some(update.status.clone());
            return Some(UiEvent::Playback(update));
        }
        if let Some(result) = messages.clipboard_result.take() {
            return Some(UiEvent::Clipboard(result));
        }
        if let Some(result) = messages.screenshot_result.take() {
            return Some(UiEvent::Screenshot(result));
        }
        if let Some((purpose, result)) = messages.image_result.take() {
            return Some(UiEvent::ImageResult { purpose, result });
        }
        if let Some((kind, result)) = messages.clipboard_write_result.take() {
            return Some(UiEvent::ClipboardWrite { kind, result });
        }
        if let Some(app_layout) = messages.app_layout.take() {
            return Some(UiEvent::AppLayout(app_layout));
        }
        if let Some(layout_names) = messages.layout_names.take() {
            return Some(UiEvent::KeyboardLayouts(layout_names));
        }
        messages.input.pop_front().map(|event| match event {
            Input::Keyboard(event) => UiEvent::Keyboard(event),
            Input::Pointer(event) => UiEvent::Pointer(event),
        })
    }

    pub(super) fn is_closing(&self) -> bool {
        lock(&self.messages).closing != Closing::Open
    }

    pub(super) fn present(&self, status: UiStatus, video_geometry: Option<VideoGeometry>) {
        let mut messages = lock(&self.messages);
        if messages.closing != Closing::Open {
            return;
        }
        let update = UiUpdate {
            stream: messages.stream,
            status,
            video_geometry,
        };
        if messages.last_update.as_ref() != Some(&update) {
            messages.update = Some(update.clone());
            messages.last_update = Some(update);
            messages.wake_ui();
        }
    }

    /// Wait for work or the next recovery deadline. A wake queued during control
    /// processing remains pending, so publication cannot race the wait to sleep.
    pub(super) fn wait(&self, timeout: Option<std::time::Duration>) -> io::Result<()> {
        match timeout {
            Some(timeout) => match self.wakeups.recv_timeout(timeout) {
                Ok(()) | Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(()),
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                    Err(io::Error::other("Application wake channel disconnected"))
                }
            },
            None => self
                .wakeups
                .recv()
                .map_err(|_| io::Error::other("Application wake channel disconnected")),
        }
    }

    pub(super) fn wakeup(&self) -> impl Fn() + Send + Sync + 'static {
        let wakeup = lock(&self.messages).wake_application.clone();
        move || {
            let _ = wakeup.try_send(());
        }
    }
}

impl UiSide {
    pub(super) fn publish_compositor_gpu(&self, name: Option<String>) {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Open {
            messages.compositor_gpu = Some(name);
            messages.wake_application();
        }
    }

    pub(super) fn take_clipboard_request(&self) -> Option<PasteMode> {
        std::mem::take(&mut lock(&self.messages).clipboard_requested)
    }

    pub(super) fn publish_clipboard(&self, result: Result<ClipboardText, String>) {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Open {
            messages.clipboard_result = Some(result);
            messages.wake_application();
        }
    }

    pub(super) fn take_screenshot_request(&self) -> Option<ScreenshotRequest> {
        lock(&self.messages).screenshot_requested.take()
    }

    pub(super) fn publish_screenshot(&self, result: Result<PathBuf, String>) {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Open {
            messages.screenshot_result = Some(result);
            messages.wake_application();
        }
    }

    pub(super) fn take_image_request(&self) -> Option<ImageRequest> {
        lock(&self.messages).image_requested.take()
    }

    pub(super) fn publish_image_result(
        &self,
        purpose: ImagePurpose,
        result: Result<Vec<u8>, String>,
    ) {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Open {
            messages.image_result = Some((purpose, result));
            messages.wake_application();
        }
    }

    pub(super) fn take_clipboard_write_request(&self) -> Option<ClipboardContent> {
        lock(&self.messages).clipboard_write_requested.take()
    }

    pub(super) fn publish_clipboard_write(
        &self,
        kind: ClipboardWriteKind,
        result: Result<(), String>,
    ) {
        let mut messages = lock(&self.messages);
        if messages.closing == Closing::Open {
            messages.clipboard_write_result = Some((kind, result));
            messages.wake_application();
        }
    }

    pub(super) fn take_capture_request(&self) -> Option<input_capture::Request> {
        lock(&self.messages).capture_request.take()
    }

    pub(super) fn capture_notifier(&self) -> impl Fn(input_capture::Update) + Send + 'static {
        let messages = Arc::clone(&self.messages);
        move |update| {
            let mut messages = lock(&messages);
            if messages.closing == Closing::Open {
                messages.capture_update = Some(update);
                messages.wake_application();
            }
        }
    }

    pub(super) fn take_fullscreen_toggle(&self) -> bool {
        std::mem::take(&mut lock(&self.messages).fullscreen_toggle)
    }

    pub(super) fn keyboard_notifier(&self) -> impl Fn(KeyboardEvent) + Send + 'static {
        let messages = Arc::clone(&self.messages);
        move |event| lock(&messages).input(Input::Keyboard(event))
    }

    pub(super) fn app_layout_notifier(&self) -> impl Fn(AppLayout) + Send + 'static {
        let messages = Arc::clone(&self.messages);
        move |app_layout| {
            let mut messages = lock(&messages);
            if messages.closing == Closing::Open && messages.app_layout.is_none() {
                messages.app_layout = Some(app_layout);
                messages.wake_application();
            }
        }
    }

    pub(super) fn layout_names_notifier(&self) -> impl Fn(Vec<String>) + Send + 'static {
        let messages = Arc::clone(&self.messages);
        move |layout_names| {
            let mut messages = lock(&messages);
            if messages.closing == Closing::Open {
                messages.layout_names = Some(layout_names);
                messages.wake_application();
            }
        }
    }

    pub(super) fn pointer_notifier(&self) -> impl Fn(PointerEvent) + Send + 'static {
        let messages = Arc::clone(&self.messages);
        move |event| lock(&messages).input(Input::Pointer(event))
    }

    pub(super) fn wakeup(&self) -> impl Fn() + Send + Sync + 'static {
        let messages = Arc::clone(&self.messages);
        move || lock(&messages).wake_ui()
    }

    pub(super) fn poll_request(&mut self) -> Option<UiRequest> {
        lock(&self.messages).requests.pop_front()
    }

    pub(super) fn take_update(&mut self) -> Option<UiUpdate> {
        lock(&self.messages).update.take()
    }

    pub(super) fn publish(&self, mut update: PlaybackUpdate) {
        let mut messages = lock(&self.messages);
        if messages.stream != Some(update.stream) {
            return;
        }
        if let Some(pending) = &messages.playback {
            update.frame_hint |= pending.frame_hint;
        }
        messages.playback = Some(update);
        messages.wake_application();
    }

    pub(super) fn set_wakeup(&self, wakeup: impl Fn() + Send + 'static) {
        let mut messages = lock(&self.messages);
        messages.wake_ui = Some(Box::new(wakeup));
        if !messages.requests.is_empty()
            || messages.update.is_some()
            || messages.fullscreen_toggle
            || messages.clipboard_requested.is_some()
            || messages.screenshot_requested.is_some()
            || messages.image_requested.is_some()
            || messages.clipboard_write_requested.is_some()
            || messages.capture_request.is_some()
            || messages.app_layout.is_some()
            || messages.layout_names.is_some()
        {
            messages.wake_ui();
        }
    }

    pub(super) fn closing_notifier(&self) -> impl Fn() + Send + 'static {
        let messages = Arc::clone(&self.messages);
        move || lock(&messages).close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::pointer::Location;
    use crate::application::ui_status::VideoStatus;
    use crossbeam_channel::bounded;

    #[test]
    fn relative_deltas_remain_ordered_across_button_wheel_and_keyboard_boundaries() {
        use super::super::{keyboard::KeyboardId, pointer::RelativeEvent};
        use crate::hid_input::{ButtonState, MouseButton, RelativeMotion};
        let (mut application, ui) = bridge();
        let capture = input_capture::Request::default().id;
        let relative = |event| UiEvent::Pointer(PointerEvent::Relative { capture, event });
        let motion = || relative(RelativeEvent::Motion(RelativeMotion { dx: 0.25, dy: -0.5 }));
        let events = [
            motion(),
            motion(),
            relative(RelativeEvent::Button {
                button: MouseButton::Left,
                state: ButtonState::Pressed,
            }),
            motion(),
            UiEvent::Keyboard(KeyboardEvent::Enter(KeyboardId(1))),
            motion(),
            relative(RelativeEvent::Wheel { delta: -0.5 }),
            relative(RelativeEvent::Button {
                button: MouseButton::Left,
                state: ButtonState::Released,
            }),
        ];
        for event in &events {
            match event {
                UiEvent::Keyboard(event) => ui.keyboard_notifier()(*event),
                UiEvent::Pointer(event) => ui.pointer_notifier()(*event),
                _ => unreachable!(),
            }
        }
        for event in events {
            assert_eq!(application.poll_event(), Some(event));
        }
        assert_eq!(application.poll_event(), None);
    }

    #[test]
    fn app_layout_is_delivered_once_and_later_selections_are_ignored() {
        use crate::{
            application::app_layout::{self, AppLayout, AppLayoutChoice},
            text_input::local_test_keymap,
        };
        let (mut application, ui) = bridge();
        let notify = ui.app_layout_notifier();
        let keymap = local_test_keymap("de", "", "");
        let german = app_layout::select(
            &keymap,
            AppLayoutChoice::Auto,
            &app_layout::required_characters(None),
        )
        .unwrap()
        .layout;
        notify(german.clone());
        notify(AppLayout::us());
        assert_eq!(application.poll_event(), Some(UiEvent::AppLayout(german)));
        assert_eq!(application.poll_event(), None);
    }

    #[test]
    fn image_requests_and_clipboard_writes_coalesce_and_stop_on_close() {
        let (mut application, ui) = bridge();
        let request = |x| ImageCaptureRequest {
            output_dimensions: Some((640, 360)),
            region: Some(wayland_video::ScreenshotRegion {
                x,
                y: 0,
                width: 100,
                height: 100,
            }),
        };
        application.request_clipboard_image(request(1));
        application.request_ocr_image(request(2));
        assert_eq!(
            ui.take_image_request(),
            Some(ImageRequest {
                request: request(2),
                purpose: ImagePurpose::Ocr,
            })
        );
        assert_eq!(ui.take_image_request(), None);
        ui.publish_image_result(ImagePurpose::Ocr, Ok(vec![1, 2]));
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::ImageResult {
                purpose: ImagePurpose::Ocr,
                result: Ok(vec![1, 2]),
            })
        );
        application.request_clipboard_write(ClipboardContent::Text("text".into()));
        assert_eq!(
            ui.take_clipboard_write_request(),
            Some(ClipboardContent::Text("text".into()))
        );
        ui.publish_clipboard_write(ClipboardWriteKind::Text, Ok(()));
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::ClipboardWrite {
                kind: ClipboardWriteKind::Text,
                result: Ok(()),
            })
        );
        assert_eq!(application.poll_event(), None);
        ui.layout_names_notifier()(vec!["English".into(), "Ukrainian".into()]);
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::KeyboardLayouts(vec![
                "English".into(),
                "Ukrainian".into()
            ]))
        );
        ui.closing_notifier()();
        application.request_clipboard_image(request(3));
        assert_eq!(ui.take_image_request(), None);
        ui.publish_image_result(ImagePurpose::ClipboardImage, Err("late".into()));
        assert_eq!(application.poll_event(), Some(UiEvent::Closing));
        assert_eq!(application.poll_event(), None);
    }

    #[test]
    fn clipboard_requests_coalesce_wake_on_registration_and_stop_on_close() {
        let (mut application, ui) = bridge();
        application.request_clipboard(PasteMode::Text);
        application.request_clipboard(PasteMode::SerialNumber);
        let (sent, received) = bounded(1);
        ui.set_wakeup(move || {
            let _ = sent.try_send(());
        });
        received.try_recv().unwrap();
        assert_eq!(ui.take_clipboard_request(), Some(PasteMode::SerialNumber));
        assert_eq!(ui.take_clipboard_request(), None);
        ui.publish_clipboard(Ok(ClipboardText {
            text: "Привіт".into(),
            keymap: Arc::from("keymap snapshot"),
            mode: PasteMode::SerialNumber,
        }));
        assert!(
            matches!(application.poll_event(), Some(UiEvent::Clipboard(Ok(snapshot)))
            if snapshot.text == "Привіт" && &*snapshot.keymap == "keymap snapshot" && snapshot.mode == PasteMode::SerialNumber)
        );
        assert!(application.poll_event().is_none());
        application.request_clipboard(PasteMode::Text);
        ui.closing_notifier()();
        assert_eq!(ui.take_clipboard_request(), None);
        ui.publish_clipboard(Err("late completion".into()));
        assert_eq!(application.poll_event(), Some(UiEvent::Closing));
        assert!(application.poll_event().is_none());
    }

    #[test]
    fn screenshot_requests_and_results_coalesce_and_stop_on_close() {
        let (mut application, ui) = bridge();
        let request = |directory: &str, output_dimensions| ScreenshotRequest {
            directory: PathBuf::from(directory),
            output_dimensions,
            region: None,
        };
        application.request_screenshot(request("/tmp/first", Some((1440, 1080))));
        application.request_screenshot(request("/tmp/second", Some((1440, 1080))));
        let (sent, received) = bounded(1);
        ui.set_wakeup(move || {
            let _ = sent.try_send(());
        });
        received.try_recv().unwrap();
        assert_eq!(
            ui.take_screenshot_request(),
            Some(request("/tmp/second", Some((1440, 1080))))
        );
        assert_eq!(ui.take_screenshot_request(), None);
        ui.publish_screenshot(Ok(PathBuf::from("/tmp/second/shot.png")));
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::Screenshot(Ok(PathBuf::from(
                "/tmp/second/shot.png"
            ))))
        );
        assert_eq!(application.poll_event(), None);
        ui.closing_notifier()();
        application.request_screenshot(request("/tmp/late", None));
        assert_eq!(ui.take_screenshot_request(), None);
        ui.publish_screenshot(Err("late".into()));
        assert_eq!(application.poll_event(), Some(UiEvent::Closing));
        assert_eq!(application.poll_event(), None);
    }

    #[test]
    fn capture_requests_coalesce_independently_of_playback_and_wake_on_registration() {
        use super::super::ui_status::InputMode;
        let (application, ui) = bridge();
        let mut capture = input_capture::Control::default();
        let now = std::time::Instant::now();
        application.request_capture(capture.select(InputMode::Relative, now).unwrap());
        let cancel = capture.select(InputMode::Absolute, now).unwrap();
        application.request_capture(cancel);
        let (sent, received) = bounded(1);
        ui.set_wakeup(move || {
            let _ = sent.try_send(());
        });
        received.try_recv().unwrap();
        assert_eq!(ui.take_capture_request(), Some(cancel));
        assert_eq!(ui.take_capture_request(), None);
        assert!(lock(&ui.messages).requests.is_empty());
        ui.closing_notifier()();
        application.request_capture(cancel);
        assert_eq!(ui.take_capture_request(), None);
    }

    #[test]
    fn capture_feedback_survives_input_overflow_and_reports_latest_confirmation() {
        use super::super::keyboard::KeyboardId;
        let (mut application, ui) = bridge();
        let keyboard = ui.keyboard_notifier();
        let capture = ui.capture_notifier();
        let id = input_capture::Request::default().id;
        capture(input_capture::Update {
            id,
            status: input_capture::Status::Pending,
        });
        capture(input_capture::Update {
            id,
            status: input_capture::Status::Active,
        });
        for id in 0..=INPUT_CAPACITY as u64 {
            keyboard(KeyboardEvent::Enter(KeyboardId(id)));
        }
        let ended = input_capture::Update {
            id,
            status: input_capture::Status::Ended(input_capture::EndReason::Revoked),
        };
        capture(ended);
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::Keyboard(KeyboardEvent::Overflow))
        );
        assert_eq!(application.poll_event(), Some(UiEvent::Capture(ended)));
        assert_eq!(application.poll_event(), None);
        ui.closing_notifier()();
        capture(ended);
        assert_eq!(application.poll_event(), Some(UiEvent::Closing));
        assert_eq!(application.poll_event(), None);
    }

    fn motion(x: f64, rectangle: (i32, i32, i32, i32)) -> PointerEvent {
        PointerEvent::Motion(Location {
            position: (x, 10.0),
            rectangle,
            geometry: VideoGeometry::capture((1920, 1080)).unwrap(),
            viewport: crate::video_geometry::Viewport::fit(),
        })
    }

    #[test]
    fn pointer_motion_coalesces_only_between_input_and_geometry_boundaries() {
        use super::super::keyboard::KeyboardId;
        let (mut application, ui) = bridge();
        let pointer = ui.pointer_notifier();
        let keyboard = ui.keyboard_notifier();
        let area = (0, 0, 960, 540);
        let resized = (0, 0, 800, 450);
        for x in 0..1000 {
            pointer(motion(f64::from(x), area));
        }
        assert_eq!(lock(&ui.messages).input.len(), 1);
        keyboard(KeyboardEvent::Enter(KeyboardId(1)));
        pointer(motion(20.0, area));
        pointer(motion(30.0, resized));
        pointer(PointerEvent::Leave);
        pointer(motion(40.0, resized));
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::Pointer(motion(999.0, area)))
        );
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::Keyboard(KeyboardEvent::Enter(KeyboardId(1))))
        );
        for event in [
            motion(20.0, area),
            motion(30.0, resized),
            PointerEvent::Leave,
            motion(40.0, resized),
        ] {
            assert_eq!(application.poll_event(), Some(UiEvent::Pointer(event)));
        }
        assert_eq!(application.poll_event(), None);
        assert_eq!(application.wakeups.len(), 1);
    }

    #[test]
    fn identical_display_rectangles_do_not_merge_different_geometry_snapshots() {
        use super::super::geometry::{AspectSelection, ScaleMode, ScaleSettings};
        let (mut application, ui) = bridge();
        let pointer = ui.pointer_notifier();
        let PointerEvent::Motion(original) = motion(10.0, (0, 0, 960, 540)) else {
            unreachable!();
        };
        let changed = Location {
            geometry: VideoGeometry {
                transformation: ScaleSettings {
                    aspect: AspectSelection::FourThree,
                    mode: ScaleMode::PreserveCaptureAspect,
                }
                .calculate((1920, 1080), None)
                .unwrap(),
                ..original.geometry
            },
            ..original
        };
        let new_units = Location {
            geometry: VideoGeometry {
                source_dimensions: (800, 600),
                ..changed.geometry
            },
            ..changed
        };
        let latest = Location {
            position: (40.0, 10.0),
            ..new_units
        };
        // A mapping change can leave both the displayed rectangle and OSD units
        // unchanged. An OSD-unit change can leave the mapping unchanged as well.
        for location in [original, changed, new_units, latest] {
            pointer(PointerEvent::Motion(location));
        }
        for location in [original, changed, latest] {
            assert_eq!(
                application.poll_event(),
                Some(UiEvent::Pointer(PointerEvent::Motion(location)))
            );
        }
        assert_eq!(application.poll_event(), None);
    }

    #[test]
    fn button_and_wheel_transitions_are_not_coalesced_or_crossed_by_motion() {
        use crate::hid_input::{ButtonState, MouseButton};
        let (mut application, ui) = bridge();
        let notify = ui.pointer_notifier();
        let area = (0, 0, 960, 540);
        let location = Location {
            position: (20.0, 10.0),
            rectangle: area,
            geometry: VideoGeometry::capture((1920, 1080)).unwrap(),
            viewport: crate::video_geometry::Viewport::fit(),
        };
        let press = PointerEvent::Button {
            location: Some(location),
            button: MouseButton::Left,
            state: ButtonState::Pressed,
        };
        let wheel = PointerEvent::Wheel {
            location,
            delta: 1.0,
        };
        let release = PointerEvent::Button {
            location: Some(location),
            button: MouseButton::Left,
            state: ButtonState::Released,
        };
        for event in [
            motion(10.0, area),
            motion(20.0, area),
            press,
            motion(30.0, area),
            wheel,
            release,
            motion(40.0, area),
            motion(50.0, area),
        ] {
            notify(event);
        }
        for event in [
            motion(20.0, area),
            press,
            motion(30.0, area),
            wheel,
            release,
            motion(50.0, area),
        ] {
            assert_eq!(application.poll_event(), Some(UiEvent::Pointer(event)));
        }
        assert_eq!(application.poll_event(), None);
    }

    #[test]
    fn mixed_input_overflow_clears_stale_motion_and_close_rejects_new_motion() {
        use super::super::keyboard::KeyboardId;
        let (mut application, ui) = bridge();
        let pointer = ui.pointer_notifier();
        let keyboard = ui.keyboard_notifier();
        for id in 0..INPUT_CAPACITY as u64 {
            keyboard(KeyboardEvent::Enter(KeyboardId(id)));
        }
        pointer(motion(30.0, (0, 0, 960, 540)));
        pointer(motion(40.0, (0, 0, 960, 540)));
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::Keyboard(KeyboardEvent::Overflow))
        );
        assert_eq!(application.poll_event(), None);
        ui.closing_notifier()();
        pointer(motion(50.0, (0, 0, 960, 540)));
        assert_eq!(application.poll_event(), Some(UiEvent::Closing));
        assert_eq!(application.poll_event(), None);
    }
    use std::{thread, time::Duration};
    use wayland_video::FrameState;

    const WAIT: Duration = Duration::from_secs(5);

    fn status(state: PlaybackState) -> PlaybackStatus {
        PlaybackStatus {
            state,
            frames: FrameState::Recent,
            fps_hundredths: None,
            capture_dimensions: Some((1920, 1080)),
            capture_format: None,
            capture_frame_rate: None,
            path: None,
            hardware: None,
            attempt_failures: Vec::new(),
            failure: None,
        }
    }

    fn start(application: &mut ApplicationSide, ui: &mut UiSide) -> StreamId {
        application
            .start_playback("/dev/video-test".into())
            .unwrap();
        match ui.poll_request().unwrap() {
            UiRequest::StartPlayback { stream, device } => {
                assert_eq!(device, PathBuf::from("/dev/video-test"));
                stream
            }
            other => panic!("Expected start, got {other:?}"),
        }
    }

    fn publish(ui: &UiSide, stream: StreamId, state: PlaybackState, frame_hint: bool) {
        ui.publish(PlaybackUpdate {
            stream,
            status: status(state),
            frame_hint,
            video_rectangle: None,
        });
    }

    #[test]
    fn starts_remain_pending_until_acknowledged_and_late_old_stream_events_are_ignored() {
        let (mut application, mut ui) = bridge();
        let first = start(&mut application, &mut ui);
        assert_eq!(application.current_status(), None);
        assert_eq!(
            application
                .start_playback("second".into())
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        publish(&ui, first, PlaybackState::Starting, false);
        application.poll_event().unwrap();
        assert_eq!(
            application.current_status().unwrap().state,
            PlaybackState::Starting
        );
        assert_eq!(
            application
                .start_playback("second".into())
                .unwrap_err()
                .kind(),
            io::ErrorKind::WouldBlock
        );
        publish(&ui, first, PlaybackState::Stopped, false);
        application.poll_event().unwrap();
        // An unconsumed old hint must not leak into the next stream.
        publish(&ui, first, PlaybackState::Stopped, true);
        let second = start(&mut application, &mut ui);
        assert!(second > first);
        assert_eq!(application.poll_event(), None);
        publish(&ui, second, PlaybackState::Starting, false);
        publish(&ui, first, PlaybackState::Stopped, true);
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::Playback(PlaybackUpdate {
                stream: second,
                status: status(PlaybackState::Starting),
                frame_hint: false,
                video_rectangle: None,
            }))
        );
    }

    #[test]
    fn playback_snapshots_coalesce_but_preserve_frame_hints() {
        let (mut application, mut ui) = bridge();
        let stream = start(&mut application, &mut ui);
        publish(&ui, stream, PlaybackState::Starting, true);
        publish(&ui, stream, PlaybackState::Playing, false);
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::Playback(PlaybackUpdate {
                stream,
                status: status(PlaybackState::Playing),
                frame_hint: true,
                video_rectangle: None,
            }))
        );
        assert_eq!(application.poll_event(), None);
        publish(&ui, stream, PlaybackState::Playing, false);
        assert!(matches!(
            application.poll_event(),
            Some(UiEvent::Playback(PlaybackUpdate {
                frame_hint: false,
                ..
            }))
        ));
    }

    #[test]
    fn presentation_without_a_playback_stream_still_reaches_the_ui() {
        let (application, mut ui) = bridge();
        let (wake, awakened) = bounded(1);
        ui.set_wakeup(move || {
            let _ = wake.try_send(());
        });

        application.present(UiStatus::default(), None);
        awakened.recv_timeout(WAIT).unwrap();
        assert_eq!(
            ui.take_update(),
            Some(UiUpdate {
                stream: None,
                status: UiStatus::default(),
                video_geometry: None,
            })
        );
    }

    #[test]
    fn presentation_keeps_only_the_latest_update_and_skips_identical_publications() {
        let (mut application, mut ui) = bridge();
        let stream = start(&mut application, &mut ui);
        let (wake, awakened) = bounded(1);
        ui.set_wakeup(move || {
            let _ = wake.try_send(());
        });
        for width in 1920..2000 {
            application.present(UiStatus::default(), VideoGeometry::capture((width, 1080)));
        }
        awakened.recv_timeout(WAIT).unwrap();
        let expected = UiUpdate {
            stream: Some(stream),
            status: UiStatus::default(),
            video_geometry: VideoGeometry::capture((1999, 1080)),
        };
        assert_eq!(ui.take_update().as_ref(), Some(&expected));
        assert_eq!(ui.take_update(), None);
        application.present(expected.status.clone(), expected.video_geometry);
        assert!(awakened.is_empty());
        application.present(
            UiStatus {
                video: VideoStatus::Receiving,
                ..expected.status
            },
            expected.video_geometry,
        );
        awakened.recv_timeout(WAIT).unwrap();
        assert_eq!(
            ui.take_update().unwrap().status.video,
            VideoStatus::Receiving
        );
    }

    #[test]
    fn lifecycle_requests_are_ordered_bounded_and_full_does_not_consume_a_stream_id() {
        let (mut application, mut ui) = bridge();
        {
            let mut messages = lock(&ui.messages);
            for id in 1..=REQUEST_CAPACITY as u64 {
                messages
                    .enqueue(UiRequest::StopPlayback {
                        stream: StreamId(id),
                    })
                    .unwrap();
            }
        }
        assert_eq!(
            application.start_playback("new".into()).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(application.next_stream, 0);
        for id in 1..=REQUEST_CAPACITY as u64 {
            assert_eq!(
                ui.poll_request(),
                Some(UiRequest::StopPlayback {
                    stream: StreamId(id)
                })
            );
        }
        assert_eq!(ui.poll_request(), None);
        assert_eq!(start(&mut application, &mut ui), StreamId(1));
    }

    #[test]
    fn queued_stop_invalidates_earlier_presentation_and_waits_for_stopped_before_restart() {
        for state in [
            PlaybackState::Starting,
            PlaybackState::WaitingForFirstFrame,
            PlaybackState::Playing,
        ] {
            let (mut application, mut ui) = bridge();
            let stream = start(&mut application, &mut ui);
            publish(&ui, stream, state, false);
            application.poll_event().unwrap();
            application.present(UiStatus::default(), None);
            application.stop_playback().unwrap();
            application.stop_playback().unwrap();
            assert_eq!(ui.take_update(), None);
            assert_eq!(ui.poll_request(), Some(UiRequest::StopPlayback { stream }));
            assert_eq!(ui.poll_request(), None);
            assert_eq!(
                application.current_status().unwrap().state,
                PlaybackState::Stopping
            );
            // A snapshot taken before UI applied stop cannot restore Playing.
            publish(&ui, stream, PlaybackState::Playing, false);
            application.poll_event().unwrap();
            assert_eq!(
                application.current_status().unwrap().state,
                PlaybackState::Stopping
            );
            assert_eq!(
                application.start_playback("new".into()).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            publish(&ui, stream, PlaybackState::Stopped, false);
            application.poll_event().unwrap();
            assert!(start(&mut application, &mut ui) > stream);
        }
    }

    #[test]
    fn cleanup_failure_prevents_replacement() {
        let (mut application, mut ui) = bridge();
        let stream = start(&mut application, &mut ui);
        let mut stopped = status(PlaybackState::Stopped);
        stopped.failure = Some(PlaybackFailure::CleanupFailed("unsafe to replace".into()));
        ui.publish(PlaybackUpdate {
            stream,
            status: stopped,
            frame_hint: false,
            video_rectangle: None,
        });
        application.poll_event().unwrap();
        assert_eq!(
            application.start_playback("new".into()).unwrap_err().kind(),
            io::ErrorKind::Other
        );
        assert_eq!(ui.poll_request(), None);
    }

    #[test]
    fn closing_is_latched_prioritized_and_discards_queued_starts_and_presentation() {
        let (mut application, mut ui) = bridge();
        application.start_playback("first".into()).unwrap();
        let stream = StreamId(1);
        publish(&ui, stream, PlaybackState::Starting, false);
        application.present(UiStatus::default(), None);
        let notify_closing = ui.closing_notifier();
        notify_closing();
        notify_closing();
        assert!(application.is_closing());
        assert_eq!(application.poll_event(), Some(UiEvent::Closing));
        assert!(matches!(
            application.poll_event(),
            Some(UiEvent::Playback(_))
        ));
        assert_eq!(application.poll_event(), None);
        assert_eq!(ui.poll_request(), None);
        assert_eq!(ui.take_update(), None);
        assert_eq!(
            application.start_playback("new".into()).unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
        application.present(UiStatus::default(), VideoGeometry::capture((1920, 1080)));
        assert_eq!(ui.take_update(), None);
        application.stop_playback().unwrap();
        assert_eq!(ui.poll_request(), Some(UiRequest::StopPlayback { stream }));
    }

    #[test]
    fn messages_cross_threads_and_late_wakeup_registration_signals_pending_work() {
        let (mut application, ui) = bridge();
        let (wake_ui, ui_awake) = bounded(1);
        application
            .start_playback("/dev/video-test".into())
            .unwrap();
        ui.set_wakeup(move || {
            let _ = wake_ui.try_send(());
        });
        let worker = thread::spawn(move || {
            let mut ui = ui;
            ui_awake.recv_timeout(WAIT).unwrap();
            let UiRequest::StartPlayback { stream, .. } = ui.poll_request().unwrap() else {
                panic!("Expected start");
            };
            publish(&ui, stream, PlaybackState::Playing, false);
        });
        application.wait(Some(WAIT)).unwrap();
        assert!(matches!(
            application.poll_event(),
            Some(UiEvent::Playback(_))
        ));
        assert_eq!(
            application.current_status().unwrap().state,
            PlaybackState::Playing
        );
        worker.join().unwrap();
    }

    #[test]
    fn external_wakes_coalesce_and_survive_publication_before_wait() {
        let (application, _ui) = bridge();
        let wakeup = application.wakeup();
        for _ in 0..100 {
            wakeup();
        }
        assert_eq!(application.wakeups.len(), 1);
        application.wait(None).unwrap();
        assert!(application.wakeups.is_empty());
        application.wait(Some(Duration::ZERO)).unwrap();
        assert!(application.wakeups.is_empty());
    }

    #[test]
    fn keyboard_transitions_remain_ordered_and_independent_of_playback_streams() {
        use super::super::keyboard::KeyboardId;
        use crate::{hid_input::ButtonState, hid_key::HidKey};

        let (mut application, mut ui) = bridge();
        let notify = ui.keyboard_notifier();
        let events = [
            KeyboardEvent::Enter(KeyboardId(1)),
            KeyboardEvent::Key {
                keyboard: KeyboardId(1),
                key: HidKey::A,
                state: ButtonState::Pressed,
            },
            KeyboardEvent::Key {
                keyboard: KeyboardId(1),
                key: HidKey::A,
                state: ButtonState::Pressed,
            },
            KeyboardEvent::Key {
                keyboard: KeyboardId(1),
                key: HidKey::B,
                state: ButtonState::Released,
            },
            KeyboardEvent::Leave(KeyboardId(1)),
        ];
        for event in events {
            notify(event);
        }
        start(&mut application, &mut ui);
        application.wait(Some(WAIT)).unwrap();
        for event in events {
            assert_eq!(application.poll_event(), Some(UiEvent::Keyboard(event)));
        }
        assert_eq!(application.poll_event(), None);
    }

    #[test]
    fn input_overflow_invalidates_queued_keys_and_closing_remains_deliverable() {
        use super::super::keyboard::KeyboardId;
        let (mut application, ui) = bridge();
        let notify = ui.keyboard_notifier();
        for id in 0..INPUT_CAPACITY as u64 {
            notify(KeyboardEvent::Enter(KeyboardId(id)));
        }
        assert_eq!(lock(&application.messages).input.len(), INPUT_CAPACITY);
        notify(KeyboardEvent::Leave(KeyboardId(0)));
        notify(KeyboardEvent::Enter(KeyboardId(999)));
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::Keyboard(KeyboardEvent::Overflow))
        );
        assert_eq!(application.poll_event(), None);
        notify(KeyboardEvent::Enter(KeyboardId(1000)));
        assert_eq!(
            application.poll_event(),
            Some(UiEvent::Keyboard(KeyboardEvent::Enter(KeyboardId(1000))))
        );
        for id in 0..=INPUT_CAPACITY as u64 {
            notify(KeyboardEvent::Enter(KeyboardId(id)));
        }
        ui.closing_notifier()();
        notify(KeyboardEvent::Enter(KeyboardId(2000)));
        assert_eq!(application.poll_event(), Some(UiEvent::Closing));
        assert_eq!(application.poll_event(), None);
    }

    #[test]
    fn fullscreen_toggles_coalesce_without_using_playback_capacity_or_stream_identity() {
        let (mut application, mut ui) = bridge();
        application.toggle_fullscreen();
        application.toggle_fullscreen();
        assert!(!ui.take_fullscreen_toggle());
        for _ in 0..1001 {
            application.toggle_fullscreen();
        }
        assert!(lock(&application.messages).requests.is_empty());
        // Starting capture must not discard a window request.
        start(&mut application, &mut ui);
        assert!(ui.take_fullscreen_toggle());
        assert!(!ui.take_fullscreen_toggle());
        application.toggle_fullscreen();
        application.stop_playback().unwrap();
        assert!(ui.take_fullscreen_toggle());
    }

    #[test]
    fn fullscreen_requests_wake_ui_and_are_discarded_on_close() {
        let (application, ui) = bridge();
        application.toggle_fullscreen();
        let (wake, awakened) = bounded(1);
        // Includes a request sent before native window setup completed.
        ui.set_wakeup(move || {
            let _ = wake.try_send(());
        });
        awakened.recv_timeout(WAIT).unwrap();
        assert!(ui.take_fullscreen_toggle());
        application.toggle_fullscreen();
        awakened.recv_timeout(WAIT).unwrap();
        ui.closing_notifier()();
        assert!(!ui.take_fullscreen_toggle());
        application.toggle_fullscreen();
        assert!(!ui.take_fullscreen_toggle());
    }
}
