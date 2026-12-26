//! Shared HID register framing and the chip-specific metadata decoder interface.

use super::video_metadata::{SignalState, VideoMetadata, VideoMetadataError};
use std::time::Instant;

/// Pure chip-specific interpretation; no device access or connection ownership.
/// Registers are read in order; a decoder may detect absence from an available
/// prefix. Numeric fields return None when unavailable. Report lengths include
/// the report-ID byte.
pub(super) trait MetadataDecoder: Send {
    fn report_id(&self) -> u8;
    fn report_len(&self) -> usize;
    fn registers(&self) -> &'static [u16];
    /// Interpret available registers; a prefix may be insufficient to determine
    /// signal state, in which case return Unsupported and continue reading.
    fn signal(&self, values: &[u8]) -> SignalState;
    fn resolution(&self, values: &[u8]) -> Option<(u16, u16)>;
    fn refresh_rate(&self, values: &[u8]) -> Option<f32>;
    fn pixel_clock(&self, values: &[u8]) -> Option<f32>;
    /// Optional diagnostic timing totals from the same register sample.
    /// They are not part of published metadata and may be unavailable.
    fn timing_totals(&self, _values: &[u8]) -> Option<(u16, u16)> {
        None
    }

    /// Chip-specific diagnostics from the same complete register sample.
    fn log_diagnostics(&self, _values: &[u8]) {}

    fn decode(
        &self,
        values: &[u8],
        completed_at: Instant,
    ) -> Result<VideoMetadata, VideoMetadataError> {
        if values.is_empty() || values.len() != self.registers().len() {
            return Err(VideoMetadataError::Protocol(format!(
                "Metadata decoder received {} register values, expected {}",
                values.len(),
                self.registers().len()
            )));
        }
        let signal = self.signal(values);
        let (dimensions, fps, pixel_clock_mhz) = if signal == SignalState::Absent {
            (None, None, None)
        } else {
            (
                self.resolution(values),
                self.refresh_rate(values),
                self.pixel_clock(values),
            )
        };
        let (width, height) = dimensions.unwrap_or((0, 0));
        Ok(VideoMetadata {
            signal,
            width,
            height,
            fps: fps.unwrap_or(0.0),
            pixel_clock_mhz: pixel_clock_mhz.unwrap_or(0.0),
            last_updated: completed_at,
        })
    }
}

pub(super) fn validate_decoder(decoder: &dyn MetadataDecoder) -> Result<(), VideoMetadataError> {
    // Bound allocations and transaction counts even for a misconfigured decoder.
    if !(5..=65).contains(&decoder.report_len()) || !(1..=64).contains(&decoder.registers().len()) {
        return Err(VideoMetadataError::InvalidRequest(
            "Metadata decoder requires 5..=65 report bytes and 1..=64 registers".into(),
        ));
    }
    Ok(())
}

pub(super) fn read_request(
    decoder: &dyn MetadataDecoder,
    address: u16,
) -> Result<Vec<u8>, VideoMetadataError> {
    validate_decoder(decoder)?;
    let mut request = vec![0; decoder.report_len()];
    request[0] = decoder.report_id();
    request[1] = 0xb5;
    request[2..4].copy_from_slice(&address.to_be_bytes());
    Ok(request)
}

pub(super) fn parse_reply(
    decoder: &dyn MetadataDecoder,
    reply: &[u8],
) -> Result<u8, VideoMetadataError> {
    if !(5..=decoder.report_len()).contains(&reply.len()) {
        return Err(VideoMetadataError::Protocol(format!(
            "Capture feature reply has {} bytes, expected 5..={}",
            reply.len(),
            decoder.report_len()
        )));
    }
    if reply[0] != decoder.report_id() {
        return Err(VideoMetadataError::Protocol(format!(
            "Capture feature report ID {}, expected {}",
            reply[0],
            decoder.report_id()
        )));
    }
    // Byte 4 is established for MS2130 and MS2130S. Echo validation is not
    // shared: command/address echo is not verified for MS2130S.
    Ok(reply[4])
}
