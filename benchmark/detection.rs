//! Small, stride-aware center-region classifier, independent of capture I/O.

use crate::color_window::Color;
use std::io;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    /// Bytes `[B, G, R, _]` (`BGRx`, `BGRA`).
    Bgrx,
    /// Bytes `[R, G, B, _]` (`RGBx`, `RGBA`).
    Rgbx,
    /// Bytes `[_, R, G, B]` (`xRGB`, `ARGB`).
    Xrgb,
    /// Bytes `[_, B, G, R]` (`xBGR`, `ABGR`).
    Xbgr,
}

impl PixelFormat {
    pub fn rgb(self, pixel: [u8; 4]) -> (u8, u8, u8) {
        match self {
            Self::Bgrx => (pixel[2], pixel[1], pixel[0]),
            Self::Rgbx => (pixel[0], pixel[1], pixel[2]),
            Self::Xrgb => (pixel[1], pixel[2], pixel[3]),
            Self::Xbgr => (pixel[3], pixel[2], pixel[1]),
        }
    }
}

pub fn validate_rgb32_layout(
    data: &[u8],
    width: usize,
    height: usize,
    stride: usize,
) -> io::Result<()> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid 32-bit RGB frame layout",
        )
    };
    let row_bytes = width.checked_mul(4).ok_or_else(invalid)?;
    let required = height
        .checked_sub(1)
        .and_then(|rows| rows.checked_mul(stride))
        .and_then(|offset| offset.checked_add(row_bytes))
        .ok_or_else(invalid)?;
    if width == 0 || stride < row_bytes || data.len() < required {
        return Err(invalid());
    }
    Ok(())
}

#[inline]
pub fn pixel_rgb32(
    data: &[u8],
    stride: usize,
    format: PixelFormat,
    x: usize,
    y: usize,
) -> (u8, u8, u8) {
    let offset = y * stride + x * 4;
    format.rgb([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

/// Classify at most 9x9 32-bit packed RGB/BGR pixels around the image center.
/// Require at least 90% agreement and tolerate modest compression/color changes.
pub fn classify_rgb32(
    data: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    format: PixelFormat,
) -> io::Result<Option<Color>> {
    validate_rgb32_layout(data, width, height, stride)?;
    let sample_width = width.min(9);
    let sample_height = height.min(9);
    let x0 = (width - sample_width) / 2;
    let y0 = (height - sample_height) / 2;
    let mut red = 0;
    let mut black = 0;
    for y in y0..y0 + sample_height {
        for x in x0..x0 + sample_width {
            let (r, g, b) = pixel_rgb32(data, stride, format, x, y);
            red += usize::from(r >= 160 && g <= 96 && b <= 96);
            black += usize::from(r <= 48 && g <= 48 && b <= 48);
        }
    }
    let total = sample_width * sample_height;
    Ok(if red * 10 >= total * 9 {
        Some(Color::Red)
    } else if black * 10 >= total * 9 {
        Some(Color::Black)
    } else {
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode(format: PixelFormat, (r, g, b, x): (u8, u8, u8, u8)) -> [u8; 4] {
        match format {
            PixelFormat::Bgrx => [b, g, r, x],
            PixelFormat::Rgbx => [r, g, b, x],
            PixelFormat::Xrgb => [x, r, g, b],
            PixelFormat::Xbgr => [x, b, g, r],
        }
    }

    fn image(width: usize, height: usize, padding: usize, pixel: [u8; 4]) -> (Vec<u8>, usize) {
        let stride = width * 4 + padding;
        let mut data = vec![0xff; stride * height];
        for row in data.chunks_exact_mut(stride) {
            row[..width * 4].as_chunks_mut::<4>().0.fill(pixel);
        }
        (data, stride)
    }

    #[test]
    fn handles_all_channel_orders_padding_small_frames_and_color_variation() {
        for format in [
            PixelFormat::Bgrx,
            PixelFormat::Rgbx,
            PixelFormat::Xrgb,
            PixelFormat::Xbgr,
        ] {
            for (rgba, expected) in [
                ((210, 25, 18, 0), Some(Color::Red)),
                ((35, 30, 32, 255), Some(Color::Black)),
                ((0, 255, 0, 255), None),
                ((255, 255, 255, 255), None),
            ] {
                let pixel = encode(format, rgba);
                for (width, height) in [(1, 1), (5, 3), (32, 24)] {
                    let (data, stride) = image(width, height, 12, pixel);
                    assert_eq!(
                        classify_rgb32(&data, width, height, stride, format).unwrap(),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn uses_center_and_requires_broad_agreement() {
        let (mut data, stride) = image(27, 27, 8, [255; 4]);
        for y in 9..18 {
            for x in 9..18 {
                data[y * stride + x * 4..y * stride + x * 4 + 4].copy_from_slice(&[0, 0, 255, 0]);
            }
        }
        assert_eq!(
            classify_rgb32(&data, 27, 27, stride, PixelFormat::Bgrx).unwrap(),
            Some(Color::Red)
        );
        // Eight noisy pixels out of 81 still pass; nine do not.
        for x in 9..17 {
            data[9 * stride + x * 4..9 * stride + x * 4 + 4].fill(255);
        }
        assert_eq!(
            classify_rgb32(&data, 27, 27, stride, PixelFormat::Bgrx).unwrap(),
            Some(Color::Red)
        );
        data[9 * stride + 17 * 4..9 * stride + 18 * 4].fill(255);
        assert_eq!(
            classify_rgb32(&data, 27, 27, stride, PixelFormat::Bgrx).unwrap(),
            None
        );
    }

    #[test]
    fn rejects_truncated_empty_and_overflowing_layouts() {
        for (width, height, stride) in [
            (0, 1, 4),
            (1, 0, 4),
            (2, 1, 4),
            (1, 2, 4),
            (usize::MAX, 1, 4),
            (1, 3, usize::MAX),
        ] {
            assert!(classify_rgb32(&[0; 4], width, height, stride, PixelFormat::Bgrx).is_err());
        }
    }
}
