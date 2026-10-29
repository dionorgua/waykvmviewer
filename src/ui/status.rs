//! Text and colors for application-provided status.

use super::text::{Span, Tone};
use crate::application::ui_status::{
    KeyboardStatus, SourceStatus, UiStatus, VideoProblem, VideoStatus,
};
use crate::hid_key::HidKey;

pub(super) fn lines(status: &UiStatus) -> [Vec<Span>; 3] {
    use Tone::{Text, Unsupported};
    let mode = Span::text(source_mode(&status.source));
    let indicators = vec![
        Span::field("[VIDEO]", 7, video_tone(status.video)),
        Span::text(" "),
        Span::field("[HOST]", 6, Unsupported),
        Span::text(" "),
        Span::field("[TARGET]", 8, Unsupported),
        Span::text(" "),
        Span::field("[USB3]", 6, Unsupported),
        Span::text(" "),
        Span::field("[ABS]", 5, Unsupported),
    ];
    let locks = Span::field("[CAPS] [NUM] [SCR]", 18, Unsupported);
    let mut details = vec![
        Span::field(&clock(&status.source), 10, Text),
        Span::text(" | "),
        Span::field("Mouse:    -,    -", 17, Unsupported),
        Span::text(" | "),
        Span::colored(
            keys(&status.keyboard),
            if status.keyboard == KeyboardStatus::Unsupported {
                Unsupported
            } else {
                Text
            },
        ),
    ];
    let indicator_width = row_width(&indicators);
    // Keep pipes beside the side groups; center indicators between the pipes.
    // Longer key lists grow both rows together without clipping their text.
    let width =
        row_width(&details).max(2 * mode.columns().max(locks.columns()) + indicator_width + 6);
    let spare = width - mode.columns() - locks.columns() - indicator_width - 4;
    let left_padding = spare / 2;
    let mut summary = vec![mode, Span::text(format!(" |{}", " ".repeat(left_padding)))];
    summary.extend(indicators);
    summary.push(Span::text(format!(
        "{}| ",
        " ".repeat(spare - left_padding)
    )));
    summary.push(locks);
    details.push(Span::text(" ".repeat(width - row_width(&details))));
    // Reserved for transient notifications; an empty row takes no space.
    [vec![], summary, details]
}

fn row_width(row: &[Span]) -> usize {
    row.iter().map(Span::columns).sum()
}

fn keys(status: &KeyboardStatus) -> String {
    let KeyboardStatus::Focused(held) = status else {
        return "Keys: --".into();
    };
    if held.is_empty() {
        return "Keys: --".into();
    }
    let mut text = String::from("Keys:");
    for key in held {
        use std::fmt::Write;
        let _ = match key {
            HidKey::LeftCtrl => write!(text, " LCtrl"),
            HidKey::RightCtrl => write!(text, " RCtrl"),
            HidKey::LeftShift => write!(text, " LShift"),
            HidKey::RightShift => write!(text, " RShift"),
            HidKey::LeftAlt => write!(text, " LAlt"),
            HidKey::RightAlt => write!(text, " RAlt"),
            HidKey::LeftMeta => write!(text, " LMeta"),
            HidKey::RightMeta => write!(text, " RMeta"),
            HidKey::Digit0 => write!(text, " 0"),
            HidKey::Digit1 => write!(text, " 1"),
            HidKey::Digit2 => write!(text, " 2"),
            HidKey::Digit3 => write!(text, " 3"),
            HidKey::Digit4 => write!(text, " 4"),
            HidKey::Digit5 => write!(text, " 5"),
            HidKey::Digit6 => write!(text, " 6"),
            HidKey::Digit7 => write!(text, " 7"),
            HidKey::Digit8 => write!(text, " 8"),
            HidKey::Digit9 => write!(text, " 9"),
            _ => write!(text, " {key:?}"),
        };
    }
    text
}

pub(super) fn video_tone(status: VideoStatus) -> Tone {
    match status {
        VideoStatus::Receiving => Tone::Good,
        VideoStatus::NoSignal | VideoStatus::WaitingForFrames => Tone::Attention,
        VideoStatus::Unavailable | VideoStatus::Unknown => Tone::Unavailable,
        VideoStatus::Unsupported => Tone::Unsupported,
    }
}

pub(super) fn problem_text(problem: VideoProblem) -> &'static str {
    match problem {
        VideoProblem::NoSignal => "No signal",
        VideoProblem::CaptureUnavailable => "Capture unavailable",
    }
}

fn source_mode(source: &SourceStatus) -> String {
    let (width, height, fps) = match *source {
        SourceStatus::Unavailable | SourceStatus::NoSignal => return "----x---- --.--".into(),
        SourceStatus::Available {
            width, height, fps, ..
        } => (width, height, fps),
    };
    let dimensions = if width != 0 && height != 0 {
        format!("{width}x{height}")
    } else {
        "----x----".into()
    };
    format!("{dimensions} {}", rate(fps))
}

fn rate(value: f32) -> String {
    if value.is_finite() && value > 0.0 {
        format!("{value:.2}")
    } else {
        "--.--".into()
    }
}

fn clock(source: &SourceStatus) -> String {
    let clock = match *source {
        SourceStatus::Available {
            pixel_clock_mhz, ..
        } => pixel_clock_mhz,
        SourceStatus::Unavailable | SourceStatus::NoSignal => 0.0,
    };
    format!("{} MHz", rate(clock))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source() -> SourceStatus {
        SourceStatus::Available {
            width: 3840,
            height: 2160,
            fps: 120.0,
            pixel_clock_mhz: 594.0,
        }
    }

    #[test]
    fn semantic_video_states_map_to_the_existing_colors() {
        for (status, tone) in [
            (VideoStatus::Receiving, Tone::Good),
            (VideoStatus::NoSignal, Tone::Attention),
            (VideoStatus::WaitingForFrames, Tone::Attention),
            (VideoStatus::Unavailable, Tone::Unavailable),
            (VideoStatus::Unknown, Tone::Unavailable),
            (VideoStatus::Unsupported, Tone::Unsupported),
        ] {
            assert!(video_tone(status) == tone);
        }
    }

    #[test]
    fn formats_values_placeholders_and_problem_messages() {
        assert_eq!(source_mode(&source()), "3840x2160 120.00");
        assert_eq!(clock(&source()), "594.00 MHz");
        assert_eq!(source_mode(&SourceStatus::Unavailable), "----x---- --.--");
        assert_eq!(clock(&SourceStatus::Unavailable), "--.-- MHz");
        assert_eq!(source_mode(&SourceStatus::NoSignal), "----x---- --.--");
        assert_eq!(clock(&SourceStatus::NoSignal), "--.-- MHz");
        assert_eq!(problem_text(VideoProblem::NoSignal), "No signal");
        assert_eq!(
            problem_text(VideoProblem::CaptureUnavailable),
            "Capture unavailable"
        );
    }

    #[test]
    fn unavailable_fields_are_independent_and_never_displayed_as_zero() {
        for invalid in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            let source = SourceStatus::Available {
                width: 3840,
                height: 2160,
                fps: invalid,
                pixel_clock_mhz: 594.0,
            };
            assert_eq!(source_mode(&source), "3840x2160 --.--");
            assert_eq!(clock(&source), "594.00 MHz");
        }
        let source = SourceStatus::Available {
            width: 0,
            height: 2160,
            fps: 120.0,
            pixel_clock_mhz: 0.0,
        };
        assert_eq!(source_mode(&source), "----x---- 120.00");
        assert_eq!(clock(&source), "--.-- MHz");
    }

    #[test]
    fn status_changes_only_affect_the_relevant_text_and_color() {
        let mut status = UiStatus {
            video: VideoStatus::Receiving,
            video_problem: None,
            source: source(),
            keyboard: KeyboardStatus::Unsupported,
        };
        let green = lines(&status);
        status.video = VideoStatus::WaitingForFrames;
        let yellow = lines(&status);
        assert!(green != yellow);
        assert!(green[0].is_empty() && yellow[0].is_empty());
        assert!(green[2] == yellow[2]);
        status.source = SourceStatus::Unavailable;
        assert!(yellow[2] != lines(&status)[2]);
        status.source = SourceStatus::Available {
            width: 1920,
            height: 1080,
            fps: 59.9801,
            pixel_clock_mhz: 148.5,
        };
        let before = lines(&status);
        status.source = SourceStatus::Available {
            width: 1920,
            height: 1080,
            fps: 59.9802,
            pixel_clock_mhz: 148.5,
        };
        assert!(before == lines(&status));
    }

    #[test]
    fn keyboard_status_shows_full_names_and_all_held_keys() {
        use crate::hid_key::HidKey;
        assert_eq!(keys(&KeyboardStatus::Unsupported), "Keys: --");
        assert_eq!(keys(&KeyboardStatus::Unfocused), "Keys: --");
        assert_eq!(keys(&KeyboardStatus::Focused(vec![])), "Keys: --");
        assert_eq!(
            keys(&KeyboardStatus::Focused(vec![HidKey::LeftCtrl, HidKey::A])),
            "Keys: LCtrl A"
        );
        let keys_down = vec![
            HidKey::A,
            HidKey::B,
            HidKey::C,
            HidKey::D,
            HidKey::E,
            HidKey::F,
            HidKey::G,
            HidKey::H,
            HidKey::I,
        ];
        let mut status = UiStatus {
            keyboard: KeyboardStatus::Focused(keys_down),
            ..UiStatus::default()
        };
        let expected = "Keys: A B C D E F G H I";
        assert_eq!(keys(&status.keyboard), expected);
        assert!(lines(&status)[2].contains(&Span::colored(expected, Tone::Text)));
        status.keyboard = KeyboardStatus::Focused(vec![HidKey::LeftShift, HidKey::RightCtrl]);
        assert!(lines(&status)[2].contains(&Span::colored("Keys: LShift RCtrl", Tone::Text)));
        status.keyboard = KeyboardStatus::Focused(vec![
            HidKey::Digit1,
            HidKey::Digit2,
            HidKey::Digit3,
            HidKey::Digit4,
            HidKey::Digit5,
            HidKey::Digit6,
            HidKey::Digit7,
            HidKey::Digit8,
            HidKey::Digit9,
            HidKey::Digit0,
        ]);
        assert_eq!(keys(&status.keyboard), "Keys: 1 2 3 4 5 6 7 8 9 0");
        let short_rows = lines(&status);
        assert_eq!(row_width(&short_rows[1]), row_width(&short_rows[2]));
        status.keyboard = KeyboardStatus::Focused(vec![
            HidKey::LeftCtrl,
            HidKey::RightCtrl,
            HidKey::LeftShift,
            HidKey::RightShift,
            HidKey::LeftAlt,
            HidKey::RightAlt,
            HidKey::LeftMeta,
            HidKey::RightMeta,
        ]);
        let long_rows = lines(&status);
        assert_eq!(row_width(&long_rows[1]), row_width(&long_rows[2]));
        assert!(long_rows[2].contains(&Span::colored(keys(&status.keyboard), Tone::Text)));
    }
}
