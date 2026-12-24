//! Structural validation for complete MJPEG capture buffers.
//!
//! MS2130S 4K MJPEG output can omit byte stuffing or restart markers. Decoders
//! may accept the malformed frame and show partial or horizontally shifted
//! picture data, so reject it before decoding.

const SOI: u8 = 0xD8;
const EOI: u8 = 0xD9;
const SOS: u8 = 0xDA;
const DRI: u8 = 0xDD;
const TEM: u8 = 0x01;
const RST0: u8 = 0xD0;
const RST7: u8 = 0xD7;

struct Frame {
    width: u32,
    height: u32,
    max_h: u32,
    max_v: u32,
}

impl Frame {
    fn mcus(&self) -> u64 {
        let mcu_width = 8 * self.max_h;
        let mcu_height = 8 * self.max_v;
        let columns = self.width.div_ceil(mcu_width);
        let rows = self.height.div_ceil(mcu_height);
        u64::from(columns) * u64::from(rows)
    }
}

pub(crate) fn is_valid_mjpeg_frame(data: &[u8]) -> bool {
    if data.get(..2) != Some(&[0xFF, SOI]) {
        return false;
    }
    let mut pos = 2;
    let mut restart_interval = 0u64;
    let mut frame = None;
    let scan_start = loop {
        let Some(marker) = next_marker(data, &mut pos) else {
            return false;
        };
        match marker {
            EOI | SOI => return false,
            TEM => {}
            SOS => {
                if segment(data, &mut pos).is_none() {
                    return false;
                }
                break pos;
            }
            DRI => {
                let Some(payload) = segment(data, &mut pos) else {
                    return false;
                };
                if payload.len() != 2 {
                    return false;
                }
                restart_interval = u64::from(u16::from_be_bytes([payload[0], payload[1]]));
            }
            RST0..=RST7 => return false,
            0xC0..=0xC3 => {
                if frame.is_some() {
                    return false;
                }
                let Some(payload) = segment(data, &mut pos) else {
                    return false;
                };
                let Some(parsed) = parse_sof(payload) else {
                    return false;
                };
                frame = Some(parsed);
            }
            _ => {
                if segment(data, &mut pos).is_none() {
                    return false;
                }
            }
        }
    };
    let Some(frame) = frame else {
        return false;
    };
    let expected_restarts = frame
        .mcus()
        .saturating_sub(1)
        .checked_div(restart_interval)
        .unwrap_or(0);
    let mut restarts = 0u64;
    let mut next_rst = 0u8;
    let mut pos = scan_start;
    let mut found_eoi = false;
    while pos < data.len() {
        if data[pos] != 0xFF {
            pos += 1;
            continue;
        }
        let mut code_pos = pos + 1;
        while data.get(code_pos) == Some(&0xFF) {
            code_pos += 1;
        }
        let Some(&code) = data.get(code_pos) else {
            return false;
        };
        match code {
            0x00 => {
                // A data 0xFF must be stuffed as FF 00, with no fill bytes.
                if code_pos != pos + 1 {
                    return false;
                }
                pos = code_pos + 1;
            }
            RST0..=RST7 => {
                if restart_interval == 0 {
                    return false;
                }
                let rst = code - RST0;
                if rst != next_rst {
                    return false;
                }
                next_rst = (next_rst + 1) & 7;
                restarts += 1;
                if restarts > expected_restarts {
                    return false;
                }
                pos = code_pos + 1;
            }
            EOI => {
                found_eoi = true;
                // Reject data after EOI other than zero padding. A premature
                // EOI from an unstuffed FF D9 byte pair must not truncate the
                // frame while leaving the rest of the buffer unchecked.
                if !data[code_pos + 1..].iter().all(|&byte| byte == 0) {
                    return false;
                }
                break;
            }
            TEM => pos = code_pos + 1,
            _ => return false,
        }
    }
    found_eoi && restarts == expected_restarts
}

fn next_marker(data: &[u8], pos: &mut usize) -> Option<u8> {
    if *data.get(*pos)? != 0xFF {
        return None;
    }
    while *data.get(*pos)? == 0xFF {
        *pos += 1;
    }
    let marker = *data.get(*pos)?;
    *pos += 1;
    Some(marker)
}

fn segment<'a>(data: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
    let length = u16::from_be_bytes([*data.get(*pos)?, *data.get(*pos + 1)?]) as usize;
    if length < 2 {
        return None;
    }
    let end = pos.checked_add(length)?;
    let payload = data.get((*pos + 2)..end)?;
    *pos = end;
    Some(payload)
}

fn parse_sof(payload: &[u8]) -> Option<Frame> {
    let (header, components) = payload.split_at_checked(6)?;
    let precision = header[0];
    if precision != 8 {
        return None;
    }
    let height = u32::from(u16::from_be_bytes([header[1], header[2]]));
    let width = u32::from(u16::from_be_bytes([header[3], header[4]]));
    let count = usize::from(header[5]);
    if width == 0 || height == 0 || !(1..=4).contains(&count) || components.len() < count * 3 {
        return None;
    }
    let mut max_h = 0;
    let mut max_v = 0;
    for component in components[..count * 3].as_chunks::<3>().0 {
        let sampling = component[1];
        let h = u32::from(sampling >> 4);
        let v = u32::from(sampling & 0x0F);
        if h == 0 || v == 0 {
            return None;
        }
        max_h = max_h.max(h);
        max_v = max_v.max(v);
    }
    Some(Frame {
        width,
        height,
        max_h,
        max_v,
    })
}

#[cfg(test)]
fn jpeg(width: u16, height: u16, restart_interval: u16, scan: &[u8]) -> Vec<u8> {
    let mut data = vec![0xFF, SOI];
    data.extend_from_slice(&[
        0xFF,
        0xC0,
        0x00,
        0x11,
        8,
        (height >> 8) as u8,
        height as u8,
        (width >> 8) as u8,
        width as u8,
        3,
        1,
        0x21,
        0,
        2,
        0x11,
        1,
        3,
        0x11,
        1,
    ]);
    data.extend_from_slice(&[
        0xFF,
        DRI,
        0,
        4,
        (restart_interval >> 8) as u8,
        restart_interval as u8,
    ]);
    data.extend_from_slice(&[0xFF, SOS, 0, 12, 3, 1, 0, 2, 0x11, 3, 0x11, 0, 0x3F, 0]);
    data.extend_from_slice(scan);
    data
}

#[cfg(test)]
pub(crate) fn valid_test_jpeg() -> Vec<u8> {
    jpeg(32, 8, 1, &[0x11, 0x22, 0xFF, RST0, 0x33, 0xFF, EOI])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn complete_marker_and_restart_sequence_is_accepted() {
        // 32x8 with 4:2:2 sampling is two MCUs, so DRI=1 requires one RST0.
        let data = jpeg(
            32,
            8,
            1,
            &[0x11, 0xFF, 0x00, 0x22, 0xFF, RST0, 0x33, 0xFF, EOI],
        );
        assert!(is_valid_mjpeg_frame(&data));
    }

    #[test]
    fn frames_without_restart_interval_need_no_restart_markers() {
        let data = jpeg(32, 8, 0, &[0x11, 0x22, 0xFF, EOI]);
        assert!(is_valid_mjpeg_frame(&data));
    }

    #[test]
    fn eoi_must_end_the_frame_except_for_zero_padding() {
        let mut padded = jpeg(16, 8, 1, &[0x11, 0xFF, EOI]);
        assert!(is_valid_mjpeg_frame(&padded));
        padded.extend_from_slice(&[0, 0, 0]);
        assert!(is_valid_mjpeg_frame(&padded));

        // An early EOI after the expected restarts must not hide a second frame
        // or trailing garbage.
        let premature = jpeg(16, 8, 1, &[0x11, 0xFF, EOI, 0x22, 0xFF, EOI]);
        assert!(!is_valid_mjpeg_frame(&premature));
        let mut garbage = jpeg(16, 8, 1, &[0x11, 0xFF, EOI]);
        garbage.push(1);
        assert!(!is_valid_mjpeg_frame(&garbage));
    }

    #[test]
    fn malformed_markers_and_restart_sequences_are_rejected() {
        // Unstuffed 0xFF data byte.
        assert!(!is_valid_mjpeg_frame(&jpeg(
            32,
            8,
            1,
            &[0x11, 0xFF, 0x94, 0x22, 0xFF, RST0, 0x33, 0xFF, EOI]
        )));
        // Missing required RST0.
        assert!(!is_valid_mjpeg_frame(&jpeg(
            32,
            8,
            1,
            &[0x11, 0x22, 0xFF, EOI]
        )));
        // Wrong restart sequence for three MCUs (48x8): D0 followed by D2.
        assert!(!is_valid_mjpeg_frame(&jpeg(
            48,
            8,
            1,
            &[0x11, 0xFF, RST0, 0x22, 0xFF, RST0 + 2, 0x33, 0xFF, EOI]
        )));
        // Extra restart marker.
        assert!(!is_valid_mjpeg_frame(&jpeg(
            32,
            8,
            1,
            &[0x11, 0xFF, RST0, 0x22, 0xFF, RST0 + 1, 0x33, 0xFF, EOI]
        )));
        // Truncated frame with no EOI.
        assert!(!is_valid_mjpeg_frame(&jpeg(
            32,
            8,
            1,
            &[0x11, 0xFF, RST0, 0x33]
        )));
        // Restart marker without a restart interval.
        assert!(!is_valid_mjpeg_frame(&jpeg(
            32,
            8,
            0,
            &[0x11, 0xFF, RST0, 0x33, 0xFF, EOI]
        )));
        // Missing SOI/complete frame structure.
        assert!(!is_valid_mjpeg_frame(&[0xFF, EOI]));
    }
}
