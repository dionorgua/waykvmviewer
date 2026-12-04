//! Device and playback facts for the existing keyboard-driven information panel.

use super::{actions::ActionMenu, keyboard::MenuPanel, ui_status::AudioStatus};
use crate::{audio::AudioSource, device::Device, hid_key::HidKey};
use std::sync::Arc;
use wayland_video::{CaptureFormat, PlaybackPath, PlaybackState, PlaybackStatus};

pub(super) struct Information {
    pub capture: Option<Device>,
    pub capture_usb_speed_kbps: Option<u32>,
    pub metadata: Option<Device>,
    pub hid: Option<Device>,
    pub scaler: Option<String>,
    pub panel: MenuPanel,
}

impl Default for Information {
    fn default() -> Self {
        Self {
            capture: None,
            capture_usb_speed_kbps: None,
            metadata: None,
            hid: None,
            scaler: None,
            panel: MenuPanel::new(ActionMenu {
                title: "Information".into(),
                body: String::new(),
                items: Vec::new(),
            }),
        }
    }
}

impl Information {
    /// Refresh display data without replacing the keyboard's panel identity or
    /// resetting its dismissal gesture. Other menus pass through unchanged.
    pub(super) fn present(
        &self,
        menu: Arc<ActionMenu>,
        playback: Option<&PlaybackStatus>,
        metadata_ready: bool,
        hid_connected: bool,
        audio: Option<(&AudioSource, AudioStatus)>,
        menu_key: HidKey,
    ) -> Arc<ActionMenu> {
        if !self.panel.is_visible(Some(&menu)) {
            return menu;
        }
        let capture_available = playback.is_some_and(|status| {
            matches!(
                status.state,
                PlaybackState::WaitingForFirstFrame | PlaybackState::Playing
            ) && status.failure.is_none()
        });
        let mode = playback
            .filter(|_| capture_available)
            .and_then(capture_mode)
            .unwrap_or_else(|| "Unavailable".into());
        let path = playback
            .filter(|_| capture_available)
            .and_then(|status| status.path)
            .map_or("Unavailable", |path| match path {
                PlaybackPath::Direct => "Offload",
                PlaybackPath::Hardware => "Hardware",
                PlaybackPath::Software => "Software",
            });
        Arc::new(ActionMenu {
            title: self.panel.definition.title.clone(),
            body: format!(
                "Capture device:    {}\nCapture USB speed: {}\nCapture format:    {mode}\nCapture pipeline:  {path}\nCapture metadata:  {}\nHID device:        {}\n{}\n{}\nPress Esc or {menu_key} to close.",
                endpoint(self.capture.as_ref(), capture_available),
                usb_speed(self.capture_usb_speed_kbps),
                endpoint(self.metadata.as_ref(), metadata_ready),
                endpoint(self.hid.as_ref(), hid_connected),
                audio_body(audio),
                self.scaler
                    .as_ref()
                    .map_or_else(String::new, |scaler| format!("\n{scaler}\n")),
            ),
            items: Vec::new(),
        })
    }
}

fn audio_body(audio: Option<(&AudioSource, AudioStatus)>) -> String {
    let Some((source, status)) = audio else {
        return "Audio device:      Disabled".into();
    };
    let name = source.description.as_deref().unwrap_or(&source.node_name);
    let name = single_line(name, 120);
    let device = match source.usb_id() {
        Some(usb_id) => format!(
            "{name} ({:04x}:{:04x})",
            usb_id.vendor_id, usb_id.product_id
        ),
        None => name,
    };
    format!(
        "Audio device:      {device}\nAudio source:      {}\nAudio state:       {}",
        single_line(&source.selector(), 160),
        audio_state_label(status),
    )
}

fn single_line(text: &str, max: usize) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .take(max)
        .collect()
}

fn audio_state_label(status: AudioStatus) -> &'static str {
    match status {
        AudioStatus::Playing => "Playing",
        AudioStatus::Waiting => "Waiting for buffers",
        AudioStatus::Paused => "Paused",
        AudioStatus::Unavailable => "Unavailable",
    }
}

fn usb_speed(speed_kbps: Option<u32>) -> String {
    match speed_kbps.filter(|speed| *speed > 0) {
        Some(speed) if speed >= 1_000_000 => format!("{} Gbit/s", f64::from(speed) / 1_000_000.0),
        Some(speed) => format!("{} Mbit/s", f64::from(speed) / 1000.0),
        None => "Unknown".into(),
    }
}

pub(super) fn endpoint(device: Option<&Device>, available: bool) -> String {
    let Some(device) = device else {
        return "Unavailable".into();
    };
    // Keep text within the panel's single-line bounds even for unusual paths.
    let path: String = device
        .devnode
        .to_string_lossy()
        .chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .take(160)
        .collect();
    let suffix = if available { "" } else { " [unavailable]" };
    match device.usb_id() {
        Some(usb_id) => format!(
            "{path} ({:04x}:{:04x}){suffix}",
            usb_id.vendor_id, usb_id.product_id
        ),
        None => format!("{path}{suffix}"),
    }
}

fn capture_mode(status: &PlaybackStatus) -> Option<String> {
    let (width, height) = status.capture_dimensions?;
    let (numerator, denominator) = status.capture_frame_rate?;
    if numerator <= 0 || denominator <= 0 {
        return None;
    }
    let rate = if denominator == 1 {
        numerator.to_string()
    } else {
        format!("{numerator}/{denominator}")
    };
    let format = match status.capture_format? {
        CaptureFormat::Nv12 => "NV12",
        CaptureFormat::Yuyv => "YUYV",
        CaptureFormat::Mjpeg => "MJPEG",
    };
    Some(format!("{width}x{height}, {rate} fps, {format}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::keyboard::Keyboard;
    use crate::application::ui_status::AudioStatus;
    use crate::audio::{AudioDevice, AudioSource};
    use crate::device::{Subsystem, UsbId, UsbIdentity};
    use wayland_video::FrameState;

    #[test]
    fn panel_reports_audio_device_source_and_state() {
        let source = AudioSource {
            node_name: "alsa_input.usb-test".into(),
            description: Some("Openterface Analog Stereo".into()),
            channels: Some(2),
            is_monitor: false,
            is_virtual: false,
            device: Some(AudioDevice {
                vendor_id: Some("345f".into()),
                product_id: Some("2132".into()),
                serial: None,
                bus: Some("usb".into()),
                bus_path: None,
            }),
        };
        let info = Information::default();
        let panel = info.present(
            Arc::clone(&info.panel.definition),
            None,
            false,
            false,
            Some((&source, AudioStatus::Paused)),
            HidKey::ScrollLock,
        );
        assert!(panel.body.contains(
            "Audio device:      Openterface Analog Stereo (345f:2132)\nAudio source:      node:alsa_input.usb-test\nAudio state:       Paused\n"
        ));
    }

    #[test]
    fn audio_device_without_usb_identity_omits_the_id() {
        let source = AudioSource {
            node_name: "Dummy".into(),
            description: Some("Dummy Audio/Source".into()),
            channels: Some(2),
            is_monitor: false,
            is_virtual: true,
            device: None,
        };
        let info = Information::default();
        let panel = info.present(
            Arc::clone(&info.panel.definition),
            None,
            false,
            false,
            Some((&source, AudioStatus::Playing)),
            HidKey::ScrollLock,
        );
        assert!(
            panel
                .body
                .contains("Audio device:      Dummy Audio/Source\n")
        );
        assert!(panel.body.contains("Audio source:      node:Dummy\n"));
        assert!(panel.body.contains("Audio state:       Playing\n"));
    }

    #[test]
    fn scaler_details_refresh_in_existing_information_panel() {
        let info = Information {
            scaler: Some(
                "Scaler: DSC 301 HD (disconnected)\nScaler input: HDMI (1024x768, 75 Hz)".into(),
            ),
            ..Information::default()
        };
        let panel = info.present(
            Arc::clone(&info.panel.definition),
            None,
            false,
            false,
            None,
            HidKey::ScrollLock,
        );
        assert!(panel.body.contains(info.scaler.as_deref().unwrap()));
        assert!(panel.body.contains("Capture device:    Unavailable"));
        assert!(panel.body.contains("\n\nScaler:"));
        assert!(
            panel
                .body
                .ends_with("\n\nPress Esc or ScrollLock to close.")
        );
        assert_eq!(panel.title, "Information");
    }

    fn device(path: &str) -> Device {
        Device {
            subsystem: Subsystem::Video4Linux,
            devnode: path.into(),
            usb: Some(UsbIdentity {
                id: UsbId {
                    vendor_id: 0x1234,
                    product_id: 0x5678,
                },
                syspath: "/sys/test".into(),
                link_speed_kbps: None,
            }),
            name: None,
        }
    }

    fn playback() -> PlaybackStatus {
        PlaybackStatus {
            state: PlaybackState::Playing,
            frames: FrameState::Recent,
            fps_hundredths: Some(5900),
            capture_dimensions: Some((1920, 1080)),
            capture_format: Some(CaptureFormat::Nv12),
            capture_frame_rate: Some((60000, 1001)),
            path: Some(PlaybackPath::Direct),
            attempt_failures: Vec::new(),
            failure: None,
        }
    }

    fn non_usb_device(path: &str) -> Device {
        Device {
            subsystem: Subsystem::Tty,
            devnode: path.into(),
            usb: None,
            name: None,
        }
    }

    #[test]
    fn non_usb_endpoints_are_shown_without_a_usb_id_or_label() {
        let device = non_usb_device("/dev/ttyS0");
        assert_eq!(super::endpoint(Some(&device), true), "/dev/ttyS0");
        assert_eq!(
            super::endpoint(Some(&device), false),
            "/dev/ttyS0 [unavailable]"
        );
    }

    #[test]
    fn usb_speed_uses_discovery_even_without_playback_and_updates_when_refreshed() {
        let mut info = Information::default();
        for (speed, expected) in [
            (Some(5_000_000), "5 Gbit/s"),
            (Some(480_000), "480 Mbit/s"),
            (Some(1_500), "1.5 Mbit/s"),
            (Some(0), "Unknown"),
            (None, "Unknown"),
        ] {
            info.capture_usb_speed_kbps = speed;
            let panel = info.present(
                Arc::clone(&info.panel.definition),
                None,
                false,
                false,
                None,
                HidKey::ScrollLock,
            );
            assert!(
                panel
                    .body
                    .contains(&format!("Capture USB speed: {expected}\n"))
            );
        }
    }

    #[test]
    fn panel_reports_capture_configuration_and_each_selected_path() {
        let info = Information {
            capture: Some(device("/dev/video6")),
            metadata: Some(device("/dev/hidraw2")),
            hid: Some(device("/dev/ttyUSB0")),
            ..Information::default()
        };
        let mut status = playback();
        for (path, label) in [
            (PlaybackPath::Direct, "Offload"),
            (PlaybackPath::Hardware, "Hardware"),
            (PlaybackPath::Software, "Software"),
        ] {
            status.path = Some(path);
            let panel = info.present(
                Arc::clone(&info.panel.definition),
                Some(&status),
                true,
                true,
                None,
                HidKey::ScrollLock,
            );
            assert_eq!(
                panel.body,
                format!(
                    "Capture device:    /dev/video6 (1234:5678)\nCapture USB speed: Unknown\nCapture format:    1920x1080, 60000/1001 fps, NV12\nCapture pipeline:  {label}\nCapture metadata:  /dev/hidraw2 (1234:5678)\nHID device:        /dev/ttyUSB0 (1234:5678)\nAudio device:      Disabled\n\nPress Esc or ScrollLock to close."
                )
            );
            assert!(panel.items.is_empty());
        }
        for (format, label) in [
            (CaptureFormat::Yuyv, "YUYV"),
            (CaptureFormat::Mjpeg, "MJPEG"),
        ] {
            status.capture_format = Some(format);
            status.capture_frame_rate = Some((60, 1));
            assert_eq!(
                capture_mode(&status).unwrap(),
                format!("1920x1080, 60 fps, {label}")
            );
        }
    }

    #[test]
    fn refresh_tracks_replacements_and_unavailability_without_replacing_keyboard_panel() {
        let mut info = Information::default();
        let mut keyboard = Keyboard::default();
        info.panel.request();
        info.panel.show_requested(&mut keyboard);
        let original = keyboard.menu().unwrap();
        let empty = info.present(
            Arc::clone(&original),
            None,
            false,
            false,
            None,
            HidKey::ScrollLock,
        );
        assert!(empty.body.contains("Capture device:    Unavailable"));
        info.capture = Some(device("/dev/video6"));
        let mut status = playback();
        for path in ["/dev/video6", "/dev/video8"] {
            info.capture = Some(device(path));
            let updated = info.present(
                Arc::clone(&original),
                Some(&status),
                false,
                false,
                None,
                HidKey::ScrollLock,
            );
            assert!(
                updated
                    .body
                    .contains(&format!("Capture device:    {path} (1234:5678)\n"))
            );
        }
        status.state = PlaybackState::Stopped;
        let stopped = info.present(
            Arc::clone(&original),
            Some(&status),
            false,
            false,
            None,
            HidKey::ScrollLock,
        );
        assert!(
            stopped
                .body
                .contains("/dev/video8 (1234:5678) [unavailable]")
        );
        assert!(
            stopped
                .body
                .contains("Capture format:    Unavailable\nCapture pipeline:  Unavailable")
        );
        assert!(Arc::ptr_eq(&keyboard.menu().unwrap(), &original));
        let other = super::super::actions::main_menu();
        assert!(Arc::ptr_eq(
            &info.present(
                Arc::clone(&other),
                None,
                false,
                false,
                None,
                HidKey::ScrollLock
            ),
            &other
        ));
    }
}
