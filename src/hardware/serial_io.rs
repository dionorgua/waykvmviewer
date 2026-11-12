//! Linux serial byte I/O shared by device protocols.

use super::serial_byte_io::SerialByteIo;
use crate::device::{Device, Subsystem};
use serialport::{ClearBuffer, DataBits, FlowControl, Parity, SerialPort, StopBits, TTYPort};
use std::io::{self, Read, Write};
use std::time::Instant;

/// Owns one serial port. Dropping it releases the port automatically.
/// Opening configures byte I/O only; it does not drain or synchronize firmware.
pub struct SerialIo {
    port: TTYPort,
    close_behavior: CloseBehavior,
}

enum CloseBehavior {
    Drain,
    DiscardOutput,
}

impl SerialIo {
    /// Opens the supplied tty exclusively as raw 115200 baud, 8N1, no flow control.
    /// Discovery and selection remain the caller's responsibility. No intentional
    /// DTR/RTS changes, command writes, or buffer flushing are performed here.
    pub fn open(device: &Device) -> io::Result<Self> {
        Self::open_at_baud(device, 115_200)
    }

    /// Opens raw 8N1 with no flow control at the backend's requested baud rate.
    /// Like open(), this performs no protocol initialization or flushing.
    pub fn open_at_baud(device: &Device, baud: u32) -> io::Result<Self> {
        if baud == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Zero serial baud rate",
            ));
        }
        if device.subsystem != Subsystem::Tty {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Serial I/O requires a tty endpoint",
            ));
        }
        let path = device.devnode.to_str().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "Serial device path must be valid UTF-8",
            )
        })?;
        log::info!("Opening serial port {path} at {baud} baud");
        let port = serialport::new(path, baud)
            .data_bits(DataBits::Eight)
            .parity(Parity::None)
            .stop_bits(StopBits::One)
            .flow_control(FlowControl::None)
            .preserve_dtr_on_open()
            .exclusive(true)
            .open_native()
            .map_err(|error| {
                let error = io::Error::from(error);
                io::Error::new(
                    error.kind(),
                    format!("Open/configure {}: {error}", device.devnode.display()),
                )
            })?;
        log::trace!("Opened serial port {path}");
        Ok(Self {
            port,
            close_behavior: CloseBehavior::Drain,
        })
    }

    /// Cancels queued output before dropping the port instead of waiting for
    /// its delivery. Use only when abandoning those bytes is safe for the protocol.
    pub fn with_output_discard_on_close(mut self) -> Self {
        self.close_behavior = CloseBehavior::DiscardOutput;
        self
    }

    fn transfer(
        &mut self,
        deadline: Instant,
        mut operation: impl FnMut(&mut TTYPort) -> io::Result<usize>,
    ) -> io::Result<usize> {
        let port = &mut self.port;
        loop {
            let remaining = deadline
                .checked_duration_since(Instant::now())
                .filter(|remaining| !remaining.is_zero())
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::TimedOut, "Serial transfer deadline expired")
                })?;
            port.set_timeout(remaining).map_err(io::Error::from)?;
            match operation(port) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                    ) =>
                {
                    continue;
                }
                Ok(_) if Instant::now() >= deadline => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "Serial transfer completed after deadline",
                    ));
                }
                result => return result,
            }
        }
    }
}

impl Drop for SerialIo {
    fn drop(&mut self) {
        let name = self.port.name();
        let name = name.as_deref().unwrap_or("<unknown>");
        if matches!(self.close_behavior, CloseBehavior::DiscardOutput) {
            // Linux tty close can wait for pending USB writes after our read
            // deadline expires. TCOFLUSH cancels those writes in cdc_acm so
            // teardown need not wait for their delivery to a stalled device.
            log::debug!("Discarding pending serial output before closing {name}");
            if let Err(error) = self.port.clear(ClearBuffer::Output) {
                log::warn!("Cannot discard pending serial output on {name}: {error}");
            }
        }
        log::info!("Closing serial port {name}");
        // The owned TTYPort closes automatically after this method returns.
    }
}

impl SerialByteIo for SerialIo {
    fn write(&mut self, bytes: &[u8], deadline: Instant) -> io::Result<usize> {
        self.transfer(deadline, |port| {
            let count = port.write(bytes)?;
            log::trace!("TX ({count} bytes): {:02x?}", &bytes[..count]);
            Ok(count)
        })
    }

    fn read(&mut self, bytes: &mut [u8], deadline: Instant) -> io::Result<usize> {
        self.transfer(deadline, |port| {
            let count = port.read(bytes)?;
            log::trace!("RX ({count} bytes): {:02x?}", &bytes[..count]);
            Ok(count)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::UsbId;
    use std::time::Duration;

    #[test]
    fn hid_serial_rate_is_selected_from_host_usb_identity() {
        use crate::hardware::Ch9329HidTransport;

        let (_peer, slave) = TTYPort::pair().unwrap();
        let mut device = Device {
            subsystem: Subsystem::Tty,
            devnode: slave.name().unwrap().into(),
            usb_syspath: "/sys/devices/test-usb".into(),
            usb_link_speed_kbps: None,
            name: None,
            usb_id: UsbId {
                vendor_id: 0x1a86,
                product_id: 0xfe0c,
            },
        };
        drop(slave);
        for (product_id, baud) in [(0xfe0c, 115_200), (0x55d3, 9_600), (0x7523, 9_600)] {
            device.usb_id.product_id = product_id;
            let adapter = Ch9329HidTransport::open_serial(&device).unwrap();
            assert_eq!(adapter.port.baud_rate().unwrap(), baud);
            assert_eq!(adapter.port.data_bits().unwrap(), DataBits::Eight);
            assert_eq!(adapter.port.parity().unwrap(), Parity::None);
            assert_eq!(adapter.port.stop_bits().unwrap(), StopBits::One);
            assert_eq!(adapter.port.flow_control().unwrap(), FlowControl::None);
            assert!(adapter.port.exclusive());
        }
        for (vendor_id, product_id) in [(0x1234, 0x55d3), (0x1234, 0x7523), (0x1a86, 0xe129)] {
            device.usb_id = UsbId {
                vendor_id,
                product_id,
            };
            assert!(matches!(
                Ch9329HidTransport::open_serial(&device),
                Err(error) if error.kind() == io::ErrorKind::InvalidInput
            ));
        }
    }

    #[test]
    fn serial_adapter_preserves_binary_bytes_and_obeys_lifetime_and_deadlines() {
        let (mut peer, slave) = TTYPort::pair().unwrap();
        let device = Device {
            subsystem: Subsystem::Tty,
            devnode: slave.name().unwrap().into(),
            usb_syspath: "/sys/devices/test-usb".into(),
            usb_link_speed_kbps: None,
            name: None,
            usb_id: UsbId {
                vendor_id: 0,
                product_id: 0,
            },
        };
        drop(slave);
        let mut adapter = SerialIo::open(&device).unwrap();
        let port = &adapter.port;
        assert_eq!(port.baud_rate().unwrap(), 115_200);
        assert_eq!(port.data_bits().unwrap(), DataBits::Eight);
        assert_eq!(port.parity().unwrap(), Parity::None);
        assert_eq!(port.stop_bits().unwrap(), StopBits::One);
        assert_eq!(port.flow_control().unwrap(), FlowControl::None);
        assert!(port.exclusive());
        peer.set_timeout(Duration::from_secs(3)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let packet = [0, 0x11, 0x13, 0x57, 0xab, 0xff, b'\r', b'\n'];
        assert_eq!(adapter.write(&packet, deadline).unwrap(), packet.len());
        let mut received = [0; 8];
        peer.read_exact(&mut received).unwrap();
        assert_eq!(received, packet);
        peer.write_all(&packet).unwrap();
        let mut offset = 0;
        while offset < received.len() {
            let count = adapter.read(&mut received[offset..], deadline).unwrap();
            assert!(count > 0);
            offset += count;
        }
        assert_eq!(received, packet);
        assert_eq!(
            adapter
                .read(&mut received, Instant::now())
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(
            adapter.write(&packet, Instant::now()).unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        // Automatic cleanup releases exclusive access, allowing a new owner.
        drop(adapter);
        let adapter = SerialIo::open(&device).unwrap();
        drop(adapter);
        let adapter = SerialIo::open_at_baud(&device, 9600).unwrap();
        assert_eq!(adapter.port.baud_rate().unwrap(), 9600);
        assert_eq!(adapter.port.data_bits().unwrap(), DataBits::Eight);
        assert_eq!(adapter.port.parity().unwrap(), Parity::None);
        assert_eq!(adapter.port.stop_bits().unwrap(), StopBits::One);
        assert_eq!(adapter.port.flow_control().unwrap(), FlowControl::None);
    }
}
