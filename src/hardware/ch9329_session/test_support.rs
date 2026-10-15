//! Scripted byte I/O shared by transaction and synchronization unit tests.

use super::*;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

pub(super) const INFO: &[u8] = &[0x57, 0xab, 0, 0x81, 8, 1, 1, 0, 6, 0, 0, 0, 0, 0x93];
pub(super) const ACK: &[u8] = &[0x57, 0xab, 0, 0x82, 1, 0, 0x85];

pub(super) enum Step {
    Write(Vec<u8>, io::Result<usize>),
    Read(io::Result<Vec<u8>>),
}

#[derive(Default)]
pub(super) struct Trace {
    pub(super) steps: VecDeque<Step>,
    pub(super) deadlines: Vec<Instant>,
    pub(super) closes: usize,
}

pub(super) struct FakeIo(pub(super) Rc<RefCell<Trace>>);

impl FakeIo {
    fn copy_input(bytes: &mut [u8], result: io::Result<Vec<u8>>) -> io::Result<usize> {
        let input = result?;
        bytes[..input.len()].copy_from_slice(&input);
        Ok(input.len())
    }
}

impl Ch9329Io for FakeIo {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<usize> {
        let mut trace = self.0.borrow_mut();
        trace.deadlines.push(deadline);
        match trace.steps.pop_front().expect("Unexpected write") {
            Step::Write(expected, result) => {
                assert_eq!(bytes, expected);
                result
            }
            Step::Read(_) => panic!("Expected read, received write"),
        }
    }

    fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> io::Result<usize> {
        let mut trace = self.0.borrow_mut();
        trace.deadlines.push(deadline);
        match trace.steps.pop_front().expect("Unexpected read") {
            Step::Read(result) => Self::copy_input(bytes, result),
            Step::Write(_, _) => panic!("Expected write, received read"),
        }
    }
}

impl Drop for FakeIo {
    fn drop(&mut self) {
        self.0.borrow_mut().closes += 1;
    }
}

pub(super) fn session(steps: Vec<Step>) -> (Ch9329Session, Rc<RefCell<Trace>>) {
    let trace = Rc::new(RefCell::new(Trace {
        steps: steps.into(),
        ..Trace::default()
    }));
    let session =
        Ch9329Session::from_open_io(Box::new(FakeIo(Rc::clone(&trace))), Duration::from_secs(60))
            .unwrap();
    (session, trace)
}

pub(super) fn write(packet: &[u8]) -> Step {
    Step::Write(packet.to_vec(), Ok(packet.len()))
}

pub(super) fn read(packet: &[u8]) -> Step {
    Step::Read(Ok(packet.to_vec()))
}

pub(super) fn keyboard_request() -> Vec<u8> {
    vec![0x57, 0xab, 0, 2, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0x0c]
}

pub(super) fn assert_disposed_by_owner(session: Ch9329Session, trace: &Rc<RefCell<Trace>>) {
    assert_eq!(trace.borrow().closes, 0);
    drop(session);
    assert_eq!(trace.borrow().closes, 1);
}
