//! Timed OSD visibility and notifications, owned by application control.

use super::actions::{Action, ActionMenu, Command};
use super::ui_status::{
    HostStatus, InputModeStatus, KeyboardLedsStatus, OsdStatus, ScalerConnection, TargetStatus,
    UiStatus, UsbStatus, VideoStatus,
};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub(super) const OSD_DISPLAY_DURATION: Duration = Duration::from_secs(1);

pub(super) fn keep_visible(status: &UiStatus) -> bool {
    status.menu.is_some() || status.video_problem.is_some()
}

struct Message {
    text: String,
    until: Instant,
}

#[derive(PartialEq, Eq)]
struct Indicators {
    video: VideoStatus,
    host: HostStatus,
    target: TargetStatus,
    usb: UsbStatus,
    mode: InputModeStatus,
    keyboard: KeyboardLedsStatus,
    scaler: Option<(ScalerConnection, Option<String>)>,
}

pub(super) struct Osd {
    visible_until: Instant,
    message: Option<Message>,
    always_visible: bool,
    show_details: bool,
    last_leds: Option<Indicators>,
}

impl Osd {
    pub(super) fn new(now: Instant) -> Self {
        Self::from_options(now, &std::env::var("WAYKVMVIEWER").unwrap_or_default())
    }

    fn from_options(now: Instant, options: &str) -> Self {
        let enabled = |option| options.split(',').any(|value| value.trim() == option);
        Self {
            visible_until: now + OSD_DISPLAY_DURATION,
            message: None,
            always_visible: enabled("osd"),
            show_details: enabled("details"),
            last_leds: None,
        }
    }

    pub(super) fn message(&mut self, text: impl Into<String>, now: Instant) {
        let until = now + OSD_DISPLAY_DURATION;
        self.visible_until = until;
        self.message = Some(Message {
            text: text.into(),
            until,
        });
    }

    pub(super) fn toggle_always_visible(&mut self, now: Instant) {
        self.always_visible = !self.always_visible;
        self.message(
            if self.always_visible {
                "OSD always visible: on"
            } else {
                "OSD always visible: off"
            },
            now,
        );
    }

    /// Annotate the displayed snapshot without changing shortcut definitions.
    pub(super) fn annotate_menu(&self, menu: Arc<ActionMenu>) -> Arc<ActionMenu> {
        menu.with_checks(|action| self.checked(action))
    }

    fn checked(&self, action: &Action) -> Option<bool> {
        match action {
            Action::Command(Command::ToggleOsd) => Some(self.always_visible),
            Action::Command(Command::ToggleOsdDetails) => Some(self.show_details),
            _ => None,
        }
    }

    pub(super) fn toggle_details(&mut self, now: Instant) {
        self.show_details = !self.show_details;
        self.message(
            if self.show_details {
                "OSD details: on"
            } else {
                "OSD details: off"
            },
            now,
        );
    }

    pub(super) fn update(
        &mut self,
        now: Instant,
        status: &UiStatus,
        keep_visible: bool,
        prompt: Option<&str>,
    ) -> OsdStatus {
        let leds = Indicators {
            video: status.video,
            host: status.host,
            target: status.target,
            usb: status.usb,
            mode: status.input_mode,
            keyboard: status.keyboard_leds,
            scaler: status.scaler.as_ref().map(|scaler| {
                let (connection, input) = scaler.indicator();
                (connection, input.map(str::to_owned))
            }),
        };
        if self.last_leds.as_ref() != Some(&leds) {
            self.last_leds = Some(leds);
            self.visible_until = now + OSD_DISPLAY_DURATION;
        }
        if self
            .message
            .as_ref()
            .is_some_and(|message| now >= message.until)
        {
            self.message = None;
        }
        OsdStatus {
            show_details: self.show_details,
            visible: self.always_visible
                || keep_visible
                || prompt.is_some()
                || now < self.visible_until,
            message: prompt
                .map(str::to_owned)
                .or_else(|| self.message.as_ref().map(|message| message.text.clone())),
        }
    }

    pub(super) fn deadline(&self, now: Instant, keep_visible: bool) -> Option<Instant> {
        let visibility = (!self.always_visible && !keep_visible && now < self.visible_until)
            .then_some(self.visible_until);
        let message = self
            .message
            .as_ref()
            .map(|message| message.until)
            .filter(|until| *until > now);
        visibility.into_iter().chain(message).min()
    }
}

#[cfg(test)]
mod tests {
    use super::super::ui_status::InputMode;
    use super::*;

    #[test]
    fn paste_prompt_forces_visibility_and_completion_uses_normal_timeout() {
        let now = Instant::now();
        let mut osd = Osd::from_options(now, "");
        let status = UiStatus::default();
        osd.update(now, &status, false, None);
        let later = now + OSD_DISPLAY_DURATION * 10;
        assert!(
            osd.update(later, &status, false, Some("Pasting [#---] 1/4"))
                .visible
        );
        osd.message("Paste complete", later);
        assert!(osd.update(later, &status, false, None).visible);
        let hidden = osd.update(later + OSD_DISPLAY_DURATION, &status, false, None);
        assert!(!hidden.visible);
        assert!(hidden.message.is_none());
    }

    #[test]
    fn initial_options_enable_osd_and_details_independently() {
        let now = Instant::now();
        for (options, always_visible, details) in [
            ("", false, false),
            ("osd", true, false),
            ("details", false, true),
            ("osd,details", true, true),
            (" details, osd, details, ", true, true),
            ("unknown,osd-extra", false, false),
        ] {
            let osd = Osd::from_options(now, options);
            assert_eq!(osd.always_visible, always_visible, "{options}");
            assert_eq!(osd.show_details, details, "{options}");
        }
    }

    #[test]
    fn scaler_connection_and_input_changes_reveal_hidden_osd() {
        let now = Instant::now();
        let mut osd = Osd::from_options(now, "");
        let mut status = UiStatus {
            video_problem: None,
            ..UiStatus::default()
        };
        osd.update(now, &status, false, None);
        let expired = now + OSD_DISPLAY_DURATION;
        assert!(!osd.update(expired, &status, false, None).visible);
        status.scaler = Some(super::super::ui_status::ScalerStatus {
            connection: ScalerConnection::Ready,
            model: "DSC 301 HD".into(),
            input: Some("HDMI".into()),
        });
        assert!(osd.update(expired, &status, false, None).visible);
        let mut expired_again = expired + OSD_DISPLAY_DURATION;
        assert!(!osd.update(expired_again, &status, false, None).visible);
        for (connection, input) in [
            (ScalerConnection::Ready, Some("VIDEO")),
            (ScalerConnection::Ready, Some("RGB/R-Y,Y,B-Y")),
            (ScalerConnection::Ready, None),
            (ScalerConnection::Disconnected, None),
        ] {
            let scaler = status.scaler.as_mut().unwrap();
            scaler.connection = connection;
            scaler.input = input.map(str::to_owned);
            assert!(osd.update(expired_again, &status, false, None).visible);
            expired_again += OSD_DISPLAY_DURATION;
            assert!(!osd.update(expired_again, &status, false, None).visible);
        }
    }

    #[test]
    fn scaler_reconnect_retries_do_not_reveal_or_extend_unchanged_indicator() {
        let now = Instant::now();
        let mut osd = Osd::from_options(now, "");
        let mut status = UiStatus {
            video_problem: None,
            scaler: Some(super::super::ui_status::ScalerStatus {
                connection: ScalerConnection::Disconnected,
                model: "DSC 301 HD".into(),
                input: None,
            }),
            ..UiStatus::default()
        };
        assert!(osd.update(now, &status, false, None).visible);
        status.scaler.as_mut().unwrap().connection = ScalerConnection::Connecting;
        let halfway = now + OSD_DISPLAY_DURATION / 2;
        assert!(osd.update(halfway, &status, false, None).visible);
        assert_eq!(
            osd.deadline(halfway, false),
            Some(now + OSD_DISPLAY_DURATION)
        );
        let mut later = now + OSD_DISPLAY_DURATION;
        assert!(!osd.update(later, &status, false, None).visible);

        for _ in 0..3 {
            for (connection, input) in [
                (ScalerConnection::Disconnected, None),
                (ScalerConnection::Connecting, None),
                (ScalerConnection::Disconnected, Some("HDMI")),
                (ScalerConnection::Connecting, Some("VIDEO")),
            ] {
                let scaler = status.scaler.as_mut().unwrap();
                scaler.connection = connection;
                scaler.input = input.map(str::to_owned);
                later += OSD_DISPLAY_DURATION;
                assert!(!osd.update(later, &status, false, None).visible);
                assert_eq!(osd.deadline(later, false), None);
            }
        }

        // Recovery, degradation, and a new connection loss still reveal the OSD.
        for connection in [
            ScalerConnection::Ready,
            ScalerConnection::Degraded,
            ScalerConnection::Disconnected,
        ] {
            let scaler = status.scaler.as_mut().unwrap();
            scaler.connection = connection;
            scaler.input = Some("HDMI".into());
            assert!(osd.update(later, &status, false, None).visible);
            later += OSD_DISPLAY_DURATION;
            assert!(!osd.update(later, &status, false, None).visible);
        }
    }

    #[test]
    fn suspension_uses_normal_notification_timeout_and_visibility_setting() {
        for (options, always_visible) in [("", false), ("osd", true)] {
            let now = Instant::now();
            let mut osd = Osd::from_options(now, options);
            let mut status = UiStatus {
                input_suspended: true,
                video_problem: None,
                ..UiStatus::default()
            };
            assert!(!keep_visible(&status));
            osd.update(now, &status, keep_visible(&status), None);
            osd.message("Input suspended", now);
            let initial = osd.update(now, &status, keep_visible(&status), None);
            assert!(initial.visible);
            assert_eq!(initial.message.as_deref(), Some("Input suspended"));
            let expired = now + OSD_DISPLAY_DURATION;
            let shown = osd.update(expired, &status, keep_visible(&status), None);
            assert_eq!(shown.visible, always_visible);
            assert_eq!(shown.message, None);
            assert_eq!(osd.deadline(expired, keep_visible(&status)), None);
            status.input_suspended = false;
            osd.message("Input resumed", expired);
            assert!(
                osd.update(expired, &status, keep_visible(&status), None)
                    .visible
            );
            assert_eq!(
                osd.update(
                    expired + OSD_DISPLAY_DURATION,
                    &status,
                    keep_visible(&status),
                    None
                )
                .visible,
                always_visible
            );
        }
    }

    #[test]
    fn usb_indicator_changes_reveal_osd_without_extending_unchanged_status() {
        use super::super::ui_status::UsbGeneration;
        let now = Instant::now();
        let mut osd = Osd::new(now);
        let mut status = UiStatus {
            video: VideoStatus::Receiving,
            video_problem: None,
            usb: UsbStatus::Sufficient(UsbGeneration::Usb3),
            ..UiStatus::default()
        };
        osd.update(now, &status, false, None);
        let mut later = now + OSD_DISPLAY_DURATION * 2;
        assert!(!osd.update(later, &status, false, None).visible);
        for usb in [
            UsbStatus::BelowPreferred(UsbGeneration::Usb2),
            UsbStatus::Unavailable,
        ] {
            status.usb = usb;
            assert!(osd.update(later, &status, false, None).visible);
            assert!(
                !osd.update(later + OSD_DISPLAY_DURATION, &status, false, None)
                    .visible
            );
            later += OSD_DISPLAY_DURATION * 2;
        }
    }

    #[test]
    fn menus_and_video_problems_pin_osd_but_notifications_still_expire() {
        use super::super::{actions, ui_status::VideoProblem};
        for (problem, menu) in [
            (Some(VideoProblem::NoSignal), None),
            (Some(VideoProblem::NoFrames), None),
            (Some(VideoProblem::CaptureUnavailable), None),
            (None, Some(actions::main_menu())),
        ] {
            let now = Instant::now();
            let mut osd = Osd::new(now);
            let mut status = UiStatus {
                video_problem: problem,
                menu,
                ..UiStatus::default()
            };
            osd.update(now, &status, keep_visible(&status), None);
            let later = now + OSD_DISPLAY_DURATION * 2;
            assert!(
                osd.update(later, &status, keep_visible(&status), None)
                    .visible
            );
            assert_eq!(osd.deadline(later, keep_visible(&status)), None);
            osd.message("Notice", later);
            assert_eq!(
                osd.deadline(later, keep_visible(&status)),
                Some(later + OSD_DISPLAY_DURATION)
            );
            let expired = later + OSD_DISPLAY_DURATION;
            let presentation = osd.update(expired, &status, keep_visible(&status), None);
            assert!(presentation.visible);
            assert_eq!(presentation.message, None);
            assert_eq!(osd.deadline(expired, keep_visible(&status)), None);
            status.video_problem = None;
            status.menu = None;
            status.video = VideoStatus::Receiving;
            assert!(
                osd.update(expired, &status, keep_visible(&status), None)
                    .visible
            );
            assert_eq!(
                osd.deadline(expired, keep_visible(&status)),
                Some(expired + OSD_DISPLAY_DURATION)
            );
            assert!(
                !osd.update(
                    expired + OSD_DISPLAY_DURATION,
                    &status,
                    keep_visible(&status),
                    None
                )
                .visible
            );
        }
    }

    fn update_video(
        osd: &mut Osd,
        now: Instant,
        video: VideoStatus,
        input_mode: InputMode,
        menu: bool,
        prompt: Option<&str>,
    ) -> OsdStatus {
        osd.update(
            now,
            &UiStatus {
                video,
                input_mode: InputModeStatus::Available(input_mode),
                ..UiStatus::default()
            },
            menu,
            prompt,
        )
    }

    fn update(osd: &mut Osd, now: Instant, menu: bool) -> OsdStatus {
        update_video(
            osd,
            now,
            VideoStatus::Receiving,
            InputMode::Absolute,
            menu,
            None,
        )
    }

    #[test]
    fn startup_expires_and_unchanged_updates_do_not_extend_visibility() {
        let now = Instant::now();
        let mut osd = Osd::new(now);
        assert!(update(&mut osd, now, false).visible);
        assert!(update(&mut osd, now + OSD_DISPLAY_DURATION / 2, false).visible);
        assert_eq!(osd.deadline(now, false), Some(now + OSD_DISPLAY_DURATION));
        assert!(!update(&mut osd, now + OSD_DISPLAY_DURATION, false).visible);
        assert_eq!(osd.deadline(now + OSD_DISPLAY_DURATION, false), None);
    }

    #[test]
    fn hid_indicator_changes_reveal_osd_but_unchanged_readiness_does_not_pin_it() {
        let now = Instant::now();
        let mut osd = Osd::new(now);
        let mut status = UiStatus::default();
        osd.update(now, &status, false, None);
        let mut later = now + OSD_DISPLAY_DURATION;
        assert!(!osd.update(later, &status, false, None).visible);
        status.host = HostStatus::Muted;
        assert!(osd.update(later, &status, false, None).visible);
        later += OSD_DISPLAY_DURATION;
        assert!(!osd.update(later, &status, false, None).visible);
        status.target = TargetStatus::ReportedPresent;
        assert!(osd.update(later, &status, false, None).visible);
        later += OSD_DISPLAY_DURATION;
        assert!(!osd.update(later, &status, false, None).visible);
        status.host = HostStatus::Unavailable;
        status.target = TargetStatus::Unavailable;
        assert!(osd.update(later, &status, false, None).visible);
    }

    #[test]
    fn passthrough_prompt_reveals_osd_only_while_armed_and_does_not_extend_other_messages() {
        let now = Instant::now();
        let mut osd = Osd::new(now);
        update(&mut osd, now, false);
        let later = now + OSD_DISPLAY_DURATION * 2;
        let prompt = "Next key/chord goes to target";
        let status = update_video(
            &mut osd,
            later,
            VideoStatus::Receiving,
            InputMode::Absolute,
            false,
            Some(prompt),
        );
        assert!(status.visible);
        assert_eq!(status.message.as_deref(), Some(prompt));
        assert_eq!(osd.deadline(later, false), None);
        let status = update(&mut osd, later, false);
        assert!(!status.visible);
        assert_eq!(status.message, None);
        osd.message("Normal notice", later);
        assert_eq!(
            update_video(
                &mut osd,
                later,
                VideoStatus::Receiving,
                InputMode::Absolute,
                false,
                Some(prompt)
            )
            .message
            .as_deref(),
            Some(prompt)
        );
        assert_eq!(
            update(&mut osd, later, false).message.as_deref(),
            Some("Normal notice")
        );
        assert_eq!(
            update(&mut osd, later + OSD_DISPLAY_DURATION, false).message,
            None
        );
    }

    #[test]
    fn led_transition_reveals_osd_without_resetting_message_expiry() {
        let now = Instant::now();
        let mut osd = Osd::new(now);
        update(&mut osd, now, false);
        osd.message("Notice", now);
        let changed = now + OSD_DISPLAY_DURATION / 2;
        let status = update_video(
            &mut osd,
            changed,
            VideoStatus::NoSignal,
            InputMode::Absolute,
            false,
            None,
        );
        assert!(status.visible);
        assert_eq!(status.message.as_deref(), Some("Notice"));
        let status = update_video(
            &mut osd,
            now + OSD_DISPLAY_DURATION,
            VideoStatus::NoSignal,
            InputMode::Absolute,
            false,
            None,
        );
        assert!(status.visible);
        assert_eq!(status.message, None);
        assert_eq!(
            osd.deadline(now + OSD_DISPLAY_DURATION, false),
            Some(changed + OSD_DISPLAY_DURATION)
        );
        assert!(
            !update_video(
                &mut osd,
                changed + OSD_DISPLAY_DURATION,
                VideoStatus::NoSignal,
                InputMode::Absolute,
                false,
                None
            )
            .visible
        );
    }

    #[test]
    fn message_reveals_hidden_osd_and_new_message_replaces_its_deadline() {
        let now = Instant::now();
        let mut osd = Osd::new(now);
        update(&mut osd, now, false);
        let later = now + OSD_DISPLAY_DURATION * 2;
        assert!(!update(&mut osd, later, false).visible);
        osd.message("First", later);
        assert_eq!(
            update(&mut osd, later, false).message.as_deref(),
            Some("First")
        );
        let replaced = later + OSD_DISPLAY_DURATION / 2;
        osd.message("Second", replaced);
        assert_eq!(
            osd.deadline(replaced, false),
            Some(replaced + OSD_DISPLAY_DURATION)
        );
        let status = update(&mut osd, replaced + OSD_DISPLAY_DURATION, false);
        assert!(!status.visible);
        assert_eq!(status.message, None);
    }

    #[test]
    fn menus_force_visibility_but_do_not_keep_messages_or_timers_alive() {
        let now = Instant::now();
        let mut osd = Osd::new(now);
        update(&mut osd, now, false);
        osd.message("Notice", now);
        assert_eq!(osd.deadline(now, true), Some(now + OSD_DISPLAY_DURATION));
        let status = update(&mut osd, now + OSD_DISPLAY_DURATION, true);
        assert!(status.visible);
        assert_eq!(status.message, None);
        assert_eq!(osd.deadline(now + OSD_DISPLAY_DURATION, true), None);
        assert!(!update(&mut osd, now + OSD_DISPLAY_DURATION, false).visible);
    }

    #[test]
    fn always_visible_does_not_pin_messages_and_disabling_has_a_timed_notice() {
        let now = Instant::now();
        let mut osd = Osd::new(now);
        update(&mut osd, now, false);
        osd.toggle_always_visible(now);
        assert_eq!(osd.deadline(now, false), Some(now + OSD_DISPLAY_DURATION));
        let later = now + OSD_DISPLAY_DURATION * 2;
        let status = update(&mut osd, later, false);
        assert!(status.visible);
        assert_eq!(status.message, None);
        assert_eq!(osd.deadline(later, false), None);
        osd.toggle_always_visible(later);
        let status = update(&mut osd, later, false);
        assert!(status.visible);
        assert_eq!(status.message.as_deref(), Some("OSD always visible: off"));
        assert!(!update(&mut osd, later + OSD_DISPLAY_DURATION, false).visible);
    }

    #[test]
    fn target_led_changes_reveal_osd_but_repeated_samples_do_not_extend_it() {
        use crate::hardware::hid_connection::KeyboardLeds;
        let now = Instant::now();
        let mut osd = Osd::new(now);
        let mut status = UiStatus::default();
        osd.update(now, &status, false, None);
        let later = now + OSD_DISPLAY_DURATION * 2;
        assert!(!osd.update(later, &status, false, None).visible);
        status.keyboard_leds = KeyboardLedsStatus::Available(KeyboardLeds {
            num_lock: true,
            caps_lock: false,
            scroll_lock: false,
        });
        assert!(osd.update(later, &status, false, None).visible);
        assert!(
            !osd.update(later + OSD_DISPLAY_DURATION, &status, false, None)
                .visible
        );
    }

    #[test]
    fn capture_rate_changes_do_not_reveal_hidden_osd() {
        let now = Instant::now();
        let mut osd = Osd::new(now);
        let mut status = UiStatus::default();
        osd.update(now, &status, false, None);
        let later = now + OSD_DISPLAY_DURATION * 2;
        for rate in [Some(5994), Some(6000), Some(0), None] {
            status.capture_fps_hundredths = rate;
            assert!(!osd.update(later, &status, false, None).visible);
        }
    }

    #[test]
    fn menu_checks_follow_persistent_osd_setting() {
        use crate::hid_key::HidKey;
        use std::collections::BTreeSet;
        let now = Instant::now();
        let mut osd = Osd::new(now);
        osd.always_visible = false;
        let menu = crate::application::actions::options_menu();
        // Opening a menu forces visibility without enabling the persistent option.
        assert!(osd.update(now, &UiStatus::default(), true, None).visible);
        for expected in [false, true] {
            let snapshot = osd.annotate_menu(Arc::clone(&menu));
            let toggle = snapshot
                .bindings()
                .find(|binding| binding.action == Action::Command(Command::ToggleOsd))
                .unwrap();
            assert_eq!(toggle.checked, Some(expected));
            assert!(
                snapshot
                    .bindings()
                    .filter(|binding| !matches!(
                        binding.action,
                        Action::Command(Command::ToggleOsd | Command::ToggleOsdDetails)
                    ))
                    .all(|binding| binding.checked.is_none())
            );
            assert!(menu.bindings().all(|binding| binding.checked.is_none()));
            assert_eq!(
                snapshot.matching(
                    &BTreeSet::from([HidKey::O]),
                    &crate::application::app_layout::AppLayout::us(),
                ),
                Some(Action::Command(Command::ToggleOsd))
            );
            osd.toggle_always_visible(now);
        }
    }

    #[test]
    fn detail_toggle_updates_snapshot_and_menu_check_without_pinning_osd() {
        let mut now = Instant::now();
        let mut osd = Osd::new(now);
        osd.always_visible = false;
        osd.show_details = false;
        let menu = crate::application::actions::options_menu();
        for expected in [false, true, false] {
            let status = osd.update(now, &UiStatus::default(), false, None);
            assert_eq!(status.show_details, expected);
            assert!(!osd.always_visible);
            let snapshot = osd.annotate_menu(Arc::clone(&menu));
            assert_eq!(
                snapshot
                    .bindings()
                    .find(|binding| binding.action == Action::Command(Command::ToggleOsdDetails))
                    .unwrap()
                    .checked,
                Some(expected)
            );
            let later = now + OSD_DISPLAY_DURATION;
            assert!(!osd.update(later, &UiStatus::default(), false, None).visible);
            osd.toggle_details(later);
            now = later;
        }
    }
}
