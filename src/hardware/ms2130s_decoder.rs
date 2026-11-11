//! MS2130S register interpretation; see docs/MS2130S.md.

use super::ms21xx_protocol::MetadataDecoder;
use super::video_metadata::SignalState;

pub(super) struct Ms2130sDecoder;

impl Ms2130sDecoder {
    // Preserve the existing timing-group validity policy for this backend.
    fn timing(&self, values: &[u8]) -> Option<(u16, u16, f32)> {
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
            0xfa8d, 0x1cfc, 0x1cfd, 0x1cfe, 0x1cff, 0x1d00, 0x1d01, 0x1d02, 0x1d03,
        ]
    }

    fn signal(&self, value: u8) -> SignalState {
        if value & 1 != 0 {
            SignalState::Present
        } else {
            SignalState::Absent
        }
    }

    fn resolution(&self, values: &[u8]) -> Option<(u16, u16)> {
        self.timing(values)
            .map(|(width, height, _)| (width, height))
    }

    fn refresh_rate(&self, values: &[u8]) -> Option<f32> {
        self.timing(values).map(|(_, _, fps)| fps)
    }

    fn pixel_clock(&self, values: &[u8]) -> Option<f32> {
        let raw = u16::from_be_bytes([values[5], values[6]]);
        (raw != 0).then(|| f32::from(raw) / 100.0)
    }
}

#[cfg(test)]
mod tests {
    use super::Ms2130sDecoder;
    use crate::hardware::ms21xx_protocol::{MetadataDecoder, parse_reply, read_request};
    use crate::hardware::video_metadata::{SignalState, VideoMetadata, VideoMetadataError};
    use std::time::Instant;

    fn decode_metadata(values: [u8; 9], completed_at: Instant) -> VideoMetadata {
        Ms2130sDecoder.decode(&values, completed_at).unwrap()
    }

    #[test]
    fn read_request_uses_eleven_bytes_and_report_id_one() {
        assert_eq!(
            read_request(&Ms2130sDecoder, 0xfa8d).unwrap(),
            [1, 0xb5, 0xfa, 0x8d, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            read_request(&Ms2130sDecoder, 0x1cfc).unwrap(),
            [1, 0xb5, 0x1c, 0xfc, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn replies_require_value_byte_and_matching_id_without_assuming_echo() {
        let mut reply = [1, 0xde, 0xad, 0xbe, 0x7f, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_reply(&Ms2130sDecoder, &reply).unwrap(), 0x7f);
        assert_eq!(parse_reply(&Ms2130sDecoder, &reply[..5]).unwrap(), 0x7f);
        for len in 0..5 {
            assert!(matches!(
                parse_reply(&Ms2130sDecoder, &reply[..len]),
                Err(VideoMetadataError::Protocol(_))
            ));
        }
        reply[0] = 0;
        assert!(matches!(
            parse_reply(&Ms2130sDecoder, &reply),
            Err(VideoMetadataError::Protocol(_))
        ));
        assert!(matches!(
            parse_reply(&Ms2130sDecoder, &[1; 12]),
            Err(VideoMetadataError::Protocol(_))
        ));
    }

    #[test]
    fn incomplete_and_oversized_register_samples_are_rejected_before_decoding() {
        for len in 0..=10 {
            if len != 9 {
                assert!(matches!(
                    Ms2130sDecoder.decode(&vec![0; len], Instant::now()),
                    Err(VideoMetadataError::Protocol(_))
                ));
            }
        }
    }

    #[test]
    fn metadata_decodes_big_endian_pairs_units_and_completion_time() {
        let completed_at = Instant::now();
        let metadata = decode_metadata(
            [0x81, 0x07, 0x80, 0x04, 0x38, 0x3a, 0x02, 0x17, 0x6a],
            completed_at,
        );
        assert_eq!(metadata.signal, SignalState::Present);
        assert_eq!((metadata.width, metadata.height), (1920, 1080));
        assert!((metadata.fps - 59.94).abs() < 0.001);
        assert_eq!(metadata.pixel_clock_mhz, 148.5);
        assert_eq!(metadata.last_updated, completed_at);
    }

    #[test]
    fn register_dimensions_are_not_corrected_and_zero_values_remain_unavailable() {
        let metadata = decode_metadata(
            [1, 0x0f, 0x00, 0x04, 0x38, 0, 0, 0x17, 0x70],
            Instant::now(),
        );
        assert_eq!(metadata.signal, SignalState::Present);
        assert_eq!((metadata.width, metadata.height), (3840, 1080));
        assert_eq!(metadata.fps, 60.0);
        assert_eq!(metadata.pixel_clock_mhz, 0.0);

        let absent = decode_metadata([0; 9], Instant::now());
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
            let mut values = [1, 0, 0, 0, 0, 0x3a, 0x02, 0, 0];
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
            [1, 0x07, 0x80, 0x04, 0x38, 0x3a, 0x01, 0x17, 0x6e],
            Instant::now(),
        );
        let completed_at = Instant::now();
        // User-reported 3259x29345 at 237.17 Hz, with a 176.35 MHz clock.
        let invalid = decode_metadata(
            [0xff, 0x0c, 0xbb, 0x72, 0xa1, 0x44, 0xe3, 0x5c, 0xa5],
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
