pub mod connection;
pub mod target_hid;
pub mod usb;
pub mod usb_action;

use waykvmviewer::device::Device;
use waykvmviewer::discovery::discover;
use waykvmviewer::hardware::Ch9329HidTransport;
use waykvmviewer::hardware::ch9329_session::Ch9329Session;
pub use waykvmviewer::hardware::ch9329_session::DEFAULT_TRANSACTION_TIMEOUT;
use waykvmviewer::hardware::serial_io::SerialIo;

pub fn init_logging() {
    let _ = env_logger::Builder::from_env(
        env_logger::Env::default().default_filter_or("warn,waykvmviewer=info,ch9329=info"),
    )
    .is_test(true)
    .try_init();
}

pub fn discover_controller() -> Device {
    let mut candidates = discover().expect("Unable to discover the HOST controller");
    candidates.retain(|device| !Ch9329HidTransport::find(std::slice::from_ref(device)).is_empty());
    assert_eq!(
        candidates.len(),
        1,
        "Expected exactly one KVM-Go HOST controller; connect HOST USB and close other clients. Candidates: {candidates:#?}"
    );
    candidates.pop().unwrap()
}

pub fn open_io(device: &Device) -> SerialIo {
    SerialIo::open(device).unwrap_or_else(|error| {
        panic!(
            "Cannot open {}: {error}. Check tty read/write permission and other controller clients",
            device.devnode.display()
        );
    })
}

pub fn open_session(device: &Device) -> Ch9329Session {
    Ch9329Session::new(Box::new(open_io(device)), DEFAULT_TRANSACTION_TIMEOUT)
        .expect("Session construction/synchronization failed")
}
