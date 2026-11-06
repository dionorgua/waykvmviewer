//! Reuse static buffer contents; update the packet panel and sparse progress.

use crate::panel::{self, PanelBounds};
use crate::progress::Progress;
use crate::progress_control::ProgressCommand;
use std::io;

const COLOR_BG: u32 = 0x0018_1818;
const COLOR_GUIDE: u32 = 0x002B_2B2B;

pub(crate) enum Damage {
    Full,
    Regions {
        panel: PanelBounds,
        progress: Option<softbuffer::Rect>,
    },
}

#[derive(Default)]
pub(crate) struct Painting {
    presentations_since_invalidation: u8,
    progress: Progress,
    presentations_since_progress: u8,
}

impl Painting {
    pub(crate) fn invalidate(&mut self) {
        self.presentations_since_invalidation = 0;
        self.presentations_since_progress = 0;
    }

    pub(crate) fn set_progress(&mut self, command: ProgressCommand) -> bool {
        if !self.progress.apply(command) {
            return false;
        }
        self.presentations_since_progress = 0;
        true
    }

    pub(crate) fn submitted(&mut self, succeeded: bool) {
        if succeeded {
            self.presentations_since_invalidation =
                self.presentations_since_invalidation.saturating_add(1);
            self.presentations_since_progress = self.presentations_since_progress.saturating_add(1);
        } else {
            self.invalidate();
        }
    }

    pub(crate) fn paint(
        &self,
        pixels: &mut [u32],
        size: (u32, u32),
        packet: &[u8; 20],
        cell_size: u32,
        buffer_age: u8,
    ) -> io::Result<Damage> {
        let (width, height) = (size.0 as usize, size.1 as usize);
        let length = width.checked_mul(height).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Target buffer dimensions overflow",
            )
        })?;
        if width == 0 || height == 0 || pixels.len() < length {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Target buffer is truncated or empty",
            ));
        }
        let pixels = &mut pixels[..length];
        // Age zero has unspecified contents. After a resize or failure, every
        // buffer older than that invalidation needs its static content rebuilt.
        // This also handles backends that preserve a nonzero age on resize.
        let full = buffer_age == 0 || buffer_age > self.presentations_since_invalidation;
        if full {
            paint_background(pixels, width, height);
        }
        // Reused buffers can still contain an older bar value. Repair each of
        // them once; unchanged bars add no pixel writes or damage on steady frames.
        let progress = if full || buffer_age > self.presentations_since_progress {
            self.progress.draw(pixels, size)
        } else {
            None
        };
        let panel = panel::draw(pixels, size.0, size.1, packet, cell_size);
        Ok(match (full, panel) {
            (false, Some(panel)) => Damage::Regions { panel, progress },
            _ => Damage::Full,
        })
    }
}

fn paint_background(pixels: &mut [u32], width: usize, height: usize) {
    pixels.fill(COLOR_BG);
    // Static movement/calibration guide; pointer position is encoded only in
    // the packet, so input never damages this area of the window.
    let x0 = width / 3;
    let y0 = (height / 3).max(height * 32 / 100);
    let x1 = (x0 + width / 3).min(width - 1);
    let y1 = (y0 + height / 3).min(height - 1);
    pixels[y0 * width + x0..=y0 * width + x1].fill(COLOR_GUIDE);
    pixels[y1 * width + x0..=y1 * width + x1].fill(COLOR_GUIDE);
    for y in y0..=y1 {
        pixels[y * width + x0] = COLOR_GUIDE;
        pixels[y * width + x1] = COLOR_GUIDE;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotating_buffers_only_repaint_the_panel_after_initialization() {
        let size = (640, 480);
        let mut buffers = [vec![0xdeadbeef; 640 * 480], vec![0xdeadbeef; 640 * 480]];
        let mut painting = Painting::default();
        for frame in 0..8 {
            let pixels = &mut buffers[frame % 2];
            let before = pixels.clone();
            let packet = [frame as u8; 20];
            let damage = painting
                .paint(pixels, size, &packet, 16, if frame < 2 { 0 } else { 2 })
                .unwrap();
            if frame < 2 {
                assert!(matches!(damage, Damage::Full));
                assert_eq!(pixels[0], COLOR_BG);
                assert_eq!(pixels[160 * 640 + 213], COLOR_GUIDE);
            } else {
                let Damage::Regions {
                    panel,
                    progress: None,
                } = damage
                else {
                    panic!("Unexpected full repaint")
                };
                let mut changed = 0;
                for (index, (&old, &new)) in before.iter().zip(pixels.iter()).enumerate() {
                    let (x, y) = (index % 640, index / 640);
                    if x >= panel.x
                        && x < panel.x + panel.width
                        && y >= panel.y
                        && y < panel.y + panel.height
                    {
                        changed += usize::from(old != new);
                    } else {
                        assert_eq!(old, new, "Static pixel changed at {x},{y}");
                    }
                }
                assert!(changed > 0);
            }
            painting.submitted(true);
        }
    }

    #[test]
    fn progress_changes_repair_each_old_buffer_once_without_full_window_repaints() {
        let size = (640, 480);
        let mut buffers = [vec![0; 640 * 480], vec![0; 640 * 480]];
        let mut painting = Painting::default();
        for pixels in &mut buffers {
            assert!(matches!(
                painting.paint(pixels, size, &[0; 20], 16, 0).unwrap(),
                Damage::Full
            ));
            painting.submitted(true);
        }
        let mut expected_progress = Progress::default();
        for key in [
            winit::keyboard::KeyCode::Digit3,
            winit::keyboard::KeyCode::KeyY,
            winit::keyboard::KeyCode::Digit9,
            winit::keyboard::KeyCode::KeyR,
            winit::keyboard::KeyCode::Digit0,
        ] {
            let progress = crate::progress::command_from_key(key).unwrap();
            expected_progress.apply(progress);
            assert!(painting.set_progress(progress));
            assert!(!painting.set_progress(progress));
            for pixels in &mut buffers {
                let before = pixels.clone();
                let damage = painting.paint(pixels, size, &[0; 20], 16, 2).unwrap();
                let Damage::Regions {
                    panel,
                    progress: Some(rect),
                } = damage
                else {
                    panic!("Progress update should damage only panel and bar");
                };
                for (index, (&old, &new)) in before.iter().zip(pixels.iter()).enumerate() {
                    let (x, y) = (index % 640, index / 640);
                    let in_panel = x >= panel.x
                        && x < panel.x + panel.width
                        && y >= panel.y
                        && y < panel.y + panel.height;
                    let in_bar = x >= rect.x as usize
                        && x < (rect.x + rect.width.get()) as usize
                        && y >= rect.y as usize
                        && y < (rect.y + rect.height.get()) as usize;
                    if !in_panel && !in_bar {
                        assert_eq!(old, new);
                    }
                }
                let mut expected = before;
                expected_progress.draw(&mut expected, size).unwrap();
                assert_eq!(*pixels, expected);
                painting.submitted(true);
            }
            for pixels in &mut buffers {
                assert!(matches!(
                    painting.paint(pixels, size, &[0; 20], 16, 2).unwrap(),
                    Damage::Regions { progress: None, .. }
                ));
                painting.submitted(true);
            }
        }
        painting.invalidate();
        assert!(matches!(
            painting
                .paint(&mut buffers[0], size, &[0; 20], 16, 2)
                .unwrap(),
            Damage::Full
        ));
    }

    #[test]
    fn resize_and_submission_failure_rebuild_every_stale_buffer() {
        let mut painting = Painting::default();
        painting.submitted(true);
        painting.submitted(true);
        for reset_is_failure in [false, true] {
            if reset_is_failure {
                painting.submitted(false);
            } else {
                painting.invalidate();
            }
            for age in [2, 2, 2, 0] {
                let mut pixels = vec![0xdeadbeef; 800 * 600];
                let expected_full = age == 0 || painting.presentations_since_invalidation < 2;
                let damage = painting
                    .paint(&mut pixels, (800, 600), &[0; 20], 16, age)
                    .unwrap();
                assert_eq!(matches!(damage, Damage::Full), expected_full);
                assert_eq!(pixels[0], if expected_full { COLOR_BG } else { 0xdeadbeef });
                painting.submitted(true);
            }
        }
    }

    #[test]
    fn invalid_buffers_are_rejected_without_writes() {
        let painting = Painting::default();
        let mut pixels = vec![0xdeadbeef; 20];
        for size in [(0, 0), (640, 480)] {
            assert!(painting.paint(&mut pixels, size, &[0; 20], 16, 0).is_err());
            assert!(pixels.iter().all(|pixel| *pixel == 0xdeadbeef));
        }
    }
}
