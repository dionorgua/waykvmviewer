use crate::hid_key::HidKey;
use clap::Parser;
use std::str::FromStr;

/// Wayland KVM viewer.
#[derive(Debug, Clone, PartialEq, Eq, Parser)]
#[command(name = "waykvmviewer", version, about)]
pub struct Cli {
    /// Menu / prefix key, or 'list'/'help'.
    #[arg(
        short = 'k',
        long,
        value_name = "KEY",
        default_value = "ScrollLock",
        help_heading = "Configuration & Controls"
    )]
    pub menu_key: MenuKeyArg,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKeyArg {
    List,
    Key(HidKey),
}

impl FromStr for MenuKeyArg {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.eq_ignore_ascii_case("list") || trimmed.eq_ignore_ascii_case("help") {
            return Ok(Self::List);
        }
        let key = HidKey::from_str(trimmed)
            .map_err(|error| format!("{error} (use '--menu-key list' to see supported keys)"))?;
        if key == HidKey::Escape {
            return Err("Menu key cannot be Esc".into());
        }
        Ok(Self::Key(key))
    }
}

pub fn format_supported_menu_keys() -> String {
    HidKey::ALL
        .iter()
        .copied()
        .filter(|key| *key != HidKey::Escape)
        .map(|key| format!("{}\n", key.name()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_cli_plan() {
        let cli = Cli::try_parse_from(["waykvmviewer"]).unwrap();
        assert_eq!(cli.menu_key, MenuKeyArg::Key(HidKey::ScrollLock));
    }

    #[test]
    fn parses_menu_key_names_and_list_aliases() {
        assert_eq!(MenuKeyArg::from_str("list").unwrap(), MenuKeyArg::List);
        assert_eq!(MenuKeyArg::from_str("HELP").unwrap(), MenuKeyArg::List);
        for (input, expected) in [
            ("ScrollLock", HidKey::ScrollLock),
            ("scrolllock", HidKey::ScrollLock),
            ("F12", HidKey::F12),
            ("Pause", HidKey::Pause),
            ("RAlt", HidKey::RightAlt),
            ("LCtrl", HidKey::LeftCtrl),
            ("0", HidKey::Digit0),
        ] {
            assert_eq!(
                MenuKeyArg::from_str(input).unwrap(),
                MenuKeyArg::Key(expected)
            );
        }
        assert!(MenuKeyArg::from_str("Esc").is_err());
        assert!(MenuKeyArg::from_str("Escape").is_err());
        assert!(MenuKeyArg::from_str("NotAKey").is_err());
    }

    #[test]
    fn supported_menu_keys_list_roundtrips_and_excludes_escape() {
        let listed = format_supported_menu_keys();
        let keys: Vec<_> = listed.lines().collect();
        assert_eq!(keys.len(), HidKey::ALL.len() - 1);
        assert!(!keys.contains(&"Esc"));
        for name in keys {
            assert!(matches!(MenuKeyArg::from_str(name), Ok(MenuKeyArg::Key(_))));
        }
    }
}
