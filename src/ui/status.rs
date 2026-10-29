//! Text and colors for application-provided status.

use super::text::{Span, Tone};
use crate::application::ui_status::{SourceStatus, UiStatus, VideoProblem, VideoStatus};

pub(super) fn lines(status: &UiStatus) -> [Vec<Span>; 3] {
    use Tone::{Text, Unsupported};
    [
        // Reserved for transient notifications; an empty row takes no space.
        vec![],
        vec![
            Span::field(&source_mode(&status.source), 16, Text),
            Span::text(" | "),
            Span::field("[VIDEO]", 7, video_tone(status.video)),
            Span::text(" "),
            Span::field("[HOST]", 6, Unsupported),
            Span::text(" "),
            Span::field("[TARGET]", 8, Unsupported),
            Span::text(" | "),
            Span::field("[USB3]", 6, Unsupported),
            Span::text(" "),
            Span::field("[ABS]", 5, Unsupported),
            Span::text(" | "),
            Span::field("[CAPS] [NUM] [SCR]", 18, Unsupported),
        ],
        vec![
            Span::text(clock(&status.source)),
            Span::text(" | "),
            Span::field("Mouse:    -,    -", 17, Unsupported),
            Span::text(" | "),
            Span::field("Keys: --", 8, Unsupported),
        ],
    ]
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
}
