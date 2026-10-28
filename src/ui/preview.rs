//! Temporary sample data, separate from rendering and future UI control logic.

use super::text::{Span, Tone};

pub(super) fn status(source: &str, clock: &str, video: Tone) -> [Vec<Span>; 3] {
    use Tone::{Text, Unsupported};
    [
        // Reserved for transient notifications; an empty row takes no space.
        vec![],
        vec![
            Span::field(source, 16, Text),
            Span::text(" | "),
            Span::field("[VIDEO]", 7, video),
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
        // Leave this row empty to hide the optional details line.
        vec![
            Span::text(clock),
            Span::text(" | "),
            Span::field("Mouse:    -,    -", 17, Unsupported),
            Span::text(" | "),
            Span::field("Keys: --", 8, Unsupported),
        ],
    ]
}
