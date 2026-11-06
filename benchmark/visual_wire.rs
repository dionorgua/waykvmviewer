//! Shared bit ordering and checksum for the native visual packet.

pub const PACKET_LEN: usize = 20;
pub const BODY_BITS: usize = (PACKET_LEN - 1) * 8;

/// Rotate bytes 1..20 right in MSB-first bit order; leave the header untouched.
/// Use `BODY_BITS - shift` to undo a right rotation.
pub fn rotate_body(packet: &[u8; PACKET_LEN], shift: usize) -> [u8; PACKET_LEN] {
    let mut rotated = [0; PACKET_LEN];
    rotated[0] = packet[0];
    for bit in 0..BODY_BITS {
        if packet[1 + bit / 8] & (0x80 >> (bit % 8)) != 0 {
            let destination = (bit + shift % BODY_BITS) % BODY_BITS;
            rotated[1 + destination / 8] |= 0x80 >> (destination % 8);
        }
    }
    rotated
}

pub fn crc16_ccitt(bytes: &[u8]) -> u16 {
    let mut crc: u16 = 0xFFFF;
    for &byte in bytes {
        crc ^= u16::from(byte) << 8;
        for _ in 0..8 {
            crc = if crc & 0x8000 != 0 {
                (crc << 1) ^ 0x1021
            } else {
                crc << 1
            };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotations_move_every_body_bit_through_every_cell_and_preserve_header() {
        for source in 0..BODY_BITS {
            let mut packet = [0; PACKET_LEN];
            packet[0] = 37;
            packet[1 + source / 8] = 0x80 >> (source % 8);
            for shift in 0..BODY_BITS {
                let rotated = rotate_body(&packet, shift);
                let destination = (source + shift) % BODY_BITS;
                let mut expected = [0; PACKET_LEN];
                expected[0] = 37;
                expected[1 + destination / 8] = 0x80 >> (destination % 8);
                assert_eq!(rotated, expected);
                assert_eq!(rotate_body(&rotated, BODY_BITS - shift), packet);
            }
        }
    }

    #[test]
    fn crc_matches_standard_ccitt_false_vector() {
        assert_eq!(crc16_ccitt(b"123456789"), 0x29b1);
    }
}
