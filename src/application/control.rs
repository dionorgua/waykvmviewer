//! Owns application control independently of the native event loop.

use super::ui_bridge::ApplicationSide;
use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded};
use std::{
    io,
    thread::{self, JoinHandle},
};

pub(super) struct Worker {
    worker: JoinHandle<()>,
    result: Receiver<io::Result<()>>,
    finished: bool,
}

impl Worker {
    pub(super) fn spawn(
        mut application: ApplicationSide,
        run: impl FnOnce(&mut ApplicationSide) -> io::Result<()> + Send + 'static,
        wake_ui: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let (completed, result) = bounded(1);
        let worker = thread::Builder::new()
            .name("application-control".into())
            .spawn(move || {
                let completion = Completion {
                    completed: Some(completed),
                    wake_ui,
                };
                let result = run(&mut application);
                if let Some(completed) = &completion.completed {
                    let _ = completed.try_send(result);
                }
                // Completion also wakes UI if control unwinds without a result.
            })?;
        Ok(Self {
            worker,
            result,
            finished: false,
        })
    }

    pub(super) fn poll_finished(&mut self) -> io::Result<bool> {
        if self.finished {
            return Ok(true);
        }
        match self.result.try_recv() {
            Ok(result) => {
                self.finished = true;
                result.map(|()| true)
            }
            Err(TryRecvError::Empty) => Ok(false),
            Err(TryRecvError::Disconnected) => {
                self.finished = true;
                Err(io::Error::other("Application control worker panicked"))
            }
        }
    }

    /// The native loop has stopped dispatching; control never needs it to join.
    pub(super) fn join(self) -> io::Result<()> {
        self.worker
            .join()
            .map_err(|_| io::Error::other("Application control worker panicked"))?;
        if !self.finished {
            self.result
                .try_recv()
                .map_err(|_| io::Error::other("Application control worker returned no result"))??;
        }
        Ok(())
    }
}

struct Completion<W: Fn()> {
    completed: Option<Sender<io::Result<()>>>,
    wake_ui: W,
}

impl<W: Fn()> Drop for Completion<W> {
    fn drop(&mut self) {
        // Publish disconnection before waking: even a panic must not leave UI
        // asleep after it checks an empty completion channel.
        drop(self.completed.take());
        (self.wake_ui)();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::ui_bridge::bridge;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(5);

    #[test]
    fn control_runs_off_thread_and_closing_wakes_it_for_shutdown() {
        let (application, ui) = bridge();
        let close = ui.closing_notifier();
        let (entered, running) = bounded(1);
        let (completed, awakened) = bounded(1);
        ui.set_wakeup(move || {
            let _ = completed.try_send(());
        });
        let mut worker = Worker::spawn(
            application,
            move |application| {
                entered
                    .send(thread::current().name().unwrap().to_owned())
                    .unwrap();
                while !application.is_closing() {
                    application.wait(None)?;
                }
                Ok(())
            },
            ui.wakeup(),
        )
        .unwrap();
        assert_eq!(running.recv_timeout(WAIT).unwrap(), "application-control");
        assert!(!worker.poll_finished().unwrap());
        close();
        awakened.recv_timeout(WAIT).unwrap();
        assert!(worker.poll_finished().unwrap());
        assert!(worker.poll_finished().unwrap());
        worker.join().unwrap();
    }

    #[test]
    fn external_notification_wakes_control_and_only_requested_deadlines_expire() {
        let (application, ui) = bridge();
        let wake = application.wakeup();
        let (entered, running) = bounded(1);
        let (completed, awakened) = bounded(1);
        let worker = Worker::spawn(
            application,
            move |application| {
                entered.send(()).unwrap();
                application.wait(None)?;
                // A due recovery deadline is ready without any notification.
                application.wait(Some(Duration::ZERO))?;
                Ok(())
            },
            move || {
                let _ = completed.try_send(());
            },
        )
        .unwrap();
        running.recv_timeout(WAIT).unwrap();
        wake();
        awakened.recv_timeout(WAIT).unwrap();
        worker.join().unwrap();
        drop(ui);
    }

    #[test]
    fn control_errors_wake_ui_and_propagate_once() {
        let (application, ui) = bridge();
        let (completed, awakened) = bounded(1);
        let mut worker = Worker::spawn(
            application,
            |_| {
                Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "unsupported capture",
                ))
            },
            move || {
                let _ = completed.try_send(());
            },
        )
        .unwrap();
        awakened.recv_timeout(WAIT).unwrap();
        let error = worker.poll_finished().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(error.to_string(), "unsupported capture");
        assert!(worker.poll_finished().unwrap());
        worker.join().unwrap();
        drop(ui);
    }

    #[test]
    fn early_ui_exit_joins_control_and_collects_its_unreported_result() {
        let (application, ui) = bridge();
        let close = ui.closing_notifier();
        let worker = Worker::spawn(
            application,
            |application| {
                while !application.is_closing() {
                    application.wait(None)?;
                }
                Err(io::Error::other("shutdown failed"))
            },
            ui.wakeup(),
        )
        .unwrap();
        // UI can fail before registering its native wakeup callback.
        close();
        assert_eq!(worker.join().unwrap_err().to_string(), "shutdown failed");
    }

    #[test]
    fn panic_disconnects_completion_before_waking_ui() {
        let (application, ui) = bridge();
        let (completed, awakened) = bounded(1);
        let mut worker = Worker::spawn(
            application,
            |_| panic!("injected control panic"),
            move || {
                let _ = completed.try_send(());
            },
        )
        .unwrap();
        awakened.recv_timeout(WAIT).unwrap();
        assert_eq!(
            worker.poll_finished().unwrap_err().to_string(),
            "Application control worker panicked"
        );
        assert!(worker.join().is_err());
        drop(ui);
    }
}
