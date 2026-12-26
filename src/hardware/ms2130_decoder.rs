//! Non-S MS2130 interpretation, including provisional signal semantics.
//! See docs/MS2130.md for observations and verification limits.

use super::ms21xx_protocol::MetadataDecoder;
use super::video_metadata::SignalState;

pub(super) struct Ms2130Decoder;

impl Ms2130Decoder {
    fn timing(&self, values: &[u8]) -> Option<(u16, u16, f32)> {
        if self.signal(values) != SignalState::Present {
            return None;
        }
        let width = u16::from_be_bytes([values[1], values[2]]);
        let height = u16::from_be_bytes([values[3], values[4]]);
        let fps_hundredths = u16::from_be_bytes([values[7], values[8]]);
        // Application bounds matching MS2130S, not measured hardware limits.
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

impl MetadataDecoder for Ms2130Decoder {
    fn report_id(&self) -> u8 {
        0
    }

    fn report_len(&self) -> usize {
        9
    }

    fn registers(&self) -> &'static [u16] {
        &[
            0xf6e9, 0x19c9, 0x19ca, 0x19cb, 0x19cc, 0x19cd, 0x19ce, 0x19cf, 0x19d0,
        ]
    }

    fn signal(&self, values: &[u8]) -> SignalState {
        let Some(&value) = values.first() else {
            return SignalState::Unsupported;
        };
        // Reference-derived polarity, not yet correlated with physical HDMI actions.
        if value == 0 {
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
        if self.signal(values) != SignalState::Present {
            return None;
        }
        let raw = u16::from_be_bytes([values[5], values[6]]);
        (raw != 0).then(|| f32::from(raw) / 100.0)
    }
}

#[cfg(test)]
mod tests {
    use super::Ms2130Decoder;
    use crate::hardware::ms21xx_protocol::{MetadataDecoder, parse_reply, read_request};
    use crate::hardware::video_metadata::{SignalState, VideoMetadataError};
    use std::time::Instant;

    #[test]
    fn observed_reply_decodes_dimensions_refresh_rate_and_pixel_clock() {
        assert_eq!(
            read_request(&Ms2130Decoder, 0x19c9).unwrap(),
            [0, 0xb5, 0x19, 0xc9, 0, 0, 0, 0, 0]
        );
        let replies = [
            [0, 0xb5, 0xf6, 0xe9, 0, 0, 0, 0, 0],
            [0, 0xb5, 0x19, 0xc9, 0x07, 0x80, 0x04, 0x38, 0],
            [0, 0xb5, 0x19, 0xca, 0x80, 0x04, 0x38, 0x39, 0],
            [0, 0xb5, 0x19, 0xcb, 0x04, 0x38, 0x39, 0xf6, 0],
            [0, 0xb5, 0x19, 0xcc, 0x38, 0x39, 0xf6, 0x17, 0],
            [0, 0xb5, 0x19, 0xcd, 0x39, 0xf6, 0x17, 0x6a, 0],
            [0, 0xb5, 0x19, 0xce, 0xf6, 0x17, 0x6a, 0x00, 0],
            [0, 0xb5, 0x19, 0xcf, 0x17, 0x6a, 0x00, 0xc0, 0],
            [0, 0xb5, 0x19, 0xd0, 0x6a, 0x00, 0xc0, 0x00, 0],
        ];
        let values = replies.map(|reply| parse_reply(&Ms2130Decoder, &reply).unwrap());
        let completed_at = Instant::now();
        let metadata = Ms2130Decoder.decode(&values, completed_at).unwrap();
        assert_eq!(metadata.signal, SignalState::Present);
        assert_eq!((metadata.width, metadata.height), (1920, 1080));
        assert!((metadata.fps - 59.94).abs() < 0.001);
        assert!((metadata.pixel_clock_mhz - 148.38).abs() < 0.001);
        assert_eq!(metadata.last_updated, completed_at);
    }

    #[test]
    fn absent_signal_hides_stale_timing_and_invalid_components_are_unavailable() {
        for signal in [1, 0x80, 0xff] {
            let metadata = Ms2130Decoder
                .decode(
                    &[signal, 0x07, 0x80, 0x04, 0x38, 0x3a, 0x05, 0x17, 0x70],
                    Instant::now(),
                )
                .unwrap();
            assert_eq!(metadata.signal, SignalState::Absent);
            assert_eq!((metadata.width, metadata.height), (0, 0));
            assert_eq!((metadata.fps, metadata.pixel_clock_mhz), (0.0, 0.0));
        }
        for (width, height, fps_hundredths) in [
            (0_u16, 1080_u16, 6000_u16),
            (1920, 0, 6000),
            (1920, 1080, 0),
            (4097, 1080, 6000),
            (1920, 2161, 6000),
            (1920, 1080, 12001),
        ] {
            let [wh, wl] = width.to_be_bytes();
            let [hh, hl] = height.to_be_bytes();
            let [fh, fl] = fps_hundredths.to_be_bytes();
            let metadata = Ms2130Decoder
                .decode(&[0, wh, wl, hh, hl, 0x3a, 0x05, fh, fl], Instant::now())
                .unwrap();
            assert_eq!(metadata.signal, SignalState::Present);
            assert_eq!((metadata.width, metadata.height, metadata.fps), (0, 0, 0.0));
            assert!((metadata.pixel_clock_mhz - 148.53).abs() < 0.001);
        }
    }

    #[test]
    fn malformed_samples_and_incompatible_reports_are_rejected() {
        for len in [0, 1, 4, 5, 8, 10] {
            assert!(matches!(
                Ms2130Decoder.decode(&vec![0; len], Instant::now()),
                Err(VideoMetadataError::Protocol(_))
            ));
        }
        for reply in [&[0; 4][..], &[1; 9][..], &[0; 10][..]] {
            assert!(matches!(
                parse_reply(&Ms2130Decoder, reply),
                Err(VideoMetadataError::Protocol(_))
            ));
        }
    }
}
