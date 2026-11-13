use super::{actions::ActionMenu, keyboard::Keyboard, ui_status::UsbStatus};
use crate::{
    cli::{CaptureModeRule, CapturePixelFormat, FieldRule, format_fps_f64},
    device::Device,
    hardware::V4lCapture,
};
use gstreamer as gst;
use std::{cmp::Reverse, fmt, io, path::Path, path::PathBuf, str::FromStr, sync::Arc};
use wayland_video::{CaptureConfig, format_caps, format_structure};

const DEFAULT_PRIORITY_RULES: &[&str] = &[
    "NV12:1920x1080@25+",
    "YUYV:1920x1080@25+",
    "MJPEG:1920x1080@25+",
    "*:1920x1080@*",
    "NV12:1280x720@*",
    "YUYV:1280x720@*",
    "MJPEG:1280x720@*",
    "auto",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureMode {
    pub format: CapturePixelFormat,
    pub width: u32,
    pub height: u32,
    pub framerate: gst::Fraction,
    caps: gst::Caps,
}

impl CaptureMode {
    pub fn fps(&self) -> f64 {
        f64::from(self.framerate.numer()) / f64::from(self.framerate.denom())
    }

    pub fn fps_string(&self) -> String {
        format_fps_f64(self.fps())
    }

    pub fn matches(&self, rule: &CaptureModeRule) -> bool {
        match rule {
            CaptureModeRule::Auto => true,
            CaptureModeRule::Pattern {
                format,
                width,
                height,
                fps,
            } => {
                format.is_none_or(|expected| expected == self.format)
                    && width.matches(self.width)
                    && height.matches(self.height)
                    && fps_matches(fps, self.fps())
            }
        }
    }
}

fn fps_matches(rule: &FieldRule<f64>, actual: f64) -> bool {
    match rule {
        FieldRule::Any => true,
        FieldRule::Exact(expected) => (actual * 100.0).round() == (expected * 100.0).round(),
        FieldRule::AtLeast(minimum) => actual >= *minimum,
    }
}

impl fmt::Display for CaptureMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}x{}@{}",
            self.format,
            self.width,
            self.height,
            self.fps_string()
        )
    }
}

/// Discovery reports the selected UVC device even when its playback cannot start.
pub(super) fn usb_status(device: Option<&Device>) -> UsbStatus {
    device.map_or(UsbStatus::Unavailable, |device| {
        V4lCapture::preferred_usb_link_speed_kbps(device).map_or(UsbStatus::Unknown, |preferred| {
            UsbStatus::from_speed(device.usb_link_speed_kbps(), preferred)
        })
    })
}

/// Warn once for a slower link, rearmed by confirmed absence or sufficient speed.
#[derive(Default)]
pub(super) struct UsbWarning {
    shown: bool,
    menu: Option<Arc<ActionMenu>>,
}

impl UsbWarning {
    pub(super) fn update(&mut self, device: Option<&Device>, keyboard: &mut Keyboard) {
        let Some(device) = device else {
            self.shown = false;
            return;
        };
        let Some(preferred) = V4lCapture::preferred_usb_link_speed_kbps(device) else {
            return;
        };
        let Some(speed) = device.usb_link_speed_kbps().filter(|speed| *speed > 0) else {
            return;
        };
        if speed >= preferred {
            self.shown = false;
            if let Some(menu) = self.menu.take() {
                keyboard.hide_menu(&menu);
            }
            return;
        }
        if self.shown {
            return;
        }
        self.shown = true;
        let connection = if preferred >= 5_000_000 {
            "USB 3"
        } else {
            "USB 2"
        };
        let menu = Arc::new(ActionMenu {
            title: "Capture USB connection".into(),
            body: format!(
                "This device works best through {connection}.\n\
                 Preferred link: {} Mbit/s; detected: {} Mbit/s.\n\
                 Video formats or frame rates may be limited.\n\n\
                 Press {} to dismiss.",
                f64::from(preferred) / 1000.0,
                f64::from(speed) / 1000.0,
                keyboard.prefix(),
            ),
            items: Vec::new(),
        });
        keyboard.show_menu(Arc::clone(&menu));
        self.menu = Some(menu);
    }
}

/// Runs on the playback worker; application policy still chooses the mode.
pub fn query_config(device: PathBuf) -> io::Result<CaptureConfig> {
    query_config_with_rules(device, &[CaptureModeRule::Auto])
}

pub fn query_config_with_rules(
    device: PathBuf,
    rules: &[CaptureModeRule],
) -> io::Result<CaptureConfig> {
    let reported = query_reported_capabilities(&device)?;
    let caps = select_mode_with_rules(&reported, rules).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("Capture {}: {error}", device.display()),
        )
    })?;
    log::info!(
        "Selected capture configuration for {}: {}",
        device.display(),
        format_caps(&caps)
    );
    Ok(CaptureConfig { device, caps })
}

pub fn query_supported_modes(device: &Path) -> io::Result<Vec<CaptureMode>> {
    let reported = query_reported_capabilities(device)?;
    Ok(rank_modes(&reported))
}

fn query_reported_capabilities(device: &Path) -> io::Result<gst::Caps> {
    let reported = V4lCapture::query_capabilities(device)?;
    log::debug!(
        "Capture {}: {} capability structures",
        device.display(),
        reported.size()
    );
    for (mode, features) in reported.iter_with_features() {
        log::debug!(
            "Capture {}: {}",
            device.display(),
            format_structure(mode, features)
        );
    }
    Ok(reported)
}

pub fn filter_modes(modes: &[CaptureMode], rules: &[CaptureModeRule]) -> Vec<CaptureMode> {
    let mut selected = Vec::new();
    for rule in rules {
        for mode in modes {
            if mode.matches(rule)
                && !selected.iter().any(|existing: &CaptureMode| {
                    (
                        existing.format,
                        existing.width,
                        existing.height,
                        existing.framerate,
                    ) == (mode.format, mode.width, mode.height, mode.framerate)
                })
            {
                selected.push(mode.clone());
            }
        }
    }
    selected
}

fn default_priority_rules() -> Vec<CaptureModeRule> {
    DEFAULT_PRIORITY_RULES
        .iter()
        .map(|rule| CaptureModeRule::from_str(rule).expect("Static priority rule is valid"))
        .collect()
}

pub fn rank_modes(reported: &gst::CapsRef) -> Vec<CaptureMode> {
    let expanded = expand_modes(reported);
    filter_modes(&expanded, &default_priority_rules())
}

#[cfg(test)]
fn select_mode(reported: &gst::CapsRef) -> io::Result<gst::Caps> {
    select_mode_with_rules(reported, &[CaptureModeRule::Auto])
}

fn select_mode_with_rules(
    reported: &gst::CapsRef,
    user_rules: &[CaptureModeRule],
) -> io::Result<gst::Caps> {
    let ranked = rank_modes(reported);
    let selected = filter_modes(&ranked, user_rules);
    if let Some(first) = selected.into_iter().next() {
        return Ok(first.caps);
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "No supported video modes",
    ))
}

#[derive(Clone)]
struct RawCandidate {
    format: CapturePixelFormat,
    width: u32,
    height: u32,
    framerate: gst::Fraction,
    dmabuf: bool,
    caps: gst::Caps,
}

fn expand_modes(reported: &gst::CapsRef) -> Vec<CaptureMode> {
    if reported.is_any() || reported.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for (structure, features) in reported.iter_with_features() {
        let dmabuf = features.contains("memory:DMABuf");
        let formats = extract_formats(structure, features);
        if formats.is_empty() {
            continue;
        }
        let Some(widths) = extract_dimensions(structure, features, "width") else {
            continue;
        };
        let Some(heights) = extract_dimensions(structure, features, "height") else {
            continue;
        };
        let Some(framerates) = extract_framerates(structure, features) else {
            continue;
        };
        for &(format, raw_field, ref raw_value) in &formats {
            for &width in &widths {
                for &height in &heights {
                    for &framerate in &framerates {
                        let mut fixed = structure.to_owned();
                        if let Some((field, value)) = raw_field.zip(raw_value.as_deref()) {
                            fixed.set(field, value);
                        }
                        fixed.set("width", width as i32);
                        fixed.set("height", height as i32);
                        fixed.set("framerate", framerate);
                        let mut caps: gst::Caps =
                            [(fixed, features.to_owned())].into_iter().collect();
                        caps.fixate();
                        if caps.is_fixed() && caps.is_subset(reported) {
                            candidates.push(RawCandidate {
                                format,
                                width,
                                height,
                                framerate,
                                dmabuf,
                                caps,
                            });
                        }
                    }
                }
            }
        }
    }

    // Sort deterministically by (format, width, height, framerate, dmabuf) descending,
    // then deduplicate identical (format, width, height, framerate) keeping DMABuf first.
    candidates.sort_by_key(|c| {
        Reverse((
            c.format.priority(),
            c.width,
            c.height,
            c.framerate,
            c.dmabuf,
        ))
    });
    candidates.dedup_by(|a, b| {
        (a.format, a.width, a.height, a.framerate) == (b.format, b.width, b.height, b.framerate)
    });

    candidates
        .into_iter()
        .map(|c| CaptureMode {
            format: c.format,
            width: c.width,
            height: c.height,
            framerate: c.framerate,
            caps: c.caps,
        })
        .collect()
}

fn extract_formats(
    structure: &gst::StructureRef,
    features: &gst::CapsFeaturesRef,
) -> Vec<(CapturePixelFormat, Option<&'static str>, Option<String>)> {
    match structure.name().as_str() {
        "image/jpeg" => vec![(CapturePixelFormat::Mjpeg, None, None)],
        "video/x-raw" => {
            let Ok(value) = structure.value("format") else {
                return Vec::new();
            };
            let mut strings = Vec::new();
            if let Ok(s) = value.get::<&str>() {
                strings.push(s.to_owned());
            } else if let Ok(list) = value.get::<gst::List>() {
                for item in list.iter() {
                    if let Ok(s) = item.get::<&str>() {
                        strings.push(s.to_owned());
                    }
                }
            }
            let mut out = Vec::new();
            for s in strings {
                match s.as_str() {
                    "NV12" => out.push((CapturePixelFormat::Nv12, Some("format"), Some(s))),
                    "YUY2" => out.push((CapturePixelFormat::Yuyv, Some("format"), Some(s))),
                    "DMA_DRM" => {
                        let Ok(drm_val) = structure.value("drm-format") else {
                            continue;
                        };
                        let mut drm_strings = Vec::new();
                        if let Ok(ds) = drm_val.get::<&str>() {
                            drm_strings.push(ds.to_owned());
                        } else if let Ok(list) = drm_val.get::<gst::List>() {
                            for item in list.iter() {
                                if let Ok(ds) = item.get::<&str>() {
                                    drm_strings.push(ds.to_owned());
                                }
                            }
                        } else {
                            log::warn!(
                                "Skipping capture capability with unsupported drm-format value: {}",
                                format_structure(structure, features)
                            );
                        }
                        for ds in drm_strings {
                            match ds.split(':').next() {
                                Some("NV12") => out.push((
                                    CapturePixelFormat::Nv12,
                                    Some("drm-format"),
                                    Some(ds),
                                )),
                                Some("YUYV") => out.push((
                                    CapturePixelFormat::Yuyv,
                                    Some("drm-format"),
                                    Some(ds),
                                )),
                                _ => {}
                            }
                        }
                    }
                    _ => {}
                }
            }
            out
        }
        _ => Vec::new(),
    }
}

fn extract_dimensions(
    structure: &gst::StructureRef,
    features: &gst::CapsFeaturesRef,
    field: &str,
) -> Option<Vec<u32>> {
    let value = structure.value(field).ok()?;
    let mut dims = Vec::new();
    if let Ok(v) = value.get::<i32>() {
        if v > 0 {
            dims.push(v as u32);
        }
    } else if let Ok(list) = value.get::<gst::List>() {
        for item in list.iter() {
            if let Ok(v) = item.get::<i32>() {
                if v > 0 {
                    dims.push(v as u32);
                }
            } else if item.get::<gst::IntRange<i32>>().is_ok() {
                log::warn!(
                    "Skipping capture capability with range {field}: {}",
                    format_structure(structure, features)
                );
                return None;
            }
        }
    } else if value.get::<gst::IntRange<i32>>().is_ok() {
        log::warn!(
            "Skipping capture capability with range {field}: {}",
            format_structure(structure, features)
        );
        return None;
    }
    (!dims.is_empty()).then_some(dims)
}

fn extract_framerates(
    structure: &gst::StructureRef,
    features: &gst::CapsFeaturesRef,
) -> Option<Vec<gst::Fraction>> {
    let value = structure.value("framerate").ok()?;
    let mut rates = Vec::new();
    if let Ok(rate) = value.get::<gst::Fraction>() {
        if rate.numer() > 0 && rate.denom() > 0 {
            rates.push(rate);
        }
    } else if let Ok(list) = value.get::<gst::List>() {
        for item in list.iter() {
            if let Ok(rate) = item.get::<gst::Fraction>() {
                if rate.numer() > 0 && rate.denom() > 0 {
                    rates.push(rate);
                }
            } else if item.get::<gst::FractionRange>().is_ok() {
                log::warn!(
                    "Skipping capture capability with FractionRange framerate: {}",
                    format_structure(structure, features)
                );
                return None;
            }
        }
    } else if value.get::<gst::FractionRange>().is_ok() {
        log::warn!(
            "Skipping capture capability with FractionRange framerate: {}",
            format_structure(structure, features)
        );
        return None;
    }
    (!rates.is_empty()).then_some(rates)
}

#[cfg(test)]
mod tests {
    use super::{
        CaptureModeRule, CapturePixelFormat, UsbWarning, rank_modes, select_mode,
        select_mode_with_rules,
    };
    use crate::device::{Device, Subsystem, UsbId, UsbIdentity};
    use gstreamer as gst;
    use std::{io, str::FromStr};

    fn capture_device() -> Device {
        Device {
            subsystem: Subsystem::Video4Linux,
            devnode: "/dev/video0".into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x345f,
                    product_id: 0x2132,
                },
                syspath: "/sys/devices/test-usb".into(),
                link_speed_kbps: Some(480_000),
            }),
            name: None,
        }
    }

    #[test]
    fn usb_warning_is_once_per_slower_link_and_ignores_unknown_speed() {
        let mut warning = UsbWarning::default();
        let mut keyboard = super::Keyboard::default();
        let mut device = capture_device();
        for speed in [None, Some(0), Some(5_000_000), Some(10_000_000)] {
            device.usb.as_mut().unwrap().link_speed_kbps = speed;
            warning.update(Some(&device), &mut keyboard);
            assert!(keyboard.menu().is_none());
        }
        device.usb.as_mut().unwrap().link_speed_kbps = Some(480_000);
        warning.update(Some(&device), &mut keyboard);
        let menu = keyboard.menu().unwrap();
        assert!(menu.body.contains("USB 3"));
        assert!(menu.body.contains("5000 Mbit/s; detected: 480 Mbit/s"));
        assert!(menu.items.is_empty());
        keyboard.hide_menu(&menu);
        for speed in [Some(480_000), None, Some(0), Some(480_000)] {
            device.usb.as_mut().unwrap().link_speed_kbps = speed;
            warning.update(Some(&device), &mut keyboard);
            assert!(keyboard.menu().is_none());
        }
        warning.update(None, &mut keyboard);
        warning.update(Some(&device), &mut keyboard);
        assert!(keyboard.menu().is_some());
        device.usb.as_mut().unwrap().link_speed_kbps = Some(5_000_000);
        warning.update(Some(&device), &mut keyboard);
        assert!(keyboard.menu().is_none());
        device.usb.as_mut().unwrap().link_speed_kbps = Some(480_000);
        warning.update(Some(&device), &mut keyboard);
        assert!(keyboard.menu().is_some());
    }

    #[test]
    fn sufficient_link_dismisses_only_its_warning_after_replug() {
        let mut warning = UsbWarning::default();
        let mut keyboard = super::Keyboard::default();
        let mut device = capture_device();
        warning.update(Some(&device), &mut keyboard);
        assert!(keyboard.menu().is_some());
        warning.update(None, &mut keyboard);
        device.devnode = "/dev/video-new".into();
        device.usb.as_mut().unwrap().link_speed_kbps = Some(5_000_000);
        warning.update(Some(&device), &mut keyboard);
        assert!(keyboard.menu().is_none());

        device.usb.as_mut().unwrap().link_speed_kbps = Some(480_000);
        warning.update(Some(&device), &mut keyboard);
        let other = crate::application::actions::main_menu();
        keyboard.show_menu(other.clone());
        device.usb.as_mut().unwrap().link_speed_kbps = Some(5_000_000);
        warning.update(Some(&device), &mut keyboard);
        assert!(std::sync::Arc::ptr_eq(&keyboard.menu().unwrap(), &other));
    }

    fn select(text: &str) -> gst::Caps {
        gst::init().unwrap();
        let reported: gst::Caps = text.parse().unwrap();
        let selected = select_mode(&reported).unwrap();
        assert!(selected.is_fixed());
        assert!(selected.is_subset(&reported));
        let mode = selected.structure(0).unwrap();
        assert_eq!(mode.get::<i32>("width").unwrap(), 1920);
        assert_eq!(mode.get::<i32>("height").unwrap(), 1080);
        selected
    }

    #[test]
    fn format_priority_precedes_frame_rate_and_structure_order() {
        let modes = [
            "image/jpeg,width=1920,height=1080,framerate=(fraction)240/1",
            "video/x-raw,format=YUY2,width=1920,height=1080,framerate=(fraction)120/1",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction){25/1,60/1,50/1}",
        ];
        for modes in [modes.to_vec(), modes.into_iter().rev().collect()] {
            let selected = select(&modes.join(";"));
            let mode = selected.structure(0).unwrap();
            assert_eq!(mode.get::<&str>("format").unwrap(), "NV12");
            assert_eq!(
                mode.get::<gst::Fraction>("framerate").unwrap(),
                (60, 1).into()
            );
        }
    }

    #[test]
    fn falls_back_to_yuyv_then_jpeg_at_1080p_before_other_resolutions() {
        let jpeg = "image/jpeg,width=1920,height=1080,framerate=(fraction)5000000/20833";
        let yuyv = "video/x-raw,format=YUY2,width=1920,height=1080,framerate=(fraction)30/1";
        let nv12_other_size =
            "video/x-raw,format=NV12,width=3840,height=2160,framerate=(fraction)120/1";
        let selected = select(&[jpeg, nv12_other_size, yuyv].join(";"));
        assert_eq!(
            selected
                .structure(0)
                .unwrap()
                .get::<&str>("format")
                .unwrap(),
            "YUY2"
        );

        let selected = select(&[nv12_other_size, jpeg].join(";"));
        let mode = selected.structure(0).unwrap();
        assert_eq!(mode.name(), "image/jpeg");
        assert_eq!(
            mode.get::<gst::Fraction>("framerate").unwrap(),
            (5000000, 20833).into()
        );
    }

    #[test]
    fn prefers_interactive_mjpeg_over_constrained_raw() {
        // MS2109S on USB 2: 1080p YUYV is capped at 10 fps, while MJPEG reaches 60 fps.
        let selected = select(concat!(
            "video/x-raw,format=YUY2,width=1920,height=1080,framerate=(fraction){10/1,5/1};",
            "video/x-raw,format=YUY2,width=1280,height=720,framerate=(fraction)60/1;",
            "image/jpeg,width=1920,height=1080,framerate=(fraction){60/1,50/1,30/1,20/1,10/1}"
        ));
        let mode = selected.structure(0).unwrap();
        assert_eq!(mode.name(), "image/jpeg");
        assert_eq!(
            mode.get::<gst::Fraction>("framerate").unwrap(),
            (60, 1).into()
        );
    }

    #[test]
    fn keeps_rate_correlated_with_its_resolution_and_format() {
        let selected = select(concat!(
            "video/x-raw,format=NV12,width=1280,height=720,framerate=(fraction)120/1;",
            "video/x-raw,format=YUY2,width=1920,height=1080,framerate=(fraction)120/1;",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction)25/1;",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction)60000/1001"
        ));
        assert_eq!(
            selected
                .structure(0)
                .unwrap()
                .get::<gst::Fraction>("framerate")
                .unwrap(),
            (60000, 1001).into()
        );
    }

    #[test]
    fn expands_grouped_lists_and_skips_range_capabilities() {
        gst::init().unwrap();
        let reported: gst::Caps = concat!(
            "video/x-raw,format=(string){YUY2,BGR,NV12},width=(int){1280,1920},",
            "height=(int){720,1080},framerate=(fraction){15/1,60000/1001};",
            "video/x-raw,format=NV12,width=(int)[640,3840],height=1080,framerate=(fraction)120/1;",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction)[15/1,120/1]"
        )
        .parse()
        .unwrap();
        let selected = select_mode(&reported).unwrap();
        let mode = selected.structure(0).unwrap();
        assert_eq!(mode.get::<&str>("format").unwrap(), "NV12");
        assert_eq!(mode.get::<i32>("width").unwrap(), 1920);
        assert_eq!(mode.get::<i32>("height").unwrap(), 1080);
        assert_eq!(
            mode.get::<gst::Fraction>("framerate").unwrap(),
            (60000, 1001).into()
        );
    }

    #[test]
    fn user_rules_filter_ranked_modes_with_wildcards_and_auto_fallback() {
        gst::init().unwrap();
        let reported: gst::Caps = concat!(
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction){60/1,60000/1001,30/1};",
            "video/x-raw,format=YUY2,width=1920,height=1080,framerate=(fraction){60/1,30/1};",
            "image/jpeg,width=1920,height=1080,framerate=(fraction)60/1;",
            "video/x-raw,format=NV12,width=1280,height=720,framerate=(fraction)60/1"
        )
        .parse()
        .unwrap();

        let ranked: Vec<String> = rank_modes(&reported)
            .into_iter()
            .map(|m| m.to_string())
            .collect();
        assert_eq!(
            ranked,
            vec![
                "NV12:1920x1080@60",
                "NV12:1920x1080@59.94",
                "NV12:1920x1080@30",
                "YUYV:1920x1080@60",
                "YUYV:1920x1080@30",
                "MJPEG:1920x1080@60",
                "NV12:1280x720@60",
            ]
        );

        // Exact fractional FPS match
        let rules = [CaptureModeRule::from_str("NV12:1920x1080@59.94").unwrap()];
        let selected = select_mode_with_rules(&reported, &rules).unwrap();
        assert_eq!(
            selected
                .structure(0)
                .unwrap()
                .get::<gst::Fraction>("framerate")
                .unwrap(),
            (60000, 1001).into()
        );

        // Wildcard format and FPS picks highest-ranked 720p mode
        let rules = [CaptureModeRule::from_str("*:1280x720@*").unwrap()];
        let selected = select_mode_with_rules(&reported, &rules).unwrap();
        assert_eq!(
            selected.structure(0).unwrap().get::<i32>("width").unwrap(),
            1280
        );

        // Fallback to auto when first rule does not match
        let rules = [
            CaptureModeRule::from_str("NV12:3840x2160@60").unwrap(),
            CaptureModeRule::Auto,
        ];
        let selected = select_mode_with_rules(&reported, &rules).unwrap();
        let mode = selected.structure(0).unwrap();
        assert_eq!(mode.get::<&str>("format").unwrap(), "NV12");
        assert_eq!(mode.get::<i32>("width").unwrap(), 1920);
        assert_eq!(
            mode.get::<gst::Fraction>("framerate").unwrap(),
            (60, 1).into()
        );

        // No match without auto returns Unsupported("No supported video modes")
        let rules = [CaptureModeRule::from_str("NV12:3840x2160@60").unwrap()];
        let error = select_mode_with_rules(&reported, &rules).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        assert_eq!(error.to_string(), "No supported video modes");
        assert_eq!(format!("{}", CapturePixelFormat::Nv12), "NV12");

        // The first matching rule wins over the default ranking.
        let rules = [
            CaptureModeRule::from_str("MJPEG:1920x1080@*").unwrap(),
            CaptureModeRule::Auto,
        ];
        let selected = select_mode_with_rules(&reported, &rules).unwrap();
        assert_eq!(selected.structure(0).unwrap().name(), "image/jpeg");
    }

    #[test]
    fn minimum_bounds_are_inclusive_and_keep_exact_fps_matching() {
        gst::init().unwrap();
        let reported: gst::Caps = concat!(
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction){24/1,25/1,60/1,60000/1001};",
            "video/x-raw,format=NV12,width=1280,height=720,framerate=(fraction)60/1"
        )
        .parse()
        .unwrap();

        for (rule, expected_fps) in [
            ("NV12:1200+x*@25+", (60, 1)),
            ("NV12:1920+x1080+@25+", (60, 1)),
            ("NV12:1200+x1080+@25", (25, 1)),
            ("NV12:1200+x*@60", (60, 1)),
            ("NV12:1200+x*@59.94", (60000, 1001)),
        ] {
            let rules = [CaptureModeRule::from_str(rule).unwrap()];
            let selected = select_mode_with_rules(&reported, &rules).unwrap();
            assert_eq!(
                selected
                    .structure(0)
                    .unwrap()
                    .get::<gst::Fraction>("framerate")
                    .unwrap(),
                expected_fps.into(),
                "{rule}"
            );
        }

        for rule in ["NV12:1921+x*@*", "NV12:1920x1081@*", "NV12:1920x1080@61+"] {
            let rules = [CaptureModeRule::from_str(rule).unwrap()];
            assert!(select_mode_with_rules(&reported, &rules).is_err(), "{rule}");
        }

        let low_rate: gst::Caps =
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction)24/1"
                .parse()
                .unwrap();
        let rules = [CaptureModeRule::from_str("NV12:1920x1080@25+").unwrap()];
        assert!(select_mode_with_rules(&low_rate, &rules).is_err());
    }

    #[test]
    fn default_selection_falls_back_to_other_resolutions() {
        gst::init().unwrap();
        let hd: gst::Caps =
            "video/x-raw,format=NV12,width=1280,height=720,framerate=(fraction)60/1"
                .parse()
                .unwrap();
        let selected = select_mode(&hd).unwrap();
        let mode = selected.structure(0).unwrap();
        assert_eq!(mode.get::<i32>("width").unwrap(), 1280);
        assert_eq!(mode.get::<i32>("height").unwrap(), 720);

        let uhd: gst::Caps =
            "video/x-raw,format=NV12,width=3840,height=2160,framerate=(fraction)30/1"
                .parse()
                .unwrap();
        let selected = select_mode(&uhd).unwrap();
        assert_eq!(
            selected.structure(0).unwrap().get::<i32>("width").unwrap(),
            3840
        );
    }

    #[test]
    fn interactive_rule_accepts_rates_missing_from_an_explicit_list() {
        gst::init().unwrap();
        let reported: gst::Caps = concat!(
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction){55/1,20/1};",
            "image/jpeg,width=1920,height=1080,framerate=(fraction)60/1"
        )
        .parse()
        .unwrap();
        let selected = select_mode(&reported).unwrap();
        let mode = selected.structure(0).unwrap();
        assert_eq!(mode.get::<&str>("format").unwrap(), "NV12");
        assert_eq!(
            mode.get::<gst::Fraction>("framerate").unwrap(),
            (55, 1).into()
        );
    }

    #[test]
    fn prefers_dma_buf_for_equal_rates_and_preserves_features() {
        for format in ["NV12", "YUY2"] {
            let drm_format = if format == "YUY2" { "YUYV" } else { "NV12" };
            let system = format!(
                "video/x-raw,format={format},width=1920,height=1080,framerate=(fraction)60/1"
            );
            for dma_format in [format!("DMA_DRM,drm-format={drm_format}"), format.into()] {
                let dma = format!(
                    "video/x-raw(memory:DMABuf),format={dma_format},width=1920,height=1080,framerate=(fraction)60/1"
                );
                for modes in [[&system, &dma], [&dma, &system]] {
                    let selected = select(&modes.map(String::as_str).join(";"));
                    assert!(selected.features(0).unwrap().contains("memory:DMABuf"));
                }
            }
        }
    }

    #[test]
    fn highest_rate_wins_within_format_across_memory_variants() {
        let selected = select(concat!(
            "video/x-raw(memory:DMABuf),format=DMA_DRM,drm-format=NV12,",
            "width=1920,height=1080,framerate=(fraction)30/1;",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction)60/1"
        ));
        assert_eq!(
            selected
                .structure(0)
                .unwrap()
                .get::<gst::Fraction>("framerate")
                .unwrap(),
            (60, 1).into()
        );
        assert!(
            selected
                .features(0)
                .unwrap()
                .contains("memory:SystemMemory")
        );
    }

    #[test]
    fn rejects_unsupported_formats_ranges_and_missing_or_nonpositive_rates() {
        gst::init().unwrap();
        for text in [
            "EMPTY",
            "ANY",
            "video/x-raw,format=BGR,width=1920,height=1080,framerate=(fraction)60/1",
            "video/x-raw,format=NV12,width=1920,height=1080",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction)0/1",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(int)60",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction)[15/1,60/1]",
            "video/x-raw,format=NV12,width=(int)[640,1920],height=1080,framerate=(fraction)60/1",
        ] {
            let caps: gst::Caps = text.parse().unwrap();
            let error = select_mode(&caps).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{text}");
            assert!(error.to_string().contains("No supported video modes"));
        }
    }
}
