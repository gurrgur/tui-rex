use crate::{
    input::keymap::{KeyBinding, Keymap},
    ui::theme::Theme,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub connection: ConnectionConfig,
    pub ui: UiConfig,
    pub theme: ThemeConfig,
    pub keys: KeysConfig,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ConnectionConfig {
    pub default_server: String,
    pub autostart: bool,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            default_server: "local".to_owned(),
            autostart: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UiConfig {
    pub mouse_capture: bool,
    pub sidebar_visible: bool,
    pub sidebar_width: u16,
    pub sidebar_auto_collapse_cols: u16,
    pub pane_headers: String,
    /// Reserve a 1-column scrollbar lane on terminal panes (shown when there is scrollback).
    pub pane_scrollbars: bool,
    /// Pane-header button glyphs: `nerd` (Nerd Font), `unicode`, or `ascii`.
    pub icons: String,
    /// Outer terminal image output protocol: `auto`, `kitty`, `sixel`, or `none`.
    pub image_protocol: String,
    pub tab_numbers: bool,
    pub close_confirm: String,
    pub done_badge_ttl_secs: u64,
    pub osc52_clipboard: bool,
    pub osc52_max_bytes: usize,
    pub forward_notifications: bool,
    /// Show the session and what needs attention in the terminal's title.
    pub terminal_title: bool,
    /// Tell programs in panes whether the theme is light or dark, and its colours.
    pub program_colors: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            mouse_capture: true,
            sidebar_visible: true,
            sidebar_width: 24,
            sidebar_auto_collapse_cols: 90,
            pane_headers: "always".to_owned(),
            icons: "unicode".to_owned(),
            image_protocol: "auto".to_owned(),
            pane_scrollbars: true,
            tab_numbers: false,
            close_confirm: "if_running".to_owned(),
            done_badge_ttl_secs: 3600,
            osc52_clipboard: true,
            osc52_max_bytes: 65_536,
            forward_notifications: true,
            terminal_title: true,
            program_colors: true,
        }
    }
}

/// `[theme]`: a base theme plus `role = "color"` overrides. Parsed by `Theme::from_config`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ThemeConfig {
    /// `auto` (dark or light, like the terminal), `dark`, `light`, or `terminal` (its own colors).
    pub name: String,
    #[serde(flatten)]
    pub colors: BTreeMap<String, String>,
}

impl Default for ThemeConfig {
    fn default() -> Self {
        Self {
            name: "auto".to_owned(),
            colors: BTreeMap::new(),
        }
    }
}

/// `[keys]`: command id -> chord list. Parsed by `Keymap::from_config`.
pub type KeysConfig = BTreeMap<String, KeyBinding>;

impl Config {
    pub fn default_path() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.trim().is_empty()
        {
            return Some(PathBuf::from(xdg).join("tui-rex/config.toml"));
        }
        std::env::var("HOME")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .map(|h| PathBuf::from(h).join(".config/tui-rex/config.toml"))
    }

    /// Load and validate the config, plus a warning for each setting tui-rex doesn't know.
    pub fn load(explicit: Option<&Path>) -> Result<(Self, Vec<String>)> {
        let path = match explicit {
            Some(p) => p.to_path_buf(),
            None => match Self::default_path() {
                Some(p) if p.exists() => p,
                _ => return Ok(Default::default()),
            },
        };
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let cfg: Self = toml::from_str(&text)
            .with_context(|| format!("failed to parse config {}", path.display()))?;
        cfg.validate()?;
        Ok((cfg, unknown_settings(&text)))
    }

    pub fn validate(&self) -> Result<()> {
        self.keymap()?;
        Theme::from_config(&self.theme, true, None)?;
        if self.ui.sidebar_width < 14 || self.ui.sidebar_width > 50 {
            bail!(
                "invalid ui.sidebar_width `{}` (expected 14..=50)",
                self.ui.sidebar_width
            );
        }
        if self.ui.osc52_max_bytes > 10 * 1024 * 1024 {
            bail!(
                "invalid ui.osc52_max_bytes `{}` (expected <= 10485760)",
                self.ui.osc52_max_bytes
            );
        }
        if !matches!(self.ui.icons.as_str(), "nerd" | "unicode" | "ascii") {
            bail!(
                "invalid ui.icons `{}` (expected nerd|unicode|ascii)",
                self.ui.icons
            );
        }
        if !matches!(
            self.ui.image_protocol.as_str(),
            "auto" | "kitty" | "sixel" | "none"
        ) {
            bail!(
                "invalid ui.image_protocol `{}` (expected auto|kitty|sixel|none)",
                self.ui.image_protocol
            );
        }
        if !matches!(self.ui.pane_headers.as_str(), "auto" | "always" | "hidden") {
            bail!(
                "invalid ui.pane_headers `{}` (expected auto|always|hidden)",
                self.ui.pane_headers
            );
        }
        if !matches!(
            self.ui.close_confirm.as_str(),
            "always" | "if_running" | "never"
        ) {
            bail!(
                "invalid ui.close_confirm `{}` (expected always|if_running|never)",
                self.ui.close_confirm
            );
        }
        Ok(())
    }

    /// Effective keymap plus one-time warnings (legacy names, ignored entries).
    pub fn keymap(&self) -> Result<(Keymap, Vec<String>)> {
        Keymap::from_config(&self.keys)
    }
}

/// Settings in `text` that `Config` ignores, such as typos. `[keys]` is checked by `Keymap`.
fn unknown_settings(text: &str) -> Vec<String> {
    let (Ok(user), Ok(known)) = (
        text.parse::<toml::Table>(),
        toml::Table::try_from(Config::default()),
    ) else {
        return Vec::new();
    };
    let mut warnings = Vec::new();
    for (section, value) in &user {
        let Some(known) = known.get(section).and_then(|v| v.as_table()) else {
            let kind = if value.is_table() {
                "section"
            } else {
                "setting"
            };
            warnings.push(format!("unknown {kind} `{section}`"));
            continue;
        };
        if section == "keys" {
            continue;
        }
        for key in value.as_table().into_iter().flatten().map(|(k, _)| k) {
            let role = section == "theme" && Theme::ROLES.contains(&key.as_str());
            if !known.contains_key(key) && !role {
                warnings.push(format!("unknown setting `{section}.{key}`"));
            }
        }
    }
    warnings
}

/// Detect whether the outer terminal likely supports 24-bit truecolor.
pub fn detect_truecolor() -> bool {
    if let Ok(ct) = std::env::var("COLORTERM") {
        let lower = ct.to_ascii_lowercase();
        if lower.contains("truecolor") || lower.contains("24bit") {
            return true;
        }
    }
    if let Ok(term) = std::env::var("TERM") {
        let lower = term.to_ascii_lowercase();
        if lower.contains("direct") || lower.contains("ghostty") || lower.contains("kitty") {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_settings_are_reported() {
        let text = "stray = 1\n[ui]\nsidebar_widht = 30\nicons = \"ascii\"\n[nope]\na = 1\n[theme]\naccent = \"cyan\"\nacent = \"cyan\"\n[keys]\n\"tab.new\" = []\n";
        assert_eq!(
            unknown_settings(text),
            [
                "unknown section `nope`",
                "unknown setting `stray`",
                "unknown setting `theme.acent`",
                "unknown setting `ui.sidebar_widht`",
            ]
        );
        let defaults = toml::to_string_pretty(&Config::default()).unwrap();
        assert!(unknown_settings(&defaults).is_empty());
    }

    #[test]
    fn default_config_is_valid_and_serializes() {
        let cfg = Config::default();
        cfg.validate().unwrap();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg, parsed);

        for valid in ["auto", "kitty", "sixel", "none"] {
            let mut c = Config::default();
            c.ui.image_protocol = valid.to_owned();
            c.validate().unwrap();
        }
        let mut bad = Config::default();
        bad.ui.image_protocol = "iterm2".to_owned();
        assert!(bad.validate().is_err());
    }
}
