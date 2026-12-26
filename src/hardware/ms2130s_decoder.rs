//! MS2130S register interpretation; see docs/MS2130S.md.

use super::ms21xx_protocol::MetadataDecoder;
use super::video_metadata::SignalState;

pub(super) struct Ms2130sDecoder;

impl Ms2130sDecoder {
    // Preserve the existing timing-group validity policy for this backend.
    fn timing(&self, values: &[u8]) -> Option<(u16, u16, f32)> {
        if self.signal(values) != SignalState::Present {
            return None;
        }
        let width = u16::from_be_bytes([values[1], values[2]]);
        let height = u16::from_be_bytes([values[3], values[4]]);
        let fps_hundredths = u16::from_be_bytes([values[7], values[8]]);
        // Application bounds for the 4K/120 Hz profile, not wire-format limits.
        if (1..=4096).contains(&width)
            && (1..=2160).contains(&height)
            && (1..=12000).contains(&fps_hundredths)
        {
            Some((width, height, f32::from(fps_hundredths) / 100.0))
        } else {
            None
        }
    }
}

impl MetadataDecoder for Ms2130sDecoder {
    fn report_id(&self) -> u8 {
        1
    }

    fn report_len(&self) -> usize {
        11
    }

    fn registers(&self) -> &'static [u16] {
        &[
            0xfa8d, // Legacy firmware status, diagnostic only
            0x1cfc, 0x1cfd, // Active width
            0x1cfe, 0x1cff, // Active height
            0x1d00, 0x1d01, // Pixel clock
            0x1d02, 0x1d03, // Refresh rate
            0x1cf8, 0x1cf9, // Horizontal total, diagnostic only
            0x1cfa, 0x1cfb, // Vertical total, diagnostic only
            // AVI header and PB1..PB4. Read each little-endian word from byte
            // zero for the receiver latch, after the firmware timing registers.
            0xe3a0, 0xe3a1, 0xe3a2, 0xe3a3, 0xe3a4, 0xe3a5, 0xe3a6, 0xe3a7,
            // Receiver signal status, correlated with boot-time loss/recovery.
            // Read each word from byte zero for the shared receiver latch.
            0xe088, 0xe089, 0xe08a, 0xe08b, // Video lock status
            0xe09c, 0xe09d, 0xe09e, 0xe09f, // Clock measurement/status
        ]
    }

    fn signal(&self, values: &[u8]) -> SignalState {
        let Some((video, clock)) = receiver_words(values) else {
            // FA8D alone cannot establish signal presence or absence.
            return SignalState::Unsupported;
        };
        if video & 7 == 7 && clock & (1 << 17) != 0 {
            SignalState::Present
        } else {
            SignalState::Absent
        }
    }

    fn resolution(&self, values: &[u8]) -> Option<(u16, u16)> {
        let (horizontal_count, height, _) = self.timing(values)?;
        let mut width = horizontal_count;
        if self.signal(values) == SignalState::Present
            && let Some((header, payload)) = avi_words(values)
            && header & 0xffff == 0x0d02
            && (payload >> 5) & 0x03 == 3
        {
            // AVI version 2 / length 13, YCbCr420: two pixels per horizontal
            // transport count. This conversion is independent of VIC and size.
            width = horizontal_count
                .checked_mul(2)
                .filter(|width| *width <= 4096)?;
            log::debug!("MS2130S YCbCr420: horizontal count {horizontal_count} -> {width} pixels");
        }
        Some((width, height))
    }

    fn refresh_rate(&self, values: &[u8]) -> Option<f32> {
        self.timing(values).map(|(_, _, fps)| fps)
    }

    fn pixel_clock(&self, values: &[u8]) -> Option<f32> {
        let raw = u16::from_be_bytes([values[5], values[6]]);
        (raw != 0).then(|| f32::from(raw) / 100.0)
    }

    fn timing_totals(&self, values: &[u8]) -> Option<(u16, u16)> {
        if values.len() != self.registers().len() || self.signal(values) != SignalState::Present {
            return None;
        }
        Some((
            u16::from_be_bytes([values[9], values[10]]),
            u16::from_be_bytes([values[11], values[12]]),
        ))
    }

    fn log_diagnostics(&self, values: &[u8]) {
        if let Some((video, clock)) = receiver_words(values) {
            log::debug!(
                "MS2130S receiver status: FA8D={:02x}, E088={video:08x}, E09C={clock:08x}, lock_bits={}, clock_stable={}",
                values[0],
                video & 7,
                (clock >> 17) & 1,
            );
        }
        let Some((header, payload)) = avi_words(values) else {
            return;
        };
        log::debug!(
            "MS2130S AVI registers: E3A0={header:08x}, E3A4={payload:08x}, color_code={}, VIC={}, picture_aspect_code={}; color codes: 0=RGB, 1=YCbCr422, 2=YCbCr444, 3=YCbCr420",
            (payload >> 5) & 3,
            (payload >> 24) & 0x7f,
            (payload >> 12) & 3,
        );
    }
}

fn avi_words(values: &[u8]) -> Option<(u32, u32)> {
    if values.len() != 29 {
        return None;
    }
    let bytes: &[u8; 8] = values.get(13..21)?.try_into().ok()?;
    Some((
        u32::from_le_bytes(bytes[..4].try_into().ok()?),
        u32::from_le_bytes(bytes[4..].try_into().ok()?),
    ))
}

fn receiver_words(values: &[u8]) -> Option<(u32, u32)> {
    if values.len() != 29 {
        return None;
    }
    let bytes = values.get(21..29)?;
    Some((
        u32::from_le_bytes(bytes[..4].try_into().ok()?),
        u32::from_le_bytes(bytes[4..].try_into().ok()?),
    ))
}

#[cfg(test)]
mod tests {
    use super::Ms2130sDecoder;

    const DECODER: Ms2130sDecoder = Ms2130sDecoder;

    #[test]
    fn receiver_status_tracks_boot_samples_and_ignores_fa8d() {
        let timing = [
            0xff, 7, 0x80, 4, 0x38, 0x3a, 2, 0x17, 0x6e, 8, 0x98, 4, 0x65,
        ];
        for (flag, video, clock, signal) in [
            (0xff, 0x10_u32, 0x10000_u32, SignalState::Absent),
            (0xa0, 0x07, 0x362f9, SignalState::Present),
            (0xff, 0x07, 0x362fa, SignalState::Present),
            (0xa0, 0x17, 0x362f9, SignalState::Present),
            (0xff, 0x07, 0x10000, SignalState::Absent),
        ] {
            let mut sample = register_values(timing, [0; 8]);
            sample[0] = flag;
            sample[21..25].copy_from_slice(&video.to_le_bytes());
            sample[25..29].copy_from_slice(&clock.to_le_bytes());
            assert_eq!(DECODER.signal(&sample), signal);
            let metadata = DECODER.decode(&sample, Instant::now()).unwrap();
            assert_eq!(metadata.signal, signal);
            let expected = if signal == SignalState::Present {
                (1920, 1080)
            } else {
                (0, 0)
            };
            assert_eq!((metadata.width, metadata.height), expected);
        }
        assert_eq!(DECODER.signal(&[0xff]), SignalState::Unsupported);
        for lock in 0..7 {
            let mut sample = register_values(timing, [0; 8]);
            sample[21] = lock;
            assert_eq!(DECODER.signal(&sample), SignalState::Absent);
        }
    }

    use crate::hardware::ms21xx_protocol::{MetadataDecoder, parse_reply, read_request};
    use crate::hardware::video_metadata::{SignalState, VideoMetadata, VideoMetadataError};
    use std::time::Instant;

    #[test]
    fn ycbcr420_converts_horizontal_counts_independently_of_vic_and_height() {
        let timing = [
            0xff, 0x07, 0x80, 0x08, 0x70, 0x73, 0xe6, 0x17, 0x68, 0x08, 0x98, 0x08, 0xca,
        ];
        let completed_at = Instant::now();
        let raw = decode_metadata(timing, completed_at);
        let avi = [0x02, 0x0d, 0xf6, 0, 0x70, 0xa8, 0, 0x61];
        for (horizontal_count, height, vic, pixel_width) in [
            (1920_u16, 2160_u16, 97, 3840), // Verified Chromecast sample.
            (1920, 2160, 96, 3840),         // Same encoding at another refresh rate.
            (2048, 2160, 102, 4096),        // Profile width limit.
            (1280, 1440, 0, 2560),          // No standard VIC needed for the conversion.
            (720, 576, 0, 1440),            // Height does not select the horizontal units.
        ] {
            let mut values = register_values(timing, avi);
            values[1..3].copy_from_slice(&horizontal_count.to_be_bytes());
            values[3..5].copy_from_slice(&height.to_be_bytes());
            values[20] = vic;
            assert_eq!(
                DECODER.decode(&values, completed_at).unwrap(),
                VideoMetadata {
                    width: pixel_width,
                    height,
                    ..raw
                },
            );
        }
        // PB1 bit 7 is outside the documented Y1:Y0 field at bits 6:5.
        let mut bit_seven_set = register_values(timing, avi);
        bit_seven_set[17] |= 0x80;
        assert_eq!(
            DECODER.decode(&bit_seven_set, completed_at).unwrap(),
            VideoMetadata { width: 3840, ..raw },
        );
        // Missing/unsupported AVI header or non-420 encoding keeps raw width.
        for (index, byte) in [(0, 0), (1, 0), (4, 0x10), (4, 0x30), (4, 0x50)] {
            let mut other = avi;
            other[index] = byte;
            assert_eq!(
                DECODER
                    .decode(&register_values(timing, other), completed_at)
                    .unwrap(),
                raw,
            );
        }
        let mut absent = register_values(timing, avi);
        absent[21] = 0;
        assert_eq!(
            DECODER.decode(&absent, completed_at).unwrap(),
            VideoMetadata {
                signal: SignalState::Absent,
                width: 0,
                height: 0,
                fps: 0.0,
                pixel_clock_mhz: 0.0,
                ..raw
            },
        );
    }

    #[test]
    fn ycbcr420_rejects_pixel_widths_outside_the_profile_without_losing_other_fields() {
        let timing = [
            1, 0x07, 0x80, 0x04, 0x38, 0x3a, 0x02, 0x17, 0x6a, 0x08, 0x98, 0x04, 0x65,
        ];
        let completed_at = Instant::now();
        let raw = decode_metadata(timing, completed_at);
        for width in [2049_u16, 3840, 4096] {
            let mut values = register_values(timing, [2, 13, 0, 0, 0x60, 0x20, 0, 0]);
            values[1..3].copy_from_slice(&width.to_be_bytes());
            assert_eq!(
                DECODER.decode(&values, completed_at).unwrap(),
                VideoMetadata {
                    width: 0,
                    height: 0,
                    ..raw
                },
            );
        }
    }

    #[test]
    fn avi_words_use_little_endian_and_require_a_complete_sample() {
        // PB1: YCbCr420, PB2: 16:9, PB4: VIC 97 (2160p60).
        let bytes = register_values([0; 13], [0x02, 0x0d, 0, 0, 0x60, 0x20, 0, 97]);
        assert_eq!(super::avi_words(&bytes), Some((0x00000d02, 0x61002060)));
        assert_eq!(super::avi_words(&bytes[..20]), None);
        assert_eq!(super::avi_words(&[0; 22]), None);
    }

    fn register_values(timing: [u8; 13], avi: [u8; 8]) -> [u8; 29] {
        let mut values = [0; 29];
        values[..13].copy_from_slice(&timing);
        values[13..21].copy_from_slice(&avi);
        values[21..].copy_from_slice(&[7, 0, 0, 0, 0xf9, 0x62, 3, 0]);
        values
    }

    fn decode_metadata(values: [u8; 13], completed_at: Instant) -> VideoMetadata {
        DECODER
            .decode(&register_values(values, [0; 8]), completed_at)
            .unwrap()
    }

    #[test]
    fn read_request_uses_eleven_bytes_and_report_id_one() {
        assert_eq!(
            read_request(&DECODER, 0xfa8d).unwrap(),
            [1, 0xb5, 0xfa, 0x8d, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            read_request(&DECODER, 0x1cfc).unwrap(),
            [1, 0xb5, 0x1c, 0xfc, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn replies_require_value_byte_and_matching_id_without_assuming_echo() {
        let mut reply = [1, 0xde, 0xad, 0xbe, 0x7f, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_reply(&DECODER, &reply).unwrap(), 0x7f);
        assert_eq!(parse_reply(&DECODER, &reply[..5]).unwrap(), 0x7f);
        for len in 0..5 {
            assert!(matches!(
                parse_reply(&DECODER, &reply[..len]),
                Err(VideoMetadataError::Protocol(_))
            ));
        }
        reply[0] = 0;
        assert!(matches!(
            parse_reply(&DECODER, &reply),
            Err(VideoMetadataError::Protocol(_))
        ));
        assert!(matches!(
            parse_reply(&DECODER, &[1; 12]),
            Err(VideoMetadataError::Protocol(_))
        ));
    }

    #[test]
    fn incomplete_and_oversized_register_samples_are_rejected_before_decoding() {
        for len in 0..=30 {
            if len != 29 {
                assert!(matches!(
                    DECODER.decode(&vec![0; len], Instant::now()),
                    Err(VideoMetadataError::Protocol(_))
                ));
            }
        }
    }

    #[test]
    fn metadata_decodes_big_endian_pairs_units_and_completion_time() {
        let completed_at = Instant::now();
        let metadata = decode_metadata(
            [
                0x81, 0x07, 0x80, 0x04, 0x38, 0x3a, 0x02, 0x17, 0x6a, 0x08, 0x98, 0x04, 0x65,
            ],
            completed_at,
        );
        assert_eq!(metadata.signal, SignalState::Present);
        assert_eq!((metadata.width, metadata.height), (1920, 1080));
        assert!((metadata.fps - 59.94).abs() < 0.001);
        assert_eq!(metadata.pixel_clock_mhz, 148.5);
        assert_eq!(metadata.last_updated, completed_at);
    }

    #[test]
    fn diagnostic_timing_totals_decode_big_endian_only_for_present_signal() {
        let values = register_values(
            [
                0xff, 0x07, 0x80, 0x08, 0x70, 0x73, 0xe5, 0x17, 0x68, 0x11, 0x30, 0x08, 0xca,
            ],
            [0; 8],
        );
        assert_eq!(DECODER.timing_totals(&values), Some((0x1130, 0x08ca)));
        let mut absent = values;
        absent[21] = 0;
        assert_eq!(DECODER.timing_totals(&absent), None);
        assert_eq!(DECODER.timing_totals(&values[..9]), None);
    }

    #[test]
    fn half_width_2160_line_sample_is_preserved_without_verified_color_metadata() {
        let values = [
            0xff, 0x07, 0x80, 0x08, 0x70, 0x73, 0xe5, 0x17, 0x68, 0x08, 0x98, 0x08, 0xca,
        ];
        let metadata = decode_metadata(values, Instant::now());
        assert_eq!((metadata.width, metadata.height), (1920, 2160));
        assert_eq!(metadata.fps, 59.92);
        assert_eq!(metadata.pixel_clock_mhz, 296.69);
        assert_eq!(
            DECODER.timing_totals(&register_values(values, [0; 8])),
            Some((2200, 2250))
        );
    }

    #[test]
    fn register_dimensions_are_not_corrected_and_zero_values_remain_unavailable() {
        let metadata = decode_metadata(
            [
                1, 0x0f, 0x00, 0x04, 0x38, 0, 0, 0x17, 0x70, 0x0f, 0x00, 0x04, 0x65,
            ],
            Instant::now(),
        );
        assert_eq!(metadata.signal, SignalState::Present);
        assert_eq!((metadata.width, metadata.height), (3840, 1080));
        assert_eq!(metadata.fps, 60.0);
        assert_eq!(metadata.pixel_clock_mhz, 0.0);

        let absent = DECODER.decode(&[0; 29], Instant::now()).unwrap();
        assert_eq!(absent.signal, SignalState::Absent);
        assert_eq!((absent.width, absent.height, absent.fps), (0, 0, 0.0));
    }

    #[test]
    fn timing_group_accepts_limits_and_rejects_any_zero_or_excessive_component() {
        for (width, height, fps_hundredths, valid) in [
            (3840_u16, 2160_u16, 12000_u16, true),
            (4096, 2160, 12000, true),
            (4097, 1080, 6000, false),
            (1920, 2161, 6000, false),
            (1920, 1080, 12001, false),
            (0, 1080, 6000, false),
            (1920, 0, 6000, false),
            (1920, 1080, 0, false),
        ] {
            let mut values = [1, 0, 0, 0, 0, 0x3a, 0x02, 0, 0, 0, 0, 0, 0];
            values[1..3].copy_from_slice(&width.to_be_bytes());
            values[3..5].copy_from_slice(&height.to_be_bytes());
            values[7..9].copy_from_slice(&fps_hundredths.to_be_bytes());
            let metadata = decode_metadata(values, Instant::now());
            let expected = if valid {
                (width, height, f32::from(fps_hundredths) / 100.0)
            } else {
                (0, 0, 0.0)
            };
            assert_eq!((metadata.width, metadata.height, metadata.fps), expected);
            assert_eq!(metadata.signal, SignalState::Present);
            assert_eq!(metadata.pixel_clock_mhz, 148.5);
        }
    }

    #[test]
    fn implausible_hardware_sample_does_not_replace_previous_timing_when_merged() {
        let previous = decode_metadata(
            [
                1, 0x07, 0x80, 0x04, 0x38, 0x3a, 0x01, 0x17, 0x6e, 0x08, 0x98, 0x04, 0x65,
            ],
            Instant::now(),
        );
        let completed_at = Instant::now();
        // User-reported 3259x29345 at 237.17 Hz, with a 176.35 MHz clock.
        let invalid = decode_metadata(
            [
                0xff, 0x0c, 0xbb, 0x72, 0xa1, 0x44, 0xe3, 0x5c, 0xa5, 0, 0, 0, 0,
            ],
            completed_at,
        );
        assert_eq!((invalid.width, invalid.height, invalid.fps), (0, 0, 0.0));
        assert_eq!(invalid.signal, SignalState::Present);
        assert_eq!(invalid.pixel_clock_mhz, 176.35);
        assert_eq!(invalid.last_updated, completed_at);

        let merged = previous.merged(&invalid);
        assert_eq!(
            (merged.width, merged.height, merged.fps),
            (1920, 1080, 59.98)
        );
    }
}
