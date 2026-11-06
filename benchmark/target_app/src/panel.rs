//! Compact visual packet panel, independent of the window's input area.

pub const DEFAULT_CELL_SIZE: u32 = 16;
pub const MIN_CELL_SIZE: u32 = 8;
pub const MAX_CELL_SIZE: u32 = 64;
const GRID_COLS: usize = 20;
const GRID_ROWS: usize = 10;
const DATA_COLS: usize = 16;

const RED: u32 = 0x00A0_0000;
const GREEN: u32 = 0x0000_A000;
const LIGHT: u32 = 0x0080_8080;
const DARK: u32 = 0x0020_2020;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PanelBounds {
    pub x: usize,
    pub y: usize,
    pub width: usize,
    pub height: usize,
    pub cell_size: usize,
}

pub fn layout(width: u32, height: u32, requested_cell_size: u32) -> Option<PanelBounds> {
    // Keep the established 10%/6% anchor and stay above the guide/crosshair
    // area beginning at 32% of the window. Cells never grow with resolution.
    let x = ((u64::from(width) * 10 + 50) / 100).saturating_sub(60) as usize;
    let y = ((u64::from(height) * 6 + 50) / 100).saturating_sub(10) as usize;
    let available_width = (u64::from(width) * 80 / 100) as usize;
    let protected_y = (u64::from(height) * 32 / 100) as usize;
    let cell_size = (requested_cell_size as usize)
        .min(available_width / GRID_COLS)
        .min(protected_y.saturating_sub(y) / GRID_ROWS);
    // Below this, the finder and 3x3 sample patches lose useful margin.
    if cell_size < MIN_CELL_SIZE as usize {
        return None;
    }
    Some(PanelBounds {
        x,
        y,
        width: cell_size * GRID_COLS,
        height: cell_size * GRID_ROWS,
        cell_size,
    })
}

pub fn draw(
    pixels: &mut [u32],
    width: u32,
    height: u32,
    packet: &[u8; 20],
    requested_cell_size: u32,
) -> Option<PanelBounds> {
    let stride = width as usize;
    if stride.checked_mul(height as usize)? > pixels.len() {
        return None;
    }
    let panel = layout(width, height, requested_cell_size)?;
    for row in 0..GRID_ROWS {
        for col in 0..GRID_COLS {
            let color = match col {
                0 => RED,
                19 => GREEN,
                1 | 18 => {
                    if (row % 2 == 0) == (col == 1) {
                        LIGHT
                    } else {
                        DARK
                    }
                }
                _ => {
                    let bit_index = row * DATA_COLS + col - 2;
                    if packet[bit_index >> 3] & (0x80 >> (bit_index & 7)) != 0 {
                        LIGHT
                    } else {
                        DARK
                    }
                }
            };
            let x = panel.x + col * panel.cell_size;
            let y = panel.y + row * panel.cell_size;
            for line in y..y + panel.cell_size {
                let offset = line * stride + x;
                pixels[offset..offset + panel.cell_size].fill(color);
            }
        }
    }
    Some(panel)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_stays_compact_across_resolutions_and_clear_of_the_input_guide() {
        for (width, height) in [(1280, 720), (1920, 1080), (3840, 2160)] {
            let panel = layout(width, height, DEFAULT_CELL_SIZE).unwrap();
            assert_eq!((panel.width, panel.height), (320, 160));
            assert!(panel.x + panel.width <= width as usize);
            assert!(panel.y + panel.height <= height as usize * 32 / 100);
        }
        let small = layout(640, 480, MAX_CELL_SIZE).unwrap();
        assert!(small.cell_size < MAX_CELL_SIZE as usize);
        assert!(small.x + small.width <= 640);
        assert!(small.y + small.height <= 480 * 32 / 100);
        for (width, height) in [(0, 0), (160, 720), (1280, 200)] {
            assert!(layout(width, height, DEFAULT_CELL_SIZE).is_none());
        }
    }

    #[test]
    fn drawing_rejects_truncated_buffers_before_writing() {
        let mut pixels = vec![0x123456; 640 * 480 - 1];
        assert!(draw(&mut pixels, 640, 480, &[0; 20], DEFAULT_CELL_SIZE).is_none());
        assert!(pixels.iter().all(|pixel| *pixel == 0x123456));
    }
}
