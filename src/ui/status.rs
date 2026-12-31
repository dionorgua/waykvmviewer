//! Text and colors for application-provided status.

use super::text::{Span, Tone};
use crate::application::{
    app_layout::AppLayout,
    ui_status::{
        AudioStatus, HostStatus, InputMode, InputModeStatus, KeyboardLedsStatus, KeyboardStatus,
        MouseStatus, ScalerConnection, ScalerStatus, SourceStatus, TargetStatus, UiStatus,
        UsbGeneration, UsbStatus, VideoProblem, VideoStatus,
    },
};
#[cfg(test)]
use crate::hid_key::HidKey;

pub(super) fn lines(status: &UiStatus, app_layout: &AppLayout) -> [Vec<Span>; 3] {
    if !status.osd.visible {
        return [vec![], vec![], vec![]];
    }
    use Tone::{Text, Unsupported};
    let mode = Span::text(source_mode(&status.source));
    let mut indicators = vec![
        Span::field("[VIDEO]", 7, video_tone(status.video)),
        Span::text(" "),
        Span::field("[HOST]", 6, host_tone(status.host)),
        Span::text(" "),
    ];
    if let Some(scaler) = &status.scaler {
        indicators.extend([scaler_indicator(scaler), Span::text(" ")]);
    }
    indicators.push(Span::field(
        "[TARGET]",
        8,
        if status.input_suspended && status.target == TargetStatus::ReportedPresent {
            Unsupported
        } else {
            target_tone(status.target)
        },
    ));
    if let Some(audio) = status.audio {
        indicators.extend([Span::text(" "), audio_indicator(audio)]);
    }
    if let Some(usb) = usb_indicator(status.usb) {
        indicators.extend([Span::text(" "), usb]);
    }
    let mut locks = Vec::new();
    if status.jiggler_enabled {
        locks.extend([Span::field("[JIGGLE]", 8, Tone::Good), Span::text(" ")]);
    }
    locks.extend([input_mode_indicator(status.input_mode), Span::text(" ")]);
    locks.extend(lock_indicators(status.keyboard_leds));
    let locks_width = row_width(&locks);
    let mut details = Vec::new();
    if status.osd.show_details {
        details.push(Span::field(
            &capture_rate(status.capture_fps_hundredths),
            11,
            if status.capture_fps_hundredths.is_some() {
                Text
            } else {
                Unsupported
            },
        ));
        if status.scaler.is_none() {
            details.extend([
                Span::text(" | "),
                Span::field(&clock(&status.source), 10, Text),
            ]);
        }
        details.extend([
            Span::text(" | "),
            Span::field(
                &mouse(status.mouse),
                17,
                if status.mouse == MouseStatus::Unsupported {
                    Unsupported
                } else {
                    Text
                },
            ),
            Span::text(" | "),
            Span::colored(
                keys(&status.keyboard, app_layout),
                if status.keyboard == KeyboardStatus::Unsupported {
                    Unsupported
                } else {
                    Text
                },
            ),
        ]);
    }
    let indicator_width = row_width(&indicators);
    // Keep pipes beside the side groups; center indicators between the pipes.
    // Longer key lists grow both rows together without clipping their text.
    let width = row_width(&details)
        .max(2 * mode.columns().max(locks_width) + indicator_width + 6)
        .max(
            status
                .osd
                .message
                .as_ref()
                .map_or(0, |message| message.chars().count()),
        );
    let spare = width - mode.columns() - locks_width - indicator_width - 4;
    let left_padding = spare / 2;
    let mut summary = vec![mode, Span::text(format!(" |{}", " ".repeat(left_padding)))];
    summary.extend(indicators);
    summary.push(Span::text(format!(
        "{}| ",
        " ".repeat(spare - left_padding)
    )));
    summary.extend(locks);
    if status.osd.show_details {
        details.push(Span::text(" ".repeat(width - row_width(&details))));
    }
    let notification = status
        .osd
        .message
        .as_ref()
        .map_or_else(Vec::new, |message| {
            vec![Span::text(format!("{message:^width$}"))]
        });
    [notification, summary, details]
}

fn scaler_indicator(status: &ScalerStatus) -> Span {
    let (connection, input) = status.indicator();
    let tone = match connection {
        ScalerConnection::Ready => Tone::Good,
        ScalerConnection::Degraded => Tone::Attention,
        ScalerConnection::Connecting | ScalerConnection::Disconnected => Tone::Unavailable,
    };
    let label = match input {
        Some(input) => format!("[SCALER:{input}]"),
        None => "[SCALER]".into(),
    };
    Span::colored(label, tone)
}

fn input_mode_indicator(status: InputModeStatus) -> Span {
    let (mode, tone) = match status {
        InputModeStatus::Unavailable(mode) => (mode, Tone::Unsupported),
        InputModeStatus::Available(InputMode::Absolute) => (InputMode::Absolute, Tone::Text),
        InputModeStatus::Available(InputMode::Relative) => (InputMode::Relative, Tone::Good),
    };
    let label = match mode {
        InputMode::Absolute => "[ABS]",
        InputMode::Relative => "[REL]",
    };
    Span::field(label, 5, tone)
}

fn lock_indicators(status: KeyboardLedsStatus) -> Vec<Span> {
    let active_tone = |active| if active { Tone::Good } else { Tone::Text };
    let tones = match status {
        KeyboardLedsStatus::Available(leds) => [
            active_tone(leds.caps_lock),
            active_tone(leds.num_lock),
            active_tone(leds.scroll_lock),
        ],
        KeyboardLedsStatus::Unsupported | KeyboardLedsStatus::Unavailable => [Tone::Unsupported; 3],
    };
    vec![
        Span::field("[CAPS]", 6, tones[0]),
        Span::text(" "),
        Span::field("[NUM]", 5, tones[1]),
        Span::text(" "),
        Span::field("[SCR]", 5, tones[2]),
    ]
}

fn row_width(row: &[Span]) -> usize {
    row.iter().map(Span::columns).sum()
}

fn capture_rate(fps_hundredths: Option<u32>) -> String {
    fps_hundredths.map_or_else(
        || "FPS:  --.--".into(),
        |fps| format!("FPS: {:6.2}", f64::from(fps) / 100.0),
    )
}

fn keys(status: &KeyboardStatus, app_layout: &AppLayout) -> String {
    let KeyboardStatus::Focused(held) = status else {
        return "Keys: --".into();
    };
    if held.is_empty() {
        return "Keys: --".into();
    }
    let labels: Vec<_> = held
        .iter()
        .map(|&key| {
            app_layout
                .base_label(key)
                .map_or_else(|| key.name().to_owned(), String::from)
        })
        .collect();
    format!("Keys: {}", labels.join(" "))
}

fn mouse(status: MouseStatus) -> String {
    match status {
        MouseStatus::Absolute { x, y } => format!("Mouse: {x:4},{y:4}"),
        MouseStatus::Unavailable | MouseStatus::Unsupported => "Mouse:    -,    -".into(),
    }
}

fn usb_label(generation: UsbGeneration) -> &'static str {
    match generation {
        UsbGeneration::Usb2 => "[USB2]",
        UsbGeneration::Usb3 => "[USB3]",
    }
}

fn usb_indicator(status: UsbStatus) -> Option<Span> {
    let (label, tone) = match status {
        UsbStatus::Sufficient(_) | UsbStatus::Unknown | UsbStatus::Unsupported => return None,
        UsbStatus::BelowPreferred(generation) => (usb_label(generation), Tone::Attention),
        UsbStatus::Unavailable => ("[USB]", Tone::Unavailable),
    };
    Some(Span::field(label, 6, tone))
}

fn audio_indicator(status: AudioStatus) -> Span {
    let tone = match status {
        AudioStatus::Playing => Tone::Good,
        AudioStatus::Waiting => Tone::Attention,
        AudioStatus::Unavailable => Tone::Unavailable,
        AudioStatus::Paused => Tone::Unsupported,
    };
    Span::field("[AUDIO]", 7, tone)
}

fn host_tone(status: HostStatus) -> Tone {
    match status {
        HostStatus::Connected => Tone::Good,
        HostStatus::Muted => Tone::Attention,
        HostStatus::Unavailable => Tone::Unavailable,
        HostStatus::Unsupported => Tone::Unsupported,
    }
}

fn target_tone(status: TargetStatus) -> Tone {
    match status {
        TargetStatus::ReportedPresent => Tone::Good,
        TargetStatus::Unavailable => Tone::Unavailable,
        TargetStatus::Unsupported => Tone::Unsupported,
    }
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
        VideoProblem::NoSignal => "No video signal",
        VideoProblem::NoFrames => "No video frames",
        VideoProblem::ScalerOutputMissing => "No video signal from scaler",
        VideoProblem::CaptureUnavailable => "Waiting for capture device",
        VideoProblem::NoMatchingMode => "No matching capture mode",
        VideoProblem::PlaybackFailed => "Video playback failed",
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
    fn status_with_details() -> UiStatus {
        let mut status = UiStatus::default();
        status.osd.show_details = true;
        status
    }

    use super::*;

    fn lines(status: &UiStatus) -> [Vec<Span>; 3] {
        super::lines(status, &AppLayout::us())
    }

    fn keys(status: &KeyboardStatus) -> String {
        super::keys(status, &AppLayout::us())
    }

    #[test]
    fn held_keys_use_app_layout_base_labels_with_name_fallback() {
        use crate::{
            application::app_layout::{self, AppLayoutChoice},
            text_input::local_test_keymap,
        };
        let keymap = local_test_keymap("de", "", "");
        let layout = app_layout::select(
            &keymap,
            AppLayoutChoice::Auto,
            &app_layout::required_characters(None),
        )
        .unwrap()
        .layout;

        // QWERTZ: physical Y is the base-level `z`; modifiers keep their names.
        assert_eq!(
            super::keys(
                &KeyboardStatus::Focused(vec![HidKey::Y, HidKey::LeftShift]),
                &layout,
            ),
            "Keys: z LShift"
        );
        let status = UiStatus {
            keyboard: KeyboardStatus::Focused(vec![HidKey::Y]),
            ..status_with_details()
        };
        assert!(super::lines(&status, &layout)[2].contains(&Span::colored("Keys: z", Tone::Text)));

        // The built-in fallback uses US base-level labels.
        assert_eq!(
            super::keys(&KeyboardStatus::Focused(vec![HidKey::Y]), &AppLayout::us()),
            "Keys: y"
        );
    }

    #[test]
    fn audio_led_uses_green_yellow_red_and_is_hidden_when_absent() {
        let mut status = UiStatus::default();
        assert!(
            !lines(&status)[1]
                .iter()
                .any(|span| *span == Span::text("[AUDIO]"))
        );

        for (audio, tone) in [
            (AudioStatus::Playing, Tone::Good),
            (AudioStatus::Waiting, Tone::Attention),
            (AudioStatus::Unavailable, Tone::Unavailable),
            (AudioStatus::Paused, Tone::Unsupported),
        ] {
            status.audio = Some(audio);
            assert!(
                lines(&status)[1]
                    .iter()
                    .any(|span| *span == Span::field("[AUDIO]", 7, tone))
            );
        }
    }

    #[test]
    fn scaler_led_sits_between_host_and_target_without_changing_source_text() {
        let mut status = UiStatus {
            source: source(),
            ..UiStatus::default()
        };
        assert!(
            !lines(&status)[1]
                .iter()
                .any(|span| span == &Span::colored("[SCALER:HDMI]", Tone::Good))
        );
        for (connection, tone) in [
            (ScalerConnection::Ready, Tone::Good),
            (ScalerConnection::Connecting, Tone::Unavailable),
            (ScalerConnection::Degraded, Tone::Attention),
            (ScalerConnection::Disconnected, Tone::Unavailable),
        ] {
            for (input, label) in [
                (Some("HDMI"), "[SCALER:HDMI]"),
                (Some("RGB/R-Y,Y,B-Y"), "[SCALER:RGB]"),
                (Some("VIDEO"), "[SCALER:VIDEO]"),
                (None, "[SCALER]"),
                (Some("Input 4"), "[SCALER:4]"),
                (Some("DisplayPort"), "[SCALER:DisplayPort]"),
            ] {
                let label = match connection {
                    ScalerConnection::Connecting | ScalerConnection::Disconnected => "[SCALER]",
                    _ => label,
                };
                status.scaler = Some(ScalerStatus {
                    connection,
                    model: "DSC 301 HD".into(),
                    input: input.map(str::to_owned),
                });
                let summary = &lines(&status)[1];
                assert!(summary.contains(&Span::colored(label, tone)));
                assert!(summary.first() == Some(&Span::text(source_mode(&status.source))));
                let position =
                    |span: Span| summary.iter().position(|entry| entry == &span).unwrap();
                let host = position(Span::field("[HOST]", 6, host_tone(status.host)));
                let scaler = position(Span::colored(label, tone));
                let target = position(Span::field("[TARGET]", 8, target_tone(status.target)));
                assert_eq!(scaler, host + 2);
                assert_eq!(target, scaler + 2);
            }
        }
        assert_eq!(
            problem_text(VideoProblem::ScalerOutputMissing),
            "No video signal from scaler"
        );
    }

    #[test]
    fn usb_indicator_is_hidden_when_sufficient_or_unknown_and_shows_issues() {
        use UsbGeneration::{Usb2, Usb3};
        for status in [
            UsbStatus::Sufficient(Usb3),
            UsbStatus::Sufficient(Usb2),
            UsbStatus::Unknown,
            UsbStatus::Unsupported,
        ] {
            assert!(usb_indicator(status).is_none(), "{status:?}");
        }
        for (status, label, tone) in [
            (UsbStatus::BelowPreferred(Usb2), "[USB2]", Tone::Attention),
            (UsbStatus::BelowPreferred(Usb3), "[USB3]", Tone::Attention),
            (UsbStatus::Unavailable, "[USB]", Tone::Unavailable),
        ] {
            let span = usb_indicator(status).expect("issue indicator present");
            assert!(span == Span::field(label, 6, tone), "{status:?}");
            assert_eq!(span.columns(), 6);
            for video in [
                VideoStatus::Unavailable,
                VideoStatus::NoSignal,
                VideoStatus::Receiving,
            ] {
                let presentation = UiStatus {
                    video,
                    usb: status,
                    ..status_with_details()
                };
                assert!(
                    lines(&presentation)[1].contains(&span),
                    "{status:?}, {video:?}"
                );
            }
        }
        for generation in [Usb2, Usb3] {
            let ok = UiStatus {
                usb: UsbStatus::Sufficient(generation),
                ..status_with_details()
            };
            let row = &lines(&ok)[1];
            assert!(!row.contains(&Span::field("[USB3]", 6, Tone::Good)));
            assert!(!row.contains(&Span::field("[USB2]", 6, Tone::Good)));
        }
    }

    fn source() -> SourceStatus {
        SourceStatus::Available {
            width: 3840,
            height: 2160,
            fps: 120.0,
            pixel_clock_mhz: 594.0,
        }
    }

    #[test]
    fn measured_fps_is_on_the_detail_line_with_stable_placeholder_width() {
        for (rate, expected) in [
            (None, "FPS:  --.--"),
            (Some(0), "FPS:   0.00"),
            (Some(5994), "FPS:  59.94"),
            (Some(12000), "FPS: 120.00"),
        ] {
            let status = UiStatus {
                capture_fps_hundredths: rate,
                ..status_with_details()
            };
            let rows = lines(&status);
            let tone = if rate.is_some() {
                Tone::Text
            } else {
                Tone::Unsupported
            };
            assert!(rows[2].contains(&Span::field(expected, 11, tone)));
            assert_eq!(row_width(&rows[1]), row_width(&rows[2]));
        }
    }

    #[test]
    fn scaler_details_omit_pixel_clock_without_losing_other_fields() {
        let mut status = UiStatus {
            source: source(),
            capture_fps_hundredths: Some(5994),
            ..status_with_details()
        };
        assert!(lines(&status)[2].contains(&Span::field("594.00 MHz", 10, Tone::Text)));
        status.scaler = Some(ScalerStatus {
            connection: ScalerConnection::Ready,
            model: "DSC 301 HD".into(),
            input: Some("HDMI".into()),
        });
        for source in [source(), SourceStatus::Unavailable, SourceStatus::NoSignal] {
            status.source = source;
            let rows = lines(&status);
            let details = &rows[2];
            assert!(!details.contains(&Span::field(&clock(&source), 10, Tone::Text)));
            assert!(details.contains(&Span::field("FPS:  59.94", 11, Tone::Text)));
            assert!(details.contains(&Span::field(&mouse(status.mouse), 17, Tone::Unsupported,)));
            assert!(details.contains(&Span::colored(keys(&status.keyboard), Tone::Unsupported)));
            assert_eq!(
                details
                    .iter()
                    .filter(|span| **span == Span::text(" | "))
                    .count(),
                2
            );
            assert_eq!(row_width(&rows[1]), row_width(details));
        }
        status.osd.show_details = false;
        assert!(lines(&status)[2].is_empty());
        assert!(lines(&status)[1].contains(&Span::colored("[SCALER:HDMI]", Tone::Good)));
    }

    #[test]
    fn mode_precedes_lock_leds_with_fixed_width_and_availability_colors() {
        let mut width = None;
        for (mode, label, tone) in [
            (
                InputModeStatus::Available(InputMode::Absolute),
                "[ABS]",
                Tone::Text,
            ),
            (
                InputModeStatus::Available(InputMode::Relative),
                "[REL]",
                Tone::Good,
            ),
            (
                InputModeStatus::Unavailable(InputMode::Absolute),
                "[ABS]",
                Tone::Unsupported,
            ),
            (
                InputModeStatus::Unavailable(InputMode::Relative),
                "[REL]",
                Tone::Unsupported,
            ),
        ] {
            let status = UiStatus {
                input_mode: mode,
                ..status_with_details()
            };
            let rows = lines(&status);
            let mut group = vec![Span::field(label, 5, tone), Span::text(" ")];
            group.extend(lock_indicators(status.keyboard_leds));
            assert!(rows[1].ends_with(&group));
            let current_width = row_width(&rows[1]);
            assert_eq!(*width.get_or_insert(current_width), current_width);
            assert_eq!(current_width, row_width(&rows[2]));
        }
    }

    #[test]
    fn suspended_target_is_gray_but_disconnection_stays_red() {
        for (target, tone, suspended_tone) in [
            (TargetStatus::ReportedPresent, Tone::Good, Tone::Unsupported),
            (
                TargetStatus::Unavailable,
                Tone::Unavailable,
                Tone::Unavailable,
            ),
            (
                TargetStatus::Unsupported,
                Tone::Unsupported,
                Tone::Unsupported,
            ),
        ] {
            let mut status = UiStatus {
                target,
                host: HostStatus::Connected,
                ..UiStatus::default()
            };
            for suspended in [false, true, false] {
                status.input_suspended = suspended;
                let summary = &lines(&status)[1];
                let expected = if suspended { suspended_tone } else { tone };
                assert!(summary.contains(&Span::field("[TARGET]", 8, expected)));
                assert!(summary.contains(&Span::field("[HOST]", 6, Tone::Good)));
                assert_eq!(status.target, target);
            }
        }
    }

    #[test]
    fn suspension_keeps_status_layout_without_a_mute_badge() {
        let mut status = status_with_details();
        let badge = Span::field("[MUTE]", 6, Tone::Attention);
        let unmuted = lines(&status);
        assert!(!unmuted[1].contains(&badge));
        status.input_suspended = true;
        let muted = lines(&status);
        assert!(!muted[1].contains(&badge));
        assert_eq!(row_width(&muted[1]), row_width(&unmuted[1]));
        let mut locks = vec![input_mode_indicator(status.input_mode), Span::text(" ")];
        locks.extend(lock_indicators(status.keyboard_leds));
        assert!(muted[1].ends_with(&locks));
        assert_eq!(row_width(&muted[1]), row_width(&muted[2]));
        status.input_suspended = false;
        assert!(lines(&status) == unmuted);
    }

    #[test]
    fn jiggler_badge_is_conditional_green_and_visible_while_input_is_suspended() {
        let mut status = status_with_details();
        let badge = Span::field("[JIGGLE]", 8, Tone::Good);
        let disabled = lines(&status);
        assert!(!disabled[1].contains(&badge));
        status.jiggler_enabled = true;
        status.input_suspended = true;
        let active = lines(&status);
        let position = active[1].iter().position(|span| span == &badge).unwrap();
        assert!(active[1][position + 2] == input_mode_indicator(status.input_mode));
        assert_eq!(row_width(&active[1]), row_width(&active[2]));
        status.jiggler_enabled = false;
        status.input_suspended = false;
        assert!(lines(&status) == disabled);
        status.jiggler_enabled = true;
        status.osd.visible = false;
        assert!(lines(&status).iter().all(Vec::is_empty));
    }

    #[test]
    fn absolute_mouse_coordinates_keep_the_placeholder_width() {
        assert_eq!(
            mouse(MouseStatus::Absolute { x: 0, y: 0 }),
            "Mouse:    0,   0"
        );
        assert_eq!(
            mouse(MouseStatus::Absolute { x: 3839, y: 2159 }),
            "Mouse: 3839,2159"
        );
        let mut status = UiStatus {
            mouse: MouseStatus::Unavailable,
            ..status_with_details()
        };
        let unavailable = lines(&status);
        status.mouse = MouseStatus::Absolute { x: 3839, y: 2159 };
        let positioned = lines(&status);
        assert_eq!(row_width(&unavailable[2]), row_width(&positioned[2]));
        assert!(positioned[2].contains(&Span::field("Mouse: 3839,2159", 17, Tone::Text)));
    }

    #[test]
    fn hid_indicators_change_color_without_changing_text_or_layout() {
        let mut status = status_with_details();
        let unsupported = lines(&status);
        assert!(unsupported[1].contains(&Span::field("[HOST]", 6, Tone::Unsupported)));
        assert!(unsupported[1].contains(&Span::field("[TARGET]", 8, Tone::Unsupported)));
        status.host = HostStatus::Muted;
        status.target = TargetStatus::ReportedPresent;
        let connected = lines(&status);
        assert!(connected[1].contains(&Span::field("[HOST]", 6, Tone::Attention)));
        assert!(connected[1].contains(&Span::field("[TARGET]", 8, Tone::Good)));
        status.host = HostStatus::Unavailable;
        status.target = TargetStatus::Unavailable;
        let failed = lines(&status);
        assert!(failed[1].contains(&Span::field("[HOST]", 6, Tone::Unavailable)));
        assert!(failed[1].contains(&Span::field("[TARGET]", 8, Tone::Unavailable)));
        assert_eq!(row_width(&unsupported[1]), row_width(&connected[1]));
        assert_eq!(row_width(&connected[1]), row_width(&failed[1]));
        assert!(unsupported[2] == connected[2] && connected[2] == failed[2]);
        assert!(matches!(host_tone(HostStatus::Connected), Tone::Good));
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
        assert_eq!(problem_text(VideoProblem::NoSignal), "No video signal");
        assert_eq!(problem_text(VideoProblem::NoFrames), "No video frames");
        assert_eq!(
            problem_text(VideoProblem::CaptureUnavailable),
            "Waiting for capture device"
        );
        assert_eq!(
            problem_text(VideoProblem::NoMatchingMode),
            "No matching capture mode"
        );
        assert_eq!(
            problem_text(VideoProblem::PlaybackFailed),
            "Video playback failed"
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
            audio: None,
            video_problem: None,
            source: source(),
            capture_fps_hundredths: None,
            keyboard: KeyboardStatus::Unsupported,
            keyboard_leds: KeyboardLedsStatus::Unsupported,
            mouse: MouseStatus::Unsupported,
            menu: None,
            input_mode: InputModeStatus::Available(InputMode::Absolute),
            input_suspended: false,
            jiggler_enabled: false,
            show_local_mouse_cursor: false,
            show_abs_mouse_area: false,
            zoom_controls: false,
            viewport: crate::video_geometry::Viewport::fit(),
            region_selection: None,
            osd: status_with_details().osd,
            host: HostStatus::Unsupported,
            target: TargetStatus::Unsupported,
            usb: UsbStatus::Unsupported,
            capture_present: false,
            scaler: None,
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
    fn osd_can_hide_all_rows_and_show_a_centered_temporary_message() {
        let mut status = status_with_details();
        status.osd.message = Some("Settings changed".into());
        let rows = lines(&status);
        let width = row_width(&rows[1]);
        assert!(rows[0].contains(&Span::text(format!("{:^width$}", "Settings changed"))));
        assert_eq!(row_width(&rows[2]), width);
        status.osd.message = None;
        assert!(lines(&status)[0].is_empty());
        assert!(!lines(&status)[1].is_empty());
        status.osd.visible = false;
        assert!(lines(&status).iter().all(Vec::is_empty));
    }

    #[test]
    fn keyboard_status_shows_full_names_and_all_held_keys() {
        use crate::hid_key::HidKey;
        assert_eq!(keys(&KeyboardStatus::Unsupported), "Keys: --");
        assert_eq!(keys(&KeyboardStatus::Unfocused), "Keys: --");
        assert_eq!(keys(&KeyboardStatus::Focused(vec![])), "Keys: --");
        assert_eq!(
            keys(&KeyboardStatus::Focused(vec![HidKey::LeftCtrl, HidKey::A])),
            "Keys: LCtrl a"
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
            ..status_with_details()
        };
        let expected = "Keys: a b c d e f g h i";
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

    #[test]
    fn lock_indicators_use_white_for_off_green_for_on_and_keep_their_width() {
        use crate::hardware::hid_connection::KeyboardLeds;
        for bits in 0..8 {
            let status = UiStatus {
                keyboard_leds: KeyboardLedsStatus::Available(KeyboardLeds {
                    caps_lock: bits & 2 != 0,
                    num_lock: bits & 1 != 0,
                    scroll_lock: bits & 4 != 0,
                }),
                ..status_with_details()
            };
            let row = &lines(&status)[1];
            for (name, width, bit) in [("[CAPS]", 6, 2), ("[NUM]", 5, 1), ("[SCR]", 5, 4)] {
                let tone = if bits & bit == 0 {
                    Tone::Text
                } else {
                    Tone::Good
                };
                assert!(row.contains(&Span::field(name, width, tone)));
            }
            assert_eq!(row_width(&lock_indicators(status.keyboard_leds)), 18);
        }
        for (status, tone) in [
            (KeyboardLedsStatus::Unsupported, Tone::Unsupported),
            (KeyboardLedsStatus::Unavailable, Tone::Unsupported),
        ] {
            assert!(lock_indicators(status).contains(&Span::field("[CAPS]", 6, tone)));
        }
    }

    #[test]
    fn details_default_off_and_hidden_key_lists_do_not_change_summary_width() {
        let mut status = UiStatus::default();
        let initial = lines(&status);
        assert!(!initial[1].is_empty());
        assert!(initial[2].is_empty());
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
        let hidden = lines(&status);
        assert_eq!(row_width(&initial[1]), row_width(&hidden[1]));
        assert!(hidden[2].is_empty());
        status.osd.show_details = true;
        let shown = lines(&status);
        assert!(!shown[2].is_empty());
        status.osd.show_details = false;
        assert!(lines(&status)[2].is_empty());
    }
}
