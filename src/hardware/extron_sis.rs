//! DSC SIS encoding/parsing, independent of serial I/O.

use super::scaler::*;

// Device-specific geometry observations never cross the scaler backend boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Aspect {
    Fill,
    Follow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Image {
    pub x: i32,
    pub y: i32,
    pub width: u16,
    pub height: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Overscan {
    None,
    Percent2_5,
    Percent5,
}

#[derive(Debug, Clone, Copy)]
pub(super) enum Query {
    PartNumber,
    Firmware,
    EnableNotifications,
    Information,
    Signals,
    Width(ScalerInput),
    Height(ScalerInput),
    Output,
    Image,
    Overscan(u8),
}

#[derive(Debug, PartialEq)]
pub(super) struct InputInfo {
    pub input: ScalerInput,
    pub format_code: u8,
    pub vertical_hz: Option<f32>,
}

#[derive(Debug, PartialEq)]
pub(super) enum Reply {
    Text(String),
    NotificationsEnabled,
    Number(u16),
    Information(InputInfo),
    Signals([bool; 3]),
    Image(Image),
}

/// Device-specific notification values, coalesced by parameter before delivery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Notification {
    InputChanged(ScalerInput),
    Reconfigured,
    OutputHotplug,
    AutoImage,
    OutputRate(u16),
    Aspect { input: ScalerInput, mode: Aspect },
    Overscan { format: u8, mode: Overscan },
    TestPattern(u16),
    FrameLock(bool),
    ScreenSaver(u16),
    GeometryChanged,
    SamplingChanged,
    UntrackedSetting,
}

impl Notification {
    pub fn change_hint(self) -> Option<ScalerChange> {
        match self {
            Self::InputChanged(input) => Some(ScalerChange::InputChanged(input)),
            Self::Reconfigured => Some(ScalerChange::Reconfigured),
            Self::OutputHotplug => Some(ScalerChange::OutputHotplug),
            Self::AutoImage
            | Self::OutputRate(_)
            | Self::Aspect { .. }
            | Self::Overscan { .. }
            | Self::GeometryChanged
            | Self::SamplingChanged => Some(ScalerChange::SettingsChanged),
            // These do not establish physical source presence or require reads.
            Self::TestPattern(_)
            | Self::FrameLock(_)
            | Self::ScreenSaver(_)
            | Self::UntrackedSetting => None,
        }
    }

    pub fn same_parameter(self, other: Self) -> bool {
        match (self, other) {
            (Self::Aspect { input: a, .. }, Self::Aspect { input: b, .. }) => a == b,
            (Self::Overscan { format: a, .. }, Self::Overscan { format: b, .. }) => a == b,
            _ => std::mem::discriminant(&self) == std::mem::discriminant(&other),
        }
    }
}

pub(super) fn invalid(value: impl std::fmt::Debug) -> ScalerError {
    ScalerError::Protocol(format!("{value:?}"))
}

pub(super) fn input(number: u8) -> Result<ScalerInput, ScalerError> {
    match number {
        1..=3 => Ok(ScalerInput(number)),
        _ => Err(invalid(number)),
    }
}

impl Query {
    pub fn command(self) -> Vec<u8> {
        let command = match self {
            Self::PartNumber => return b"N".to_vec(),
            Self::Firmware => return b"*Q".to_vec(),
            Self::EnableNotifications => "3CV".into(),
            Self::Information => return b"I".to_vec(),
            Self::Signals => "0LS".into(),
            Self::Width(_) => "APIX".into(),
            Self::Height(_) => "ALIN".into(),
            Self::Output => "RATE".into(),
            Self::Image => "XIMG".into(),
            Self::Overscan(format) => format!("{}OSCN", format),
        };
        format!("\x1b{command}\r").into_bytes()
    }

    pub fn parse(self, line: &str) -> Result<Reply, ScalerError> {
        let tag = match self {
            Self::PartNumber => "Pno".into(),
            Self::Firmware => "Bld".into(),
            Self::Signals => "In00 ".into(),
            Self::Width(input) => format!("Apix{}*", input.number()),
            Self::Height(input) => format!("Alin{}*", input.number()),
            Self::Output => "Rate".into(),
            Self::Image => "Ximg".into(),
            Self::Overscan(format) => format!("Oscn{}*", format),
            _ => String::new(),
        };
        let payload = line.strip_prefix(&tag).unwrap_or(line).trim();
        match self {
            Self::EnableNotifications if payload == "Vrb3" => Ok(Reply::NotificationsEnabled),
            Self::EnableNotifications => Err(invalid(line)),
            Self::PartNumber
                if payload.starts_with("60-")
                    && payload.bytes().all(|b| b.is_ascii_digit() || b == b'-') =>
            {
                Ok(Reply::Text(payload.into()))
            }
            Self::Firmware
                if payload.contains('.')
                    && payload.len() <= 32
                    && payload.split('.').all(|part| {
                        !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
                    }) =>
            {
                Ok(Reply::Text(payload.into()))
            }
            Self::PartNumber | Self::Firmware => Err(invalid(line)),
            Self::Information => parse_info(payload).map(Reply::Information),
            Self::Signals => {
                let flags: Vec<_> = payload.split('*').collect();
                if flags.len() != 3 {
                    return Err(invalid(line));
                }
                let mut result = [false; 3];
                for (slot, flag) in result.iter_mut().zip(flags) {
                    *slot = match flag {
                        "0" => false,
                        "1" => true,
                        _ => return Err(invalid(line)),
                    };
                }
                Ok(Reply::Signals(result))
            }
            Self::Image => {
                let fields: Vec<_> = payload.split('*').collect();
                let [x, y, w, h] = fields.as_slice() else {
                    return Err(invalid(line));
                };
                let image = Image {
                    x: x.parse().map_err(|_| invalid(line))?,
                    y: y.parse().map_err(|_| invalid(line))?,
                    width: w.parse().map_err(|_| invalid(line))?,
                    height: h.parse().map_err(|_| invalid(line))?,
                };
                if !(-2200..=2200).contains(&image.x)
                    || !(-2200..=2200).contains(&image.y)
                    || image.width > 4400
                    || image.height > 4400
                {
                    return Err(invalid(line));
                }
                Ok(Reply::Image(image))
            }
            _ => parse_number(payload),
        }
    }
}

fn parse_number(value: &str) -> Result<Reply, ScalerError> {
    number(value).map(Reply::Number)
}

fn number(value: &str) -> Result<u16, ScalerError> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid(value));
    }
    value.parse().map_err(|_| invalid(value))
}

pub(super) fn aspect(value: u16) -> Result<Aspect, ScalerError> {
    match value {
        1 => Ok(Aspect::Fill),
        2 => Ok(Aspect::Follow),
        _ => Err(invalid(value)),
    }
}

pub(super) fn overscan(value: u16) -> Result<Overscan, ScalerError> {
    match value {
        0 => Ok(Overscan::None),
        1 => Ok(Overscan::Percent2_5),
        2 => Ok(Overscan::Percent5),
        _ => Err(invalid(value)),
    }
}

fn parse_info(line: &str) -> Result<InputInfo, ScalerError> {
    let fields: Vec<_> = line.split_whitespace().collect();
    let [vid, typ, std, blk, hrt, vrt] = fields.as_slice() else {
        return Err(invalid(line));
    };
    let input = input(
        vid.strip_prefix("Vid")
            .ok_or_else(|| invalid(line))?
            .parse()
            .map_err(|_| invalid(line))?,
    )?;
    // SIS needs this raw field to address per-format overscan queries. It is
    // not a user-facing format classification or input label.
    let format_code = typ
        .strip_prefix("Typ")
        .and_then(|s| s.parse::<u8>().ok())
        .filter(|code| (1..=4).contains(code))
        .ok_or_else(|| invalid(line))?;
    if !matches!(*std, "Std0" | "Std1" | "Std2" | "Std3" | "Std4" | "Std-")
        || !matches!(*blk, "Blk0" | "Blk1" | "Blk2")
    {
        return Err(invalid(line));
    }
    frequency(hrt, "Hrt")?; // Validate the unused horizontal-frequency field.
    Ok(InputInfo {
        input,
        format_code,
        vertical_hz: frequency(vrt, "Vrt")?,
    })
}

fn frequency(field: &str, prefix: &str) -> Result<Option<f32>, ScalerError> {
    let value: f32 = field
        .strip_prefix(prefix)
        .ok_or_else(|| invalid(field))?
        .parse()
        .map_err(|_| invalid(field))?;
    if !value.is_finite() || value < 0.0 || value > 1000.0 {
        return Err(invalid(field));
    }
    Ok((value > 0.0).then_some(value))
}

/// Known unsolicited messages; unknown lines must not silently become replies.
pub(super) fn change(line: &str) -> Result<Option<Notification>, ScalerError> {
    if line == "Reconfig" {
        return Ok(Some(Notification::Reconfigured));
    }
    if line == "Img" {
        return Ok(Some(Notification::AutoImage));
    }
    if let Some(number) = line.strip_prefix("In").and_then(|s| s.strip_suffix(" All")) {
        return Ok(Some(Notification::InputChanged(input(
            number.trim().parse().map_err(|_| invalid(line))?,
        )?)));
    }
    if line.strip_prefix("HplgO").is_some_and(|s| s.trim() == "1") {
        return Ok(Some(Notification::OutputHotplug));
    }
    if let Some(value) = line.strip_prefix("Rate") {
        return Ok(Some(Notification::OutputRate(number(value)?)));
    }
    if let Some(value) = line.strip_prefix("Aspr") {
        let (key, value) = setting_pair(value)?;
        return Ok(Some(Notification::Aspect {
            input: input(key)?,
            mode: aspect(value)?,
        }));
    }
    if let Some(value) = line.strip_prefix("Oscn") {
        let (format, value) = setting_pair(value)?;
        if !(1..=4).contains(&format) {
            return Err(invalid(line));
        }
        return Ok(Some(Notification::Overscan {
            format,
            mode: overscan(value)?,
        }));
    }
    if let Some(value) = line.strip_prefix("Test") {
        return Ok(Some(Notification::TestPattern(number(value)?)));
    }
    if let Some(value) = line.strip_prefix("Glok") {
        return Ok(Some(Notification::FrameLock(match value {
            "0" => false,
            "1" => true,
            _ => return Err(invalid(line)),
        })));
    }
    if let Some(value) = line.strip_prefix("SsavS") {
        return Ok(Some(Notification::ScreenSaver(number(value)?)));
    }
    if ["Ximg", "Hctr", "Vctr", "Hsiz", "Vsiz"]
        .iter()
        .any(|tag| line.starts_with(tag))
    {
        return Ok(Some(Notification::GeometryChanged));
    }
    if ["Apix", "Alin"].iter().any(|tag| line.starts_with(tag)) {
        return Ok(Some(Notification::SamplingChanged));
    }
    if ["Ausw", "SsavM", "SsavT", "Psav"]
        .iter()
        .any(|tag| line.starts_with(tag))
    {
        return Ok(Some(Notification::UntrackedSetting));
    }
    Ok(None)
}

fn setting_pair(value: &str) -> Result<(u8, u16), ScalerError> {
    let (key, setting) = value.split_once('*').ok_or_else(|| invalid(value))?;
    let key = u8::try_from(number(key)?).map_err(|_| invalid(value))?;
    Ok((key, number(setting)?))
}

pub(super) fn rejection(line: &str) -> Option<u8> {
    let code = line.strip_prefix('E')?;
    (code.len() == 2 && code.bytes().all(|b| b.is_ascii_digit()))
        .then(|| code.parse().ok())
        .flatten()
}

pub(super) fn output_timing(code: u16) -> Result<Option<ScalerOutputTiming>, ScalerError> {
    let (width, height, rate, interlaced) = match code {
        2..=4 => return Ok(None),
        10..=54 => {
            let dimensions = [
                (640, 480),
                (800, 600),
                (852, 480),
                (1024, 768),
                (1024, 852),
                (1024, 1024),
                (1280, 768),
                (1280, 800),
                (1280, 1024),
                (1360, 765),
                (1360, 768),
                (1365, 768),
                (1366, 768),
                (1365, 1024),
                (1440, 900),
            ];
            let (w, h) = dimensions[usize::from((code - 10) / 3)];
            (
                w,
                h,
                [5000, 6000, 7500][usize::from((code - 10) % 3)],
                false,
            )
        }
        55..=64 => {
            let (w, h) = [
                (1400, 1050),
                (1600, 900),
                (1680, 1050),
                (1600, 1200),
                (1920, 1200),
            ][usize::from((code - 55) / 2)];
            (w, h, if code % 2 == 1 { 5000 } else { 6000 }, false)
        }
        65..=66 => (720, 480, if code == 65 { 5994 } else { 6000 }, false),
        67 => (720, 576, 5000, false),
        68..=73 => (
            1280,
            720,
            [2500, 2997, 3000, 5000, 5994, 6000][usize::from(code - 68)],
            false,
        ),
        74..=76 => (1920, 1080, [5000, 5994, 6000][usize::from(code - 74)], true),
        77..=92 => (
            if code < 85 { 1920 } else { 2048 },
            1080,
            [2398, 2400, 2500, 2997, 3000, 5000, 5994, 6000][usize::from((code - 77) % 8)],
            false,
        ),
        _ => return Err(invalid(code)),
    };
    Ok(Some(ScalerOutputTiming {
        dimensions: ScalerDimensions { width, height },
        rate_hundredths_hz: rate,
        interlaced,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identification_accepts_observed_tagged_and_untagged_replies() {
        assert_eq!(Query::Firmware.command(), b"*Q");
        for reply in ["60-1253-01", "Pno60-1253-01"] {
            assert_eq!(
                Query::PartNumber.parse(reply).unwrap(),
                Reply::Text("60-1253-01".into())
            );
        }
        for reply in ["1.28.0001", "Bld1.28.0001"] {
            assert_eq!(
                Query::Firmware.parse(reply).unwrap(),
                Reply::Text("1.28.0001".into())
            );
        }
        for reply in ["Pno", "Pno60-foo", "Bld", "Bld1..28", "Vrb3"] {
            assert!(Query::PartNumber.parse(reply).is_err());
            assert!(Query::Firmware.parse(reply).is_err());
        }
    }

    #[test]
    fn enabling_notifications_requires_the_requested_mode_acknowledgement() {
        assert_eq!(Query::EnableNotifications.command(), b"\x1b3CV\r");
        assert_eq!(
            Query::EnableNotifications.parse("Vrb3").unwrap(),
            Reply::NotificationsEnabled
        );
        for reply in ["3", "Vrb0", "Vrb2", "Vrb33", "Reconfig"] {
            assert!(Query::EnableNotifications.parse(reply).is_err());
        }
    }

    #[test]
    fn observed_notifications_preserve_values_and_parameter_keys() {
        for (line, expected) in [
            ("In1 All", Notification::InputChanged(ScalerInput(1))),
            ("In3 All", Notification::InputChanged(ScalerInput(3))),
            ("Reconfig", Notification::Reconfigured),
            ("HplgO1", Notification::OutputHotplug),
            ("Img", Notification::AutoImage),
            ("Rate92", Notification::OutputRate(92)),
            ("Rate66", Notification::OutputRate(66)),
            ("Rate84", Notification::OutputRate(84)),
            ("Test0", Notification::TestPattern(0)),
            ("Test7", Notification::TestPattern(7)),
            ("Glok0", Notification::FrameLock(false)),
            ("Glok1", Notification::FrameLock(true)),
            ("SsavS0", Notification::ScreenSaver(0)),
            ("SsavS2", Notification::ScreenSaver(2)),
            (
                "Aspr3*1",
                Notification::Aspect {
                    input: ScalerInput(3),
                    mode: Aspect::Fill,
                },
            ),
            (
                "Aspr3*2",
                Notification::Aspect {
                    input: ScalerInput(3),
                    mode: Aspect::Follow,
                },
            ),
            (
                "Oscn1*2",
                Notification::Overscan {
                    format: 1,
                    mode: Overscan::Percent5,
                },
            ),
            (
                "Oscn4*1",
                Notification::Overscan {
                    format: 4,
                    mode: Overscan::Percent2_5,
                },
            ),
        ] {
            assert_eq!(change(line).unwrap(), Some(expected), "{line}");
        }
        for line in [
            "Test0",
            "Glok1",
            "SsavS0",
            "SsavS2",
            "SsavM0",
            "SsavT0300",
            "Ausw0",
            "Psav0",
        ] {
            assert_eq!(change(line).unwrap().unwrap().change_hint(), None);
        }
        for line in ["In4 All", "Rate", "Rate84junk", "Test", "Glok2", "SsavS"] {
            assert!(change(line).is_err(), "{line}");
        }
        for line in ["Aspr0*1", "Aspr3*0", "Aspr3*1*2", "Oscn5*0", "Oscn4*3"] {
            assert!(change(line).is_err(), "{line}");
        }
        // Bare numeric replies and unknown lines must never be treated as events.
        for line in ["84", "0*0*1", "UnknownMessage"] {
            assert_eq!(change(line).unwrap(), None);
        }
    }

    #[test]
    fn geometry_and_sampling_notifications_have_distinct_refresh_scopes() {
        for line in [
            "Ximg0*0*1920*1080",
            "Hctr3*0",
            "Vctr3*0",
            "Hsiz3*1920",
            "Vsiz3*1080",
        ] {
            assert_eq!(change(line).unwrap(), Some(Notification::GeometryChanged));
        }
        for line in ["Apix3*1920", "Alin3*1080"] {
            assert_eq!(change(line).unwrap(), Some(Notification::SamplingChanged));
        }
    }

    #[test]
    fn coalescing_keys_use_parameter_identity_instead_of_setting_value() {
        for (first, second, same) in [
            ("In1 All", "In3 All", true),
            ("Rate84", "Rate92", true),
            ("Aspr3*1", "Aspr3*2", true),
            ("Aspr1*1", "Aspr3*1", false),
            ("Oscn4*0", "Oscn4*1", true),
            ("Oscn1*0", "Oscn4*0", false),
            ("Img", "Reconfig", false),
        ] {
            assert_eq!(
                change(first)
                    .unwrap()
                    .unwrap()
                    .same_parameter(change(second).unwrap().unwrap()),
                same,
                "{first}, {second}"
            );
        }
    }

    #[test]
    fn independent_wire_examples_preserve_precision_and_geometry() {
        assert_eq!(
            Query::Signals.parse("0*0*1").unwrap(),
            Reply::Signals([false, false, true])
        );
        let Reply::Information(info) = Query::Information
            .parse("Vid3 Typ4 Std- Blk0 Hrt067.5 Vrt059.9")
            .unwrap()
        else {
            panic!()
        };
        assert_eq!(info.input, ScalerInput(3));
        assert_eq!(info.vertical_hz, Some(59.9));
        assert_eq!(
            Query::Image.parse("-0100*+0020*1920*1080").unwrap(),
            Reply::Image(Image {
                x: -100,
                y: 20,
                width: 1920,
                height: 1080
            })
        );
        assert_eq!(
            Query::Width(ScalerInput(3)).parse("Apix3*1920").unwrap(),
            Reply::Number(1920)
        );
        assert!(Query::Width(ScalerInput(3)).parse("Apix1*1920").is_err());
        assert!(Query::Firmware.parse("1..28").is_err());
        assert!(Query::Signals.parse("001").is_err());
        assert!(
            Query::Information
                .parse("Vid3 Typ4 Std- Blk0 HrtNaN Vrt060.0")
                .is_err()
        );
        assert!(Query::Image.parse("0*0*65535*1080").is_err());
    }

    #[test]
    fn presets_are_model_specific_and_custom_slots_remain_unknown() {
        assert!(output_timing(2).unwrap().is_none());
        assert!(output_timing(9).is_err());
        assert!(output_timing(93).is_err());
        let hd = output_timing(83).unwrap().unwrap();
        assert_eq!(
            hd.dimensions,
            ScalerDimensions {
                width: 1920,
                height: 1080
            }
        );
        assert_eq!(hd.rate_hundredths_hz, 5994);
        assert!(!hd.interlaced);
        assert!(output_timing(75).unwrap().unwrap().interlaced);
        assert_eq!(output_timing(92).unwrap().unwrap().dimensions.width, 2048);
    }
}
