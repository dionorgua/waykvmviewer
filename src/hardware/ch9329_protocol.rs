//! Pure CH9329 framing, without device I/O or input policy.

use std::{fmt, str::FromStr};

/// Controller family used to select device-specific wire commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerKind {
    KvmGo,
    Ch9329,
}

impl ControllerKind {
    pub const ALL: &[Self] = &[Self::KvmGo, Self::Ch9329];

    pub const fn name(self) -> &'static str {
        match self {
            Self::KvmGo => "kvm-go",
            Self::Ch9329 => "ch9329",
        }
    }

    pub const fn baud_rate(self) -> u32 {
        match self {
            Self::KvmGo => 115_200,
            Self::Ch9329 => 9_600,
        }
    }

    pub fn reboot_command(self) -> Command {
        match self {
            Self::KvmGo => Command::Reboot,
            Self::Ch9329 => Command::Reset,
        }
    }
}

impl fmt::Display for ControllerKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.name())
    }
}

impl FromStr for ControllerKind {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let name = raw.trim();
        Self::ALL
            .iter()
            .copied()
            .find(|kind| kind.name().eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                format!(
                    "Invalid HID protocol {raw:?}: expected {}",
                    Self::ALL
                        .iter()
                        .map(|kind| kind.name())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })
    }
}

/// Meaning of the first GetInfo payload byte for supported controllers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControllerIdentity {
    KvmGo,
    Ch9329 { version: u8 },
}

impl ControllerIdentity {
    pub fn kind(self) -> ControllerKind {
        match self {
            Self::KvmGo => ControllerKind::KvmGo,
            Self::Ch9329 { .. } => ControllerKind::Ch9329,
        }
    }

    /// Recognizes KVM-Go's board selector, WCH's documented V1.0/V1.1
    /// version bytes, and the V1.8 byte observed on the loopback module.
    /// Other board selectors and unverified chip versions remain unsupported.
    pub fn from_info_byte(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::KvmGo),
            0x30 | 0x31 | 0x38 => Some(Self::Ch9329 { version: value }),
            _ => None,
        }
    }
}

/// Commands used by input transactions, synchronization, and explicit device control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Command {
    GetInfo = 0x01,
    Keyboard = 0x02,
    AbsoluteMouse = 0x04,
    RelativeMouse = 0x05,
    GetParameterConfig = 0x08,
    SetParameterConfig = 0x09,
    GetUsbString = 0x0a,
    Reset = 0x0f,
    Reboot = 0x31,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncodeError {
    PayloadTooLarge { length: usize },
}

/// Encodes a request for address zero, including its modulo-256 checksum.
/// Validates the framing length only; command-specific payload validation belongs
/// to report encoding. A frame contains at most 255 payload bytes plus six bytes.
pub fn encode(command: Command, payload: &[u8]) -> Result<Vec<u8>, EncodeError> {
    let length = u8::try_from(payload.len()).map_err(|_| EncodeError::PayloadTooLarge {
        length: payload.len(),
    })?;

    let mut frame = vec![0x57, 0xab, 0x00, command as u8, length];
    frame.extend_from_slice(payload);

    frame.push(checksum(&frame));
    Ok(frame)
}

fn checksum(bytes: &[u8]) -> u8 {
    let mut sum = 0_u8;
    for byte in bytes {
        sum = sum.wrapping_add(*byte);
    }
    sum
}

/// A checksum-validated frame from address zero. The transaction layer must still
/// validate the command, payload length, and status before accepting a reply.
#[derive(Debug, PartialEq, Eq)]
pub struct Reply {
    pub command: u8,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParseError {
    BufferOverflow,
    UnexpectedAddress { address: u8 },
}

/// Incremental framing parser with at most 512 buffered bytes.
/// Call next_reply to drain complete frames between bounded input chunks.
/// Incomplete frames are retained; the transaction owner supplies the timeout.
#[derive(Debug, Default)]
pub struct ReplyParser {
    buffer: Vec<u8>,
}

impl ReplyParser {
    /// Appends an input chunk. Overflow rejects the entire chunk without changing
    /// the buffer; the session owner decides how to handle the protocol failure.
    pub fn append(&mut self, bytes: &[u8]) -> Result<(), ParseError> {
        const MAX_BUFFER: usize = 512;
        if bytes.len() > MAX_BUFFER - self.buffer.len() {
            return Err(ParseError::BufferOverflow);
        }
        self.buffer.extend_from_slice(bytes);
        Ok(())
    }

    /// Returns one complete frame, or None when more bytes are needed.
    /// Junk and checksum-corrupt candidates are skipped one byte at a time to
    /// preserve possible overlapping headers. Wrong-address frames are errors.
    pub fn next_reply(&mut self) -> Result<Option<Reply>, ParseError> {
        let mut offset = 0;
        while offset < self.buffer.len() {
            if self.buffer[offset] != 0x57 {
                offset += 1;
                continue;
            }
            let remaining = &self.buffer[offset..];
            if remaining.len() < 2 {
                break;
            }
            if remaining[1] != 0xab {
                offset += 1;
                continue;
            }
            if remaining.len() < 5 {
                break;
            }
            let size = usize::from(remaining[4]) + 6;
            if remaining.len() < size {
                break;
            }
            if checksum(&remaining[..size - 1]) != remaining[size - 1] {
                offset += 1;
                continue;
            }
            let address = remaining[2];
            if address != 0 {
                self.buffer.drain(..offset + size);
                return Err(ParseError::UnexpectedAddress { address });
            }
            let reply = Reply {
                command: remaining[3],
                payload: remaining[5..size - 1].to_vec(),
            };
            self.buffer.drain(..offset + size);
            return Ok(Some(reply));
        }
        self.buffer.drain(..offset);
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::ControllerIdentity;
    use super::{Command, EncodeError, ParseError, Reply, ReplyParser, encode};

    #[test]
    fn get_info_identity_distinguishes_board_selectors_from_chip_versions() {
        assert_eq!(
            ControllerIdentity::from_info_byte(1),
            Some(ControllerIdentity::KvmGo)
        );
        for version in [0x30, 0x31, 0x38] {
            assert_eq!(
                ControllerIdentity::from_info_byte(version),
                Some(ControllerIdentity::Ch9329 { version })
            );
        }
        for value in 0..=u8::MAX {
            if ![1, 0x30, 0x31, 0x38].contains(&value) {
                assert_eq!(ControllerIdentity::from_info_byte(value), None);
            }
        }
    }

    // Literal reply fixtures, not generated by production encoding/checksum code.
    const KEYBOARD_ACK: &[u8] = &[0x57, 0xab, 0, 0x82, 1, 0, 0x85];
    const INFO_REPLY: &[u8] = &[0x57, 0xab, 0, 0x81, 8, 1, 1, 0, 6, 0, 0, 0, 0, 0x93];

    #[test]
    fn matches_documented_packet_vectors() {
        // Literal fixtures from docs/HID.md, independent of the encoder.
        let cases: &[(Command, &[u8], &[u8])] = &[
            (Command::GetInfo, &[], &[0x57, 0xab, 0x00, 0x01, 0x00, 0x03]),
            (Command::Reboot, &[], &[0x57, 0xab, 0x00, 0x31, 0x00, 0x33]),
            (Command::Reset, &[], &[0x57, 0xab, 0x00, 0x0f, 0x00, 0x11]),
            (
                Command::GetParameterConfig,
                &[],
                &[0x57, 0xab, 0, 8, 0, 0x0a],
            ),
            (
                Command::Keyboard,
                &[0; 8],
                &[0x57, 0xab, 0x00, 0x02, 0x08, 0, 0, 0, 0, 0, 0, 0, 0, 0x0c],
            ),
            (
                Command::Keyboard,
                &[0, 0, 0x04, 0, 0, 0, 0, 0],
                &[
                    0x57, 0xab, 0x00, 0x02, 0x08, 0, 0, 0x04, 0, 0, 0, 0, 0, 0x10,
                ],
            ),
            (
                Command::RelativeMouse,
                &[1, 0, 0, 0, 0],
                &[0x57, 0xab, 0x00, 0x05, 0x05, 1, 0, 0, 0, 0, 0x0d],
            ),
            (
                Command::AbsoluteMouse,
                &[2, 0, 0, 0, 0, 0, 0],
                &[0x57, 0xab, 0x00, 0x04, 0x07, 2, 0, 0, 0, 0, 0, 0, 0x0f],
            ),
        ];

        for &(command, payload, expected) in cases {
            assert_eq!(encode(command, payload).unwrap(), expected, "{command:?}");
        }
    }

    #[test]
    fn checksum_wraps_instead_of_panicking() {
        assert_eq!(
            encode(Command::Keyboard, &[0xff; 8]).unwrap(),
            [
                0x57, 0xab, 0x00, 0x02, 0x08, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x04
            ]
        );
    }

    #[test]
    fn accepts_maximum_framing_payload() {
        let frame = encode(Command::Keyboard, &[0; 255]).unwrap();
        assert_eq!(frame.len(), 261);
        assert_eq!(&frame[..5], &[0x57, 0xab, 0x00, 0x02, 0xff]);
        assert_eq!(&frame[5..260], &[0; 255]);
        assert_eq!(frame[260], 0x03);
    }

    #[test]
    fn rejects_payload_that_cannot_fit_in_length_byte() {
        assert_eq!(
            encode(Command::Keyboard, &[0; 256]),
            Err(EncodeError::PayloadTooLarge { length: 256 })
        );
    }

    #[test]
    fn retains_reply_at_every_fragment_boundary() {
        for packet in [KEYBOARD_ACK, INFO_REPLY] {
            for split in 0..packet.len() {
                let mut parser = ReplyParser::default();
                parser.append(&packet[..split]).unwrap();
                assert_eq!(parser.next_reply().unwrap(), None);
                parser.append(&packet[split..]).unwrap();
                assert_eq!(
                    parser.next_reply().unwrap(),
                    Some(Reply {
                        command: packet[3],
                        payload: packet[5..packet.len() - 1].to_vec(),
                    })
                );
                assert_eq!(parser.next_reply().unwrap(), None);
            }
        }
    }

    #[test]
    fn drains_concatenated_replies_in_order() {
        let mut parser = ReplyParser::default();
        parser.append(KEYBOARD_ACK).unwrap();
        parser.append(INFO_REPLY).unwrap();
        assert_eq!(parser.next_reply().unwrap().unwrap().command, 0x82);
        assert_eq!(parser.next_reply().unwrap().unwrap().command, 0x81);
        assert_eq!(parser.next_reply().unwrap(), None);
    }

    #[test]
    fn skips_junk_and_preserves_header_split_across_chunks() {
        let mut parser = ReplyParser::default();
        parser.append(&[0, 0xab, 0x57, 0x57]).unwrap();
        assert_eq!(parser.next_reply().unwrap(), None);
        parser.append(&KEYBOARD_ACK[1..]).unwrap();
        assert_eq!(parser.next_reply().unwrap().unwrap().command, 0x82);
        assert_eq!(parser.next_reply().unwrap(), None);
    }

    #[test]
    fn skips_corrupt_checksum_or_length_and_finds_following_reply() {
        let cases: &[(&str, &[u8])] = &[
            ("checksum changed", &[0x57, 0xab, 0, 0x82, 1, 0, 0x84]),
            // ACK length changed from one to zero without updating its checksum.
            ("length changed", &[0x57, 0xab, 0, 0x82, 0, 0, 0x85]),
        ];
        for &(description, packet) in cases {
            let mut parser = ReplyParser::default();
            parser.append(packet).unwrap();
            parser.append(KEYBOARD_ACK).unwrap();
            assert_eq!(
                parser.next_reply().unwrap().unwrap().command,
                0x82,
                "{description}"
            );
            assert_eq!(parser.next_reply().unwrap(), None, "{description}");
        }
    }

    #[test]
    fn receives_info_one_byte_at_a_time() {
        let mut parser = ReplyParser::default();
        for byte in &INFO_REPLY[..INFO_REPLY.len() - 1] {
            parser.append(&[*byte]).unwrap();
            assert_eq!(parser.next_reply().unwrap(), None);
        }
        parser.append(&INFO_REPLY[INFO_REPLY.len() - 1..]).unwrap();
        assert_eq!(
            parser.next_reply().unwrap().unwrap().payload,
            [1, 1, 0, 6, 0, 0, 0, 0]
        );
    }

    #[test]
    fn accepts_full_framing_length_without_searching_inside_payload() {
        let mut packet = vec![0x57, 0xab, 0, 0x82, 255];
        packet.extend_from_slice(KEYBOARD_ACK);
        packet.extend_from_slice(&[0; 248]);
        // Header sum is 0x83; embedded ACK bytes sum to 0x0a.
        packet.push(0x8d);
        let mut parser = ReplyParser::default();
        parser.append(&packet[..260]).unwrap();
        assert_eq!(parser.next_reply().unwrap(), None);
        parser.append(&packet[260..]).unwrap();
        let reply = parser.next_reply().unwrap().unwrap();
        assert_eq!(reply.payload, packet[5..260]);
        assert_eq!(parser.next_reply().unwrap(), None);
    }

    #[test]
    fn rejects_wrong_address_and_consumes_that_frame() {
        let mut parser = ReplyParser::default();
        parser.append(&[0x57, 0xab, 1, 0x82, 1, 0, 0x86]).unwrap();
        parser.append(KEYBOARD_ACK).unwrap();
        assert_eq!(
            parser.next_reply(),
            Err(ParseError::UnexpectedAddress { address: 1 })
        );
        assert_eq!(parser.next_reply().unwrap().unwrap().command, 0x82);
    }

    #[test]
    fn preserves_error_reply_for_transaction_validation() {
        let mut parser = ReplyParser::default();
        parser
            .append(&[0x57, 0xab, 0, 0xc2, 1, 0xe3, 0xa8])
            .unwrap();
        assert_eq!(
            parser.next_reply().unwrap(),
            Some(Reply {
                command: 0xc2,
                payload: vec![0xe3]
            })
        );
    }

    #[test]
    fn bounds_buffer_and_rejects_overflow_without_changing_it() {
        let mut parser = ReplyParser::default();
        assert_eq!(parser.append(&[0; 513]), Err(ParseError::BufferOverflow));
        parser.append(KEYBOARD_ACK).unwrap();
        parser.append(&[0; 505]).unwrap();
        assert_eq!(parser.append(&[0]), Err(ParseError::BufferOverflow));
        assert_eq!(parser.next_reply().unwrap().unwrap().command, 0x82);
        assert_eq!(parser.next_reply().unwrap(), None);
        parser.append(KEYBOARD_ACK).unwrap();
        assert_eq!(parser.next_reply().unwrap().unwrap().command, 0x82);
    }
}
