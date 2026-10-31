//! Timed OSD visibility and notifications, owned by application control.

use super::ui_status::{HostStatus, InputMode, OsdStatus, TargetStatus, UiStatus, VideoStatus};
use std::time::{Duration, Instant};

pub(super) const OSD_DISPLAY_DURATION: Duration = Duration::from_secs(1);

struct Message {
    text: String,
    until: Instant,
}

pub(super) struct Osd {
    visible_until: Instant,
    message: Option<Message>,
    always_visible: bool,
    last_leds: Option<(VideoStatus, HostStatus, TargetStatus, InputMode)>,
}

impl Osd {
    pub(super) fn new(now: Instant) -> Self {
        Self {
            visible_until: now + OSD_DISPLAY_DURATION,
            message: None,
            always_visible: std::env::var("WAYKVMVIEWER_OSD_ALWAYS_VISIBLE")
                .is_ok_and(|value| value == "1"),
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

    pub(super) fn update(
        &mut self,
        now: Instant,
        status: &UiStatus,
        menu_visible: bool,
        prompt: Option<&str>,
    ) -> OsdStatus {
        let leds = (status.video, status.host, status.target, status.input_mode);
        if self.last_leds != Some(leds) {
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
            visible: self.always_visible
                || menu_visible
                || prompt.is_some()
                || now < self.visible_until,
            message: prompt
                .map(str::to_owned)
                .or_else(|| self.message.as_ref().map(|message| message.text.clone())),
        }
    }

    pub(super) fn deadline(&self, now: Instant, menu_visible: bool) -> Option<Instant> {
        let visibility = (!self.always_visible && !menu_visible && now < self.visible_until)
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
    use super::*;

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
                input_mode,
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
}
