//! One text worker. Buffers move worker -> UI -> released -> worker without a
//! pixel copy. Each panel has two buffers and one replaceable pending request.

use super::{
    buffers::SurfaceBuffer,
    panel::{PanelLayout, Placement},
    text::{PADDING, TextContent, TextRenderer},
};
use crossbeam_channel::{Sender, bounded};
use smithay_client_toolkit::{reexports::calloop::ping::Ping, shm::Shm};
use std::{
    io,
    sync::{Arc, Mutex, MutexGuard},
    thread::{self, JoinHandle},
};
use wayland_client::protocol::wl_shm;

const PANEL_COUNT: usize = 3;
const BUFFERS_PER_PANEL: usize = 2;

#[derive(Clone, Copy)]
pub(super) enum Panel {
    VideoProblem,
    Osd,
    Menu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Key {
    pub(super) window: (u32, u32),
    pub(super) scale: i32,
    pub(super) visibility: u64,
}

pub(super) struct Request {
    pub(super) key: Key,
    pub(super) content: TextContent,
    pub(super) placement: Placement,
}

pub(super) struct Finished<B = SurfaceBuffer> {
    pub(super) key: Key,
    pub(super) layout: PanelLayout,
    pub(super) buffer: B,
}

struct Slot<B> {
    desired: Option<Key>,
    pending: Option<Request>,
    ready: Option<Finished<B>>,
    available: Vec<B>,
    allocated: usize,
}

impl<B> Default for Slot<B> {
    fn default() -> Self {
        Self {
            desired: None,
            pending: None,
            ready: None,
            available: Vec::with_capacity(BUFFERS_PER_PANEL),
            allocated: 0,
        }
    }
}

struct Mailbox<B> {
    panels: [Slot<B>; PANEL_COUNT],
    next: usize,
    stopping: bool,
    error: Option<io::Error>,
}

impl<B> Default for Mailbox<B> {
    fn default() -> Self {
        Self {
            panels: std::array::from_fn(|_| Slot::default()),
            next: 0,
            stopping: false,
            error: None,
        }
    }
}

struct Task<B> {
    panel: usize,
    request: Request,
    buffer: Option<B>,
}

impl<B> Mailbox<B> {
    fn request(&mut self, panel: usize, request: Option<Request>) {
        let slot = &mut self.panels[panel];
        slot.desired = request.as_ref().map(|request| request.key);
        slot.pending = request;
        if slot
            .ready
            .as_ref()
            .is_some_and(|ready| Some(ready.key) != slot.desired)
        {
            slot.available
                .push(slot.ready.take().expect("Checked ready buffer").buffer);
        }
    }

    fn task(&mut self) -> Option<Task<B>> {
        if self.stopping {
            return None;
        }
        for offset in 0..PANEL_COUNT {
            let panel = (self.next + offset) % PANEL_COUNT;
            let slot = &mut self.panels[panel];
            if slot.pending.is_none()
                || (slot.available.is_empty() && slot.allocated == BUFFERS_PER_PANEL)
            {
                continue;
            }
            let buffer = slot.available.pop();
            if buffer.is_none() {
                slot.allocated += 1;
            }
            let request = slot.pending.take().expect("Checked pending request");
            self.next = (panel + 1) % PANEL_COUNT;
            return Some(Task {
                panel,
                request,
                buffer,
            });
        }
        None
    }

    fn finish(&mut self, panel: usize, ready: Finished<B>) -> bool {
        let slot = &mut self.panels[panel];
        if self.stopping || slot.desired != Some(ready.key) {
            slot.available.push(ready.buffer);
            return false;
        }
        // A newer text request must not discard this result: continuously
        // changing coordinates would otherwise starve visible output.
        if let Some(previous) = slot.ready.replace(ready) {
            slot.available.push(previous.buffer);
        }
        true
    }
}

type Shared = Arc<Mutex<Mailbox<SurfaceBuffer>>>;

fn lock(shared: &Shared) -> MutexGuard<'_, Mailbox<SurfaceBuffer>> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) struct Worker {
    shared: Shared,
    wake: Sender<()>,
    worker: Option<JoinHandle<()>>,
}

impl Worker {
    pub(super) fn spawn(shm: Shm, wake_ui: Ping) -> io::Result<Self> {
        let shared = Arc::new(Mutex::new(Mailbox::default()));
        let (wake, awake) = bounded(1);
        let worker_shared = Arc::clone(&shared);
        let worker = thread::Builder::new()
            .name("ui-render".into())
            .spawn(move || {
                let mut completion = Completion {
                    shared: Arc::clone(&worker_shared),
                    wake_ui,
                    expected: false,
                };
                let result = (|| {
                    let mut renderer = TextRenderer::new()?;
                    loop {
                        let task = {
                            let mut state = lock(&worker_shared);
                            if state.stopping {
                                return Ok::<(), io::Error>(());
                            }
                            state.task()
                        };
                        if let Some(task) = task {
                            let panel = task.panel;
                            let rendered = paint(task, &shm, &mut renderer)?;
                            if lock(&worker_shared).finish(panel, rendered) {
                                completion.wake_ui.ping();
                            }
                        } else if awake.recv().is_err() {
                            return Ok(());
                        }
                    }
                })();
                if let Err(error) = result {
                    lock(&worker_shared).error = Some(error);
                }
                completion.expected = true;
            })?;
        Ok(Self {
            shared,
            wake,
            worker: Some(worker),
        })
    }

    pub(super) fn request(&self, panel: Panel, request: Option<Request>) {
        lock(&self.shared).request(panel as usize, request);
        let _ = self.wake.try_send(());
    }

    pub(super) fn take_ready(&self, panel: Panel) -> Option<Finished> {
        lock(&self.shared).panels[panel as usize].ready.take()
    }

    pub(super) fn recycle(&self, panel: Panel, buffer: SurfaceBuffer) {
        lock(&self.shared).panels[panel as usize]
            .available
            .push(buffer);
        let _ = self.wake.try_send(());
    }

    pub(super) fn check(&self) -> io::Result<()> {
        lock(&self.shared).error.take().map_or(Ok(()), Err)
    }

    pub(super) fn request_shutdown(&self) {
        lock(&self.shared).stopping = true;
        let _ = self.wake.try_send(());
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.request_shutdown();
        // No worker operation waits on Wayland dispatch or compositor release.
        // Join only during teardown, after the native loop has stopped.
        if let Some(worker) = self.worker.take()
            && worker.join().is_err()
        {
            log::error!("UI rendering worker panicked");
        }
    }
}

struct Completion {
    shared: Shared,
    wake_ui: Ping,
    expected: bool,
}

impl Drop for Completion {
    fn drop(&mut self) {
        if !self.expected {
            lock(&self.shared).error = Some(io::Error::other("UI rendering worker panicked"));
        }
        self.wake_ui.ping();
    }
}

fn paint(
    task: Task<SurfaceBuffer>,
    shm: &Shm,
    renderer: &mut TextRenderer,
) -> io::Result<Finished> {
    let Request {
        key,
        content,
        placement,
    } = task.request;
    let mut block = renderer.block(content.lines, content.alignment);
    if content.double_size {
        block = block.double_size();
    }
    let width = renderer
        .width(&mut block, key.scale)
        .saturating_add(2 * PADDING);
    let layout = PanelLayout::new(key.window, (width, block.height()), placement);
    let mut buffer = match task.buffer {
        Some(buffer) if buffer.matches(layout.size, key.scale)? => buffer,
        previous => {
            drop(previous); // Only released buffers reach this worker.
            SurfaceBuffer::new(shm, layout.size, key.scale, wl_shm::Format::Argb8888)?
        }
    };
    buffer.paint(|pixels, size| renderer.paint(&mut block, pixels, size, key.scale))?;
    Ok(Finished {
        key,
        layout,
        buffer,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::text::{Span, TextAlignment};

    const OSD: usize = Panel::Osd as usize;
    const MENU: usize = Panel::Menu as usize;

    fn key() -> Key {
        Key {
            window: (960, 540),
            scale: 1,
            visibility: 1,
        }
    }

    fn request(key: Key, text: &str) -> Request {
        Request {
            key,
            content: TextContent::new([vec![Span::text(text)]], TextAlignment::Left),
            placement: Placement::Bottom,
        }
    }

    fn finished(key: Key, buffer: u32) -> Finished<u32> {
        Finished {
            key,
            layout: PanelLayout::new(key.window, (100, 40), Placement::Bottom),
            buffer,
        }
    }

    #[test]
    fn each_panel_keeps_only_latest_pending_text_and_scheduler_is_fair() {
        let mut mailbox = Mailbox::<u32>::default();
        for _ in 0..1000 {
            mailbox.request(OSD, Some(request(key(), "old coordinates")));
        }
        mailbox.request(OSD, Some(request(key(), "latest coordinates")));
        mailbox.request(MENU, Some(request(key(), "menu")));
        let first = mailbox.task().unwrap();
        assert_eq!(first.panel, OSD);
        assert!(first.request.content == request(key(), "latest coordinates").content);
        mailbox.request(OSD, Some(request(key(), "coordinates keep changing")));
        assert_eq!(mailbox.task().unwrap().panel, MENU);
        assert_eq!(mailbox.task().unwrap().panel, OSD);
        assert!(mailbox.task().is_none());
    }

    #[test]
    fn completed_text_is_presentable_even_with_a_newer_request_pending() {
        let mut mailbox = Mailbox::<u32>::default();
        mailbox.request(OSD, Some(request(key(), "first")));
        let task = mailbox.task().unwrap();
        mailbox.request(OSD, Some(request(key(), "second")));
        assert!(mailbox.finish(OSD, finished(task.request.key, 10)));
        assert_eq!(mailbox.panels[OSD].ready.take().unwrap().buffer, 10);
        assert!(mailbox.task().is_some());
    }

    #[test]
    fn busy_buffers_bound_allocations_and_only_released_ownership_unblocks_work() {
        let mut mailbox = Mailbox::<u32>::default();
        for buffer in 0..BUFFERS_PER_PANEL as u32 {
            mailbox.request(OSD, Some(request(key(), "coordinates")));
            assert!(mailbox.task().unwrap().buffer.is_none());
            assert!(mailbox.finish(OSD, finished(key(), buffer)));
            // UI takes ownership and attaches it. Until release it is absent
            // from available, so the worker cannot write it or allocate a third.
            assert_eq!(mailbox.panels[OSD].ready.take().unwrap().buffer, buffer);
        }
        mailbox.request(OSD, Some(request(key(), "latest")));
        assert!(mailbox.task().is_none());
        assert_eq!(mailbox.panels[OSD].allocated, BUFFERS_PER_PANEL);
        mailbox.panels[OSD].available.push(0); // UI observes compositor release.
        let task = mailbox.task().unwrap();
        assert_eq!(task.buffer, Some(0));
        assert_eq!(mailbox.panels[OSD].allocated, BUFFERS_PER_PANEL);
        assert!(mailbox.task().is_none());
    }

    #[test]
    fn hide_resize_scale_and_show_again_retire_inflight_results() {
        for replacement in [
            None,
            Some(Key {
                window: (1920, 1080),
                ..key()
            }),
            Some(Key { scale: 2, ..key() }),
            Some(Key {
                visibility: 3,
                ..key()
            }),
        ] {
            let mut mailbox = Mailbox::<u32>::default();
            mailbox.request(OSD, Some(request(key(), "old")));
            let task = mailbox.task().unwrap();
            mailbox.request(OSD, replacement.map(|key| request(key, "new")));
            assert!(!mailbox.finish(OSD, finished(task.request.key, 7)));
            assert!(mailbox.panels[OSD].ready.is_none());
            assert_eq!(mailbox.panels[OSD].available, vec![7]);
            if replacement.is_some() {
                let task = mailbox.task().unwrap();
                assert_eq!(Some(task.request.key), replacement);
                assert_eq!(task.buffer, Some(7));
            } else {
                assert!(mailbox.task().is_none());
            }
        }
    }

    #[test]
    fn replacing_unconsumed_frames_recycles_buffers_and_hiding_clears_ready_frame() {
        let mut mailbox = Mailbox::<u32>::default();
        mailbox.request(OSD, Some(request(key(), "first")));
        mailbox.task().unwrap();
        mailbox.finish(OSD, finished(key(), 1));
        mailbox.request(OSD, Some(request(key(), "second")));
        mailbox.task().unwrap();
        mailbox.finish(OSD, finished(key(), 2));
        assert_eq!(mailbox.panels[OSD].available, vec![1]);
        assert_eq!(mailbox.panels[OSD].ready.as_ref().unwrap().buffer, 2);
        mailbox.request(OSD, None);
        assert!(mailbox.panels[OSD].ready.is_none());
        assert_eq!(mailbox.panels[OSD].available, vec![1, 2]);
        assert!(mailbox.task().is_none());
    }

    #[test]
    fn shutdown_never_waits_for_compositor_release_or_more_requests() {
        let mut mailbox = Mailbox::<u32>::default();
        mailbox.request(OSD, Some(request(key(), "first")));
        mailbox.task().unwrap();
        mailbox.request(OSD, Some(request(key(), "second")));
        mailbox.stopping = true;
        assert!(mailbox.task().is_none());
        assert!(!mailbox.finish(OSD, finished(key(), 3)));
        assert!(mailbox.panels[OSD].ready.is_none());
        assert_eq!(mailbox.panels[OSD].available, vec![3]);
    }
}
