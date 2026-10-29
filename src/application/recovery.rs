//! Shared inventory scans while one or more endpoint owners need a replacement.

use crate::{device::Device, discovery::discover};
use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded};
use std::{
    io,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// One scanner shared by failed roles. Device opening stays with their owners.
pub(super) struct Recovery {
    requests: Sender<()>,
    results: Receiver<io::Result<Vec<Device>>>,
    worker: JoinHandle<()>,
    schedule: Schedule,
    scanning: bool,
}

impl Recovery {
    pub(super) fn spawn(wakeup: impl Fn() + Send + 'static) -> io::Result<Self> {
        Self::spawn_with(discover, wakeup)
    }

    fn spawn_with(
        mut scan: impl FnMut() -> io::Result<Vec<Device>> + Send + 'static,
        wakeup: impl Fn() + Send + 'static,
    ) -> io::Result<Self> {
        let (requests, pending) = bounded(1);
        let (completed, results) = bounded(1);
        let worker = thread::Builder::new()
            .name("recovery-discovery".into())
            .spawn(move || {
                while pending.recv().is_ok() {
                    // There is at most one outstanding scan, including its result.
                    if completed.try_send(scan()).is_err() {
                        break;
                    }
                    wakeup();
                }
            })?;
        Ok(Self {
            requests,
            results,
            worker,
            schedule: Schedule::default(),
            scanning: false,
        })
    }

    pub(super) fn take_inventory(&mut self, now: Instant) -> io::Result<Option<Vec<Device>>> {
        match self.results.try_recv() {
            Ok(result) => {
                self.scanning = false;
                self.schedule.completed(now);
                match result {
                    Ok(devices) => Ok(Some(devices)),
                    Err(error) => {
                        log::warn!("Recovery discovery failed: {error}");
                        Ok(None)
                    }
                }
            }
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => {
                Err(io::Error::other("Recovery discovery worker stopped"))
            }
        }
    }

    /// Returns only the next recovery deadline; healthy operation has no timer.
    pub(super) fn update(&mut self, now: Instant, needed: bool) -> io::Result<Option<Duration>> {
        if !needed {
            return Ok(None);
        }
        if self.scanning {
            return Ok(None);
        }
        if let Some(wait) = self.schedule.wait(now) {
            return Ok(Some(wait));
        }
        self.requests
            .try_send(())
            .map_err(|error| io::Error::other(format!("Cannot request recovery scan: {error}")))?;
        self.scanning = true;
        Ok(None)
    }

    pub(super) fn recovered(&mut self) {
        self.schedule = Schedule::default();
    }

    /// Join after the window loop exits, never during Wayland dispatch.
    pub(super) fn shutdown(self) {
        drop(self.requests);
        drop(self.results);
        if self.worker.join().is_err() {
            log::error!("Recovery discovery worker panicked");
        }
    }
}

#[derive(Default)]
struct Schedule {
    next: Option<Instant>,
}

impl Schedule {
    fn completed(&mut self, now: Instant) {
        self.next = Some(now + RETRY_INTERVAL);
    }

    fn wait(&self, now: Instant) -> Option<Duration> {
        self.next
            .and_then(|next| next.checked_duration_since(now))
            .filter(|wait| !wait.is_zero())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WAIT: Duration = Duration::from_secs(5);

    #[test]
    fn first_scan_is_immediate_then_retries_wait_one_second() {
        let now = Instant::now();
        let mut schedule = Schedule::default();
        assert_eq!(schedule.wait(now), None);
        for _ in 0..5 {
            schedule.completed(now);
            assert_eq!(schedule.wait(now), Some(Duration::from_secs(1)));
            assert_eq!(schedule.wait(now + Duration::from_secs(1)), None);
        }
        schedule = Schedule::default();
        assert_eq!(schedule.wait(now), None);
        schedule.completed(now);
        assert_eq!(schedule.wait(now), Some(RETRY_INTERVAL));
    }

    #[test]
    fn scans_coalesce_off_thread_and_stop_when_no_role_needs_recovery() {
        let (entered, calls) = bounded(1);
        let (release, gate) = bounded(1);
        let (wake, awakened) = bounded(1);
        let mut recovery = Recovery::spawn_with(
            move || {
                entered
                    .send(thread::current().name().unwrap().to_owned())
                    .unwrap();
                gate.recv_timeout(WAIT).unwrap();
                Ok(Vec::new())
            },
            move || wake.try_send(()).unwrap(),
        )
        .unwrap();
        let now = Instant::now();
        assert_eq!(recovery.update(now, false).unwrap(), None);
        assert!(calls.is_empty());
        assert_eq!(recovery.update(now, true).unwrap(), None);
        assert_eq!(calls.recv_timeout(WAIT).unwrap(), "recovery-discovery");
        for _ in 0..10 {
            assert_eq!(recovery.update(now, true).unwrap(), None);
        }
        assert!(recovery.requests.is_empty());
        release.send(()).unwrap();
        awakened.recv_timeout(WAIT).unwrap();
        assert_eq!(recovery.take_inventory(now).unwrap(), Some(Vec::new()));
        assert_eq!(recovery.update(now, true).unwrap(), Some(RETRY_INTERVAL));
        assert_eq!(recovery.update(now, false).unwrap(), None);
        assert_eq!(recovery.update(now + RETRY_INTERVAL, false).unwrap(), None);
        assert!(calls.is_empty());
        // An opening attempt is not recovery: preserve the retry deadline if it fails.
        assert_eq!(recovery.update(now, true).unwrap(), Some(RETRY_INTERVAL));
        recovery.recovered();
        assert_eq!(recovery.schedule.wait(now), None);
        recovery.shutdown();
    }

    #[test]
    fn failed_scan_still_schedules_a_retry_and_does_not_publish_an_empty_inventory() {
        let (wake, awakened) = bounded(1);
        let mut recovery = Recovery::spawn_with(
            || Err(io::Error::other("scan failed")),
            move || wake.try_send(()).unwrap(),
        )
        .unwrap();
        let now = Instant::now();
        recovery.update(now, true).unwrap();
        awakened.recv_timeout(WAIT).unwrap();
        assert_eq!(recovery.take_inventory(now).unwrap(), None);
        assert_eq!(recovery.update(now, true).unwrap(), Some(RETRY_INTERVAL));
        recovery.shutdown();
    }
}
