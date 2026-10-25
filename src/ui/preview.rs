//! Temporary sample data, separate from rendering and future UI control logic.

use super::{
    menu::{Menu, MenuEntry},
    text::{Span, Tone},
};

pub(super) fn status() -> [Vec<Span>; 3] {
    use Tone::{Attention, Good, Text, Unavailable};
    [
        vec![Span::text("UI preview - example data")],
        vec![
            Span::field("1920x1080 59.98", 15, Text),
            Span::text(" | "),
            Span::field("[VIDEO]", 7, Good),
            Span::text(" "),
            Span::field("[HOST]", 6, Attention),
            Span::text(" "),
            Span::field("[TARGET]", 8, Unavailable),
            Span::text(" | "),
            Span::field("[USB3]", 6, Good),
            Span::text(" "),
            Span::field("[ABS]", 5, Text),
            Span::text(" | "),
            Span::text("[CAPS] [NUM] [SCR]"),
        ],
        // Leave this row empty to hide the optional details line.
        vec![Span::text(format!(
            "148.50 MHz | Mouse: {:>4}, {:>4} | Keys: LCtrl + LShift + A",
            960, 540,
        ))],
    ]
}

pub(super) fn menu() -> Menu {
    Menu {
        title: "Menu".into(),
        entries: vec![
            MenuEntry {
                key: "F".into(),
                label: "Fullscreen".into(),
            },
            MenuEntry {
                key: "M".into(),
                label: "Mouse mode".into(),
            },
            MenuEntry {
                key: "A".into(),
                label: "Advanced...".into(),
            },
        ],
    }
}
