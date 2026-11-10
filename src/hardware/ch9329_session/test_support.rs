//! Scripted byte I/O shared by transaction and synchronization unit tests.

use super::*;
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

pub(in crate::hardware) const INFO: &[u8] = &[0x57, 0xab, 0, 0x81, 8, 1, 1, 0, 6, 0, 0, 0, 0, 0x93];
pub(in crate::hardware) const ACK: &[u8] = &[0x57, 0xab, 0, 0x82, 1, 0, 0x85];

pub(in crate::hardware) enum Step {
    Write(Vec<u8>, io::Result<usize>),
    Read(io::Result<Vec<u8>>),
}

#[derive(Default)]
pub(in crate::hardware) struct Trace {
    pub(in crate::hardware) steps: VecDeque<Step>,
    pub(in crate::hardware) deadlines: Vec<Instant>,
    pub(in crate::hardware) closes: usize,
}

pub(in crate::hardware) struct FakeIo(pub(in crate::hardware) Arc<Mutex<Trace>>);

impl FakeIo {
    fn copy_input(bytes: &mut [u8], result: io::Result<Vec<u8>>) -> io::Result<usize> {
        let input = result?;
        bytes[..input.len()].copy_from_slice(&input);
        Ok(input.len())
    }
}

impl Ch9329Io for FakeIo {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<usize> {
        let mut trace = self.0.lock().unwrap();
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
        let mut trace = self.0.lock().unwrap();
        trace.deadlines.push(deadline);
        match trace.steps.pop_front().expect("Unexpected read") {
            Step::Read(result) => Self::copy_input(bytes, result),
            Step::Write(_, _) => panic!("Expected write, received read"),
        }
    }
}

impl Drop for FakeIo {
    fn drop(&mut self) {
        self.0.lock().unwrap().closes += 1;
    }
}

pub(in crate::hardware) fn session(steps: Vec<Step>) -> (Ch9329Session, Arc<Mutex<Trace>>) {
    let (io, trace) = scripted_io(steps);
    let session = Ch9329Session::from_open_io(io, Duration::from_secs(60)).unwrap();
    (session, trace)
}

pub(in crate::hardware) fn scripted_io(
    steps: Vec<Step>,
) -> (Box<dyn Ch9329Io + Send>, Arc<Mutex<Trace>>) {
    let trace = Arc::new(Mutex::new(Trace {
        steps: steps.into(),
        ..Trace::default()
    }));
    (Box::new(FakeIo(Arc::clone(&trace))), trace)
}

pub(in crate::hardware) fn write(packet: &[u8]) -> Step {
    Step::Write(packet.to_vec(), Ok(packet.len()))
}

pub(in crate::hardware) fn read(packet: &[u8]) -> Step {
    Step::Read(Ok(packet.to_vec()))
}

/// Independent framing fixture for configuration payloads; does not use the encoder.
pub(in crate::hardware) fn config_packet(command: u8, payload: &[u8]) -> Vec<u8> {
    let mut bytes = vec![0x57, 0xab, 0, command, u8::try_from(payload.len()).unwrap()];
    bytes.extend_from_slice(payload);
    bytes.push(bytes.iter().fold(0_u8, |sum, byte| sum.wrapping_add(*byte)));
    bytes
}

pub(in crate::hardware) fn parameter_config(mode: u8, serial_mode: u8) -> [u8; 50] {
    let mut config = [0; 50];
    config[0] = mode;
    config[1] = serial_mode;
    config[3..7].copy_from_slice(&115_200_u32.to_be_bytes());
    config[7..11].copy_from_slice(&[8, 0, 0, 3]);
    config[11..15].copy_from_slice(&[0x86, 0x1a, 0x29, 0xe1]);
    config[49] = 0xaa;
    config
}

pub(in crate::hardware) fn keyboard_request() -> Vec<u8> {
    vec![0x57, 0xab, 0, 2, 8, 0, 0, 0, 0, 0, 0, 0, 0, 0x0c]
}

pub(in crate::hardware) fn assert_disposed_by_owner(
    session: Ch9329Session,
    trace: &Arc<Mutex<Trace>>,
) {
    assert_eq!(trace.lock().unwrap().closes, 0);
    drop(session);
    assert_eq!(trace.lock().unwrap().closes, 1);
}
