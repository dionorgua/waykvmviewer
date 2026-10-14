use super::hid_connection::HidConnection;
use super::hid_transport::HidTransport;

/// One owned HID backend exposing both report sending and connection management.
pub trait HidDevice: HidTransport + HidConnection {}
