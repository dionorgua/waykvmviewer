//! Sparse, text-free progress display outside the captured packet panel.

use std::num::NonZeroU32;
use winit::keyboard::KeyCode;

const TRACK: u32 = 0x0035_3535;
const BORDER: u32 = 0x0070_7070;
const ACTIVE: u32 = 0x0043_A5FF;
const DONE: u32 = 0x0045_D483;

const WARNING: u32 = 0x00FF_CA28;
const WARNING_TRACK: u32 = 0x0066_5010;
const FAILED: u32 = 0x00EF_4545;

use crate::progress_control::ProgressCommand;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Status {
    #[default]
    Running,
    Warning,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Progress {
    step: u8,
    status: Status,
}

pub(crate) fn command_from_key(key: KeyCode) -> Option<ProgressCommand> {
    use KeyCode::*;
    Some(match key {
        Digit0 | Numpad0 => ProgressCommand::Step(0),
        Digit1 | Numpad1 => ProgressCommand::Step(1),
        Digit2 | Numpad2 => ProgressCommand::Step(2),
        Digit3 | Numpad3 => ProgressCommand::Step(3),
        Digit4 | Numpad4 => ProgressCommand::Step(4),
        Digit5 | Numpad5 => ProgressCommand::Step(5),
        Digit6 | Numpad6 => ProgressCommand::Step(6),
        Digit7 | Numpad7 => ProgressCommand::Step(7),
        Digit8 | Numpad8 => ProgressCommand::Step(8),
        Digit9 | Numpad9 => ProgressCommand::Step(9),
        KeyY => ProgressCommand::Warning,
        KeyR => ProgressCommand::Failed,
        _ => return None,
    })
}

impl Progress {
    pub(crate) fn apply(&mut self, command: ProgressCommand) -> bool {
        let before = *self;
        match command {
            ProgressCommand::Step(0) => *self = Self::default(),
            ProgressCommand::Step(step @ 1..=9) => self.step = step,
            ProgressCommand::Step(_) => {}
            ProgressCommand::Warning if self.status != Status::Failed => {
                self.status = Status::Warning
            }
            ProgressCommand::Warning => {}
            ProgressCommand::Failed => self.status = Status::Failed,
        }
        *self != before
    }

    pub(crate) fn draw(self, pixels: &mut [u32], size: (u32, u32)) -> Option<softbuffer::Rect> {
        let (width, height) = size;
        let length = (width as usize).checked_mul(height as usize)?;
        if pixels.len() < length {
            return None;
        }
        let bar_width = (u64::from(width) * 70 / 100) as u32;
        let bar_height = (height / 25).clamp(24, 96);
        let margin = (height / 50).max(12);
        if bar_width < 3 {
            return None;
        }
        let rect = softbuffer::Rect {
            x: (width - bar_width) / 2,
            y: height.checked_sub(margin + bar_height)?,
            width: NonZeroU32::new(bar_width)?,
            height: NonZeroU32::new(bar_height)?,
        };
        let terminal = self.status == Status::Failed || self.step == 9;
        let color = match self.status {
            Status::Failed => FAILED,
            Status::Warning => WARNING,
            Status::Running if terminal => DONE,
            Status::Running => ACTIVE,
        };
        let border = if terminal || self.status == Status::Warning {
            color
        } else {
            BORDER
        };
        let track = if self.status == Status::Warning {
            WARNING_TRACK
        } else {
            TRACK
        };
        let filled = (u64::from(bar_width - 2)
            * u64::from(if self.status == Status::Failed {
                9
            } else {
                self.step
            })
            / 9) as usize;
        for row in 0..bar_height {
            let offset = ((rect.y + row) as usize) * width as usize + rect.x as usize;
            let line = &mut pixels[offset..offset + bar_width as usize];
            line.fill(border);
            if row > 0 && row < bar_height - 1 {
                let inside = &mut line[1..bar_width as usize - 1];
                inside.fill(track);
                inside[..filled].fill(color);
            }
        }
        Some(rect)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_and_failure_latch_until_zero_and_only_failure_is_full_red() {
        let mut progress = Progress::default();
        let mut pixels = vec![0; 640 * 480];
        for (command, expected_fill, expected_track) in [
            (ProgressCommand::Step(3), ACTIVE, Some(TRACK)),
            (ProgressCommand::Warning, WARNING, Some(WARNING_TRACK)),
            (ProgressCommand::Step(6), WARNING, Some(WARNING_TRACK)),
            (ProgressCommand::Step(9), WARNING, None),
            (ProgressCommand::Failed, FAILED, None),
            (ProgressCommand::Warning, FAILED, None),
            (ProgressCommand::Step(2), FAILED, None),
            (ProgressCommand::Step(0), TRACK, None),
            (ProgressCommand::Step(9), DONE, None),
        ] {
            progress.apply(command);
            let rect = progress.draw(&mut pixels, (640, 480)).unwrap();
            let offset = ((rect.y + 1) * 640 + rect.x + 1) as usize;
            let inside = &pixels[offset..offset + rect.width.get() as usize - 2];
            assert!(inside.contains(&expected_fill));
            if let Some(track) = expected_track {
                assert!(inside.contains(&track));
            } else {
                assert!(inside.iter().all(|&pixel| pixel == expected_fill));
            }
        }
        assert_eq!(
            command_from_key(KeyCode::KeyR),
            Some(ProgressCommand::Failed)
        );
        assert_eq!(
            command_from_key(KeyCode::KeyY),
            Some(ProgressCommand::Warning)
        );
    }

    #[test]
    fn every_digit_has_a_step_and_only_nine_is_fully_green() {
        let digits = [
            KeyCode::Digit0,
            KeyCode::Digit1,
            KeyCode::Digit2,
            KeyCode::Digit3,
            KeyCode::Digit4,
            KeyCode::Digit5,
            KeyCode::Digit6,
            KeyCode::Digit7,
            KeyCode::Digit8,
            KeyCode::Digit9,
        ];
        let mut pixels = vec![0; 640 * 480];
        let mut previous_filled = 0;
        for (step, key) in digits.into_iter().enumerate() {
            let mut progress = Progress::default();
            progress.apply(command_from_key(key).unwrap());
            let rect = progress.draw(&mut pixels, (640, 480)).unwrap();
            let offset = ((rect.y + 1) * 640 + rect.x + 1) as usize;
            let inside = &pixels[offset..offset + rect.width.get() as usize - 2];
            let filled = inside
                .iter()
                .filter(|&&color| color == ACTIVE || color == DONE)
                .count();
            assert_eq!(filled, (rect.width.get() as usize - 2) * step / 9);
            assert!(filled >= previous_filled);
            if step < 9 {
                assert!(inside.contains(&TRACK));
                assert!(!pixels.contains(&DONE));
            } else {
                assert!(inside.iter().all(|&color| color == DONE));
            }
            previous_filled = filled;
        }
        assert_eq!(
            command_from_key(KeyCode::Numpad9),
            Some(ProgressCommand::Step(9))
        );
        assert_eq!(command_from_key(KeyCode::KeyA), None);
        assert_eq!(command_from_key(KeyCode::Space), None);
    }

    #[test]
    fn bounds_stay_outside_the_panel_and_invalid_buffers_are_untouched() {
        for size in [(640, 480), (1920, 1080), (3840, 2160)] {
            let mut pixels = vec![0; size.0 as usize * size.1 as usize];
            let rect = Progress {
                step: 9,
                ..Progress::default()
            }
            .draw(&mut pixels, size)
            .unwrap();
            let panel =
                crate::panel::layout(size.0, size.1, crate::panel::DEFAULT_CELL_SIZE).unwrap();
            assert!(rect.y as usize >= panel.y + panel.height);
            assert!(rect.x + rect.width.get() <= size.0);
            assert!(rect.y + rect.height.get() <= size.1);
            assert_eq!(rect.width.get(), size.0 * 70 / 100);
            assert_eq!(rect.height.get(), (size.1 / 25).clamp(24, 96));
        }
        let mut pixels = vec![0x123456; 20];
        for size in [(0, 0), (640, 480), (4, 4)] {
            assert!(
                Progress {
                    step: 9,
                    ..Progress::default()
                }
                .draw(&mut pixels, size)
                .is_none()
            );
            assert!(pixels.iter().all(|&pixel| pixel == 0x123456));
        }
    }
}
