use super::ui_status::UsbStatus;
use crate::{device::Device, hardware::V4lCapture};
use gstreamer as gst;
use std::{io, path::PathBuf};
use wayland_video::{CaptureConfig, format_caps, format_structure};

/// Discovery reports the selected UVC device even when its playback cannot start.
pub(super) fn usb_status(device: Option<&Device>) -> UsbStatus {
    device.map_or(UsbStatus::Unavailable, |device| {
        V4lCapture::preferred_usb_link_speed_kbps(device).map_or(UsbStatus::Unknown, |preferred| {
            UsbStatus::from_speed(device.usb_link_speed_kbps, preferred)
        })
    })
}

/// Runs on the playback worker; application policy still chooses the mode.
pub fn query_config(device: PathBuf) -> io::Result<CaptureConfig> {
    let reported = V4lCapture::query_capabilities(&device)?;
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
    let caps = select_mode(&reported).map_err(|error| {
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

/// Chooses advertised 1080p caps, keeping format priority ahead of frame rate.
/// DMA-BUF wins equal-rate ties; selection does not verify buffer import.
fn select_mode(reported: &gst::CapsRef) -> io::Result<gst::Caps> {
    if !reported.is_any() {
        for preferred in [
            raw_caps("NV12", "NV12"),
            // DRM RGB888 (RG24) stores B, G, R bytes on little-endian systems.
            raw_caps("BGR", "RG24"),
            gst::Caps::builder("image/jpeg")
                .field("width", 1920)
                .field("height", 1080)
                .build(),
        ] {
            let candidates = reported.intersect(&preferred);
            let best = candidates
                .iter_with_features()
                .filter_map(|(mode, features)| {
                    let rate = highest_rate(mode.value("framerate").ok()?)?;
                    Some(((rate, features.contains("memory:DMABuf")), mode, features))
                })
                .max_by_key(|(rank, _, _)| *rank);

            if let Some(((rate, _), mode, features)) = best {
                let mut mode = mode.to_owned();
                mode.set("framerate", rate);
                let mut selected: gst::Caps = [(mode, features.to_owned())].into_iter().collect();
                selected.fixate();
                if selected.is_fixed() && selected.is_subset(reported) {
                    return Ok(selected);
                }
            }
        }
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "No supported 1920x1080 capture mode with a positive frame rate (NV12, BGR, or MJPEG)",
    ))
}

fn raw_caps(format: &str, drm_format: &str) -> gst::Caps {
    let raw = gst::Structure::builder("video/x-raw")
        .field("format", format)
        .field("width", 1920)
        .field("height", 1080)
        .build();
    let mut drm = raw.clone();
    drm.set("format", "DMA_DRM");
    drm.set("drm-format", drm_format);
    gst::Caps::builder_full()
        .structure_with_features(drm, gst::CapsFeatures::new(["memory:DMABuf"]))
        .structure_with_features(raw.clone(), gst::CapsFeatures::new(["memory:DMABuf"]))
        .structure(raw)
        .build()
}

fn highest_rate(value: &gst::glib::Value) -> Option<gst::Fraction> {
    let rate = if let Ok(rate) = value.get::<gst::Fraction>() {
        rate
    } else if let Ok(range) = value.get::<gst::FractionRange>() {
        range.max()
    } else if let Ok(list) = value.get::<gst::List>() {
        list.iter().filter_map(|value| highest_rate(value)).max()?
    } else {
        return None;
    };
    (rate.numer() > 0 && rate.denom() > 0).then_some(rate)
}

#[cfg(test)]
mod tests {
    use super::select_mode;
    use gstreamer as gst;
    use std::io;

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
            "video/x-raw,format=BGR,width=1920,height=1080,framerate=(fraction)120/1",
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
    fn falls_back_to_bgr_then_jpeg_at_1080p_only() {
        let jpeg = "image/jpeg,width=1920,height=1080,framerate=(fraction)5000000/20833";
        let bgr = "video/x-raw,format=BGR,width=1920,height=1080,framerate=(fraction)30/1";
        let nv12_other_size =
            "video/x-raw,format=NV12,width=3840,height=2160,framerate=(fraction)120/1";
        let selected = select(&[jpeg, nv12_other_size, bgr].join(";"));
        assert_eq!(
            selected
                .structure(0)
                .unwrap()
                .get::<&str>("format")
                .unwrap(),
            "BGR"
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
    fn keeps_rate_correlated_with_its_resolution_and_format() {
        let selected = select(concat!(
            "video/x-raw,format=NV12,width=1280,height=720,framerate=(fraction)120/1;",
            "video/x-raw,format=BGR,width=1920,height=1080,framerate=(fraction)120/1;",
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
    fn handles_grouped_formats_dimensions_and_fraction_ranges() {
        let selected = select(concat!(
            "video/x-raw,format=(string){YUY2,BGR,NV12},width=(int)[640,3840],",
            "height=(int){720,1080},framerate=(fraction)[15/1,60000/1001]"
        ));
        let mode = selected.structure(0).unwrap();
        assert_eq!(mode.get::<&str>("format").unwrap(), "NV12");
        assert_eq!(
            mode.get::<gst::Fraction>("framerate").unwrap(),
            (60000, 1001).into()
        );
    }

    #[test]
    fn prefers_dma_buf_for_equal_rates_and_preserves_features() {
        for format in ["NV12", "BGR"] {
            let drm_format = if format == "BGR" { "RG24" } else { "NV12" };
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
    fn rejects_unsupported_resolutions_formats_and_missing_or_nonpositive_rates() {
        gst::init().unwrap();
        for text in [
            "EMPTY",
            "ANY",
            "video/x-raw,format=NV12,width=1280,height=720,framerate=(fraction)60/1",
            "video/x-raw,format=YUY2,width=1920,height=1080,framerate=(fraction)60/1",
            "video/x-raw,format=NV12,width=1920,height=1080",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(fraction)0/1",
            "video/x-raw,format=NV12,width=1920,height=1080,framerate=(int)60",
        ] {
            let caps: gst::Caps = text.parse().unwrap();
            let error = select_mode(&caps).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported, "{text}");
            assert!(error.to_string().contains("1920x1080"));
        }
    }
}
