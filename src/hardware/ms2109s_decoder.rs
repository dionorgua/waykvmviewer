//! MS2109S interpretation; see docs/MS2109S.md.

use super::ms21xx_protocol::MetadataDecoder;
use super::video_metadata::SignalState;

pub(super) struct Ms2109sDecoder;

impl Ms2109sDecoder {
    fn timing(&self, values: &[u8]) -> Option<(u16, u16, f32)> {
        if self.signal(values) != SignalState::Present {
            return None;
        }
        let width = u16::from_be_bytes([values[1], values[2]]);
        let height = u16::from_be_bytes([values[3], values[4]]);
        let fps_hundredths = u16::from_be_bytes([values[7], values[8]]);
        // Application bounds for the 4K/120 Hz profile, matching MS2130/MS2130S.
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

impl MetadataDecoder for Ms2109sDecoder {
    fn report_id(&self) -> u8 {
        0
    }

    fn report_len(&self) -> usize {
        11
    }

    fn registers(&self) -> &'static [u16] {
        &[
            0xfd9c, // HDMI connection status (bit 0)
            0xc71f, // Measured input width high (IN_W)
            0xc720, // Measured input width low
            0xc721, // Measured input height high (IN_H)
            0xc722, // Measured input height low
            0xc723, // Measured pixel clock high (10 kHz units)
            0xc724, // Measured pixel clock low
            0xc725, // Measured refresh rate high (0.01 Hz units)
            0xc726, // Measured refresh rate low
        ]
    }

    fn signal(&self, values: &[u8]) -> SignalState {
        let Some(&value) = values.first() else {
            return SignalState::Unsupported;
        };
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
        if self.signal(values) != SignalState::Present {
            return None;
        }
        let raw = u16::from_be_bytes([values[5], values[6]]);
        (raw != 0).then(|| f32::from(raw) / 100.0)
    }
}

#[cfg(test)]
mod tests {
    use super::Ms2109sDecoder;
    use crate::hardware::ms21xx_protocol::{MetadataDecoder, parse_reply, read_request};
    use crate::hardware::video_metadata::{SignalState, VideoMetadataError};
    use std::time::Instant;

    #[test]
    fn read_request_uses_eleven_bytes_and_report_id_zero() {
        assert_eq!(
            read_request(&Ms2109sDecoder, 0xfd9c).unwrap(),
            [0, 0xb5, 0xfd, 0x9c, 0, 0, 0, 0, 0, 0, 0]
        );
        assert_eq!(
            read_request(&Ms2109sDecoder, 0xc71f).unwrap(),
            [0, 0xb5, 0xc7, 0x1f, 0, 0, 0, 0, 0, 0, 0]
        );
    }

    #[test]
    fn reply_parsing_accepts_report_id_zero_and_extracts_value() {
        let mut reply = [0, 0xb5, 0xfd, 0x9c, 0x01, 0, 0, 0, 0, 0, 0];
        assert_eq!(parse_reply(&Ms2109sDecoder, &reply).unwrap(), 0x01);
        assert_eq!(parse_reply(&Ms2109sDecoder, &reply[..5]).unwrap(), 0x01);
        assert_eq!(parse_reply(&Ms2109sDecoder, &reply[..9]).unwrap(), 0x01);

        for len in 0..5 {
            assert!(matches!(
                parse_reply(&Ms2109sDecoder, &reply[..len]),
                Err(VideoMetadataError::Protocol(_))
            ));
        }

        // Wrong report ID
        reply[0] = 1;
        assert!(matches!(
            parse_reply(&Ms2109sDecoder, &reply),
            Err(VideoMetadataError::Protocol(_))
        ));

        // Excess length
        assert!(matches!(
            parse_reply(&Ms2109sDecoder, &[0; 12]),
            Err(VideoMetadataError::Protocol(_))
        ));
    }

    #[test]
    fn observed_values_decode_dimensions_refresh_rate_and_pixel_clock() {
        let completed_at = Instant::now();
        // 1920x1080 @ 60.00 Hz, 148.50 MHz pixel clock
        let values = [
            0x01, // Signal present (bit 0 set)
            0x07, 0x80, // 1920 width
            0x04, 0x38, // 1080 height
            0x3a, 0x02, // 148.50 MHz (14850 / 100)
            0x17, 0x70, // 60.00 Hz (6000 / 100)
        ];
        let metadata = Ms2109sDecoder.decode(&values, completed_at).unwrap();
        assert_eq!(metadata.signal, SignalState::Present);
        assert_eq!((metadata.width, metadata.height), (1920, 1080));
        assert!((metadata.fps - 60.0).abs() < 0.001);
        assert!((metadata.pixel_clock_mhz - 148.5).abs() < 0.001);
        assert_eq!(metadata.last_updated, completed_at);
    }

    #[test]
    fn absent_signal_hides_stale_timing_and_invalid_components_are_unavailable() {
        for signal in [0, 0x02, 0xfe] {
            let metadata = Ms2109sDecoder
                .decode(
                    &[signal, 0x07, 0x80, 0x04, 0x38, 0x3a, 0x02, 0x17, 0x70],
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
            let metadata = Ms2109sDecoder
                .decode(&[1, wh, wl, hh, hl, 0x3a, 0x02, fh, fl], Instant::now())
                .unwrap();
            assert_eq!(metadata.signal, SignalState::Present);
            assert_eq!((metadata.width, metadata.height, metadata.fps), (0, 0, 0.0));
            assert!((metadata.pixel_clock_mhz - 148.50).abs() < 0.001);
        }
    }

    #[test]
    fn malformed_samples_are_rejected() {
        for len in [0, 1, 4, 5, 8, 10] {
            assert!(matches!(
                Ms2109sDecoder.decode(&vec![0; len], Instant::now()),
                Err(VideoMetadataError::Protocol(_))
            ));
        }
    }
}
