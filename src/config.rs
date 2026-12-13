use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub connection: ConnectionConfig,
    pub ui: UiConfig,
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
    pub tab_numbers: bool,
    pub close_confirm: String,
    pub done_badge_ttl_secs: u64,
    pub push_theme_to_server: bool,
    pub osc52_clipboard: bool,
    pub osc52_max_bytes: usize,
    pub forward_notifications: bool,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            mouse_capture: true,
            sidebar_visible: true,
            sidebar_width: 24,
            sidebar_auto_collapse_cols: 90,
            pane_headers: "auto".to_owned(),
            tab_numbers: true,
            close_confirm: "if_running".to_owned(),
            done_badge_ttl_secs: 3600,
            push_theme_to_server: false,
            osc52_clipboard: true,
            osc52_max_bytes: 65_536,
            forward_notifications: true,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct KeysConfig {
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub focus_pane_left: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub focus_pane_down: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub focus_pane_up: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub focus_pane_right: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub toggle_sidebar: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub goto: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub next_attention: Vec<String>,
}

impl Default for KeysConfig {
    fn default() -> Self {
        Self {
            prefix: "ctrl+b".to_owned(),
            focus_pane_left: Vec::new(),
            focus_pane_down: Vec::new(),
            focus_pane_up: Vec::new(),
            focus_pane_right: Vec::new(),
            toggle_sidebar: Vec::new(),
            goto: Vec::new(),
            next_attention: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DirectAction {
    FocusLeft,
    FocusDown,
    FocusUp,
    FocusRight,
    ToggleSidebar,
    Goto,
    NextAttention,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DirectChord {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub ch: char,
}

impl DirectChord {
    /// Parse a direct (prefix-free) key chord such as `ctrl+alt+h` or `alt+g`.
    /// Entries starting with `prefix+` return `Ok(None)` (handled by Prefix mode).
    pub fn parse_optional(spec: &str) -> Result<Option<Self>> {
        let lower = spec.trim().to_ascii_lowercase();
        if lower.is_empty() {
            bail!("empty keybinding in [keys]");
        }
        if let Some(rest) = lower.strip_prefix("prefix+") {
            if rest.is_empty() {
                bail!("incomplete prefix binding `{spec}`");
            }
            return Ok(None);
        }
        let parts: Vec<&str> = lower.split('+').filter(|p| !p.is_empty()).collect();
        if parts.len() < 2 {
            bail!("direct binding `{spec}` must include ctrl or alt");
        }
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        for &m in &parts[..parts.len() - 1] {
            match m {
                "ctrl" | "control" => ctrl = true,
                "alt" | "meta" => alt = true,
                "shift" => shift = true,
                other => bail!("unsupported modifier `{other}` in `{spec}`"),
            }
        }
        if !ctrl && !alt {
            bail!("direct binding `{spec}` must include ctrl or alt");
        }
        let key = parts[parts.len() - 1];
        let mut chars = key.chars();
        let ch = match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_ascii_graphic() => c,
            _ => bail!("unsupported key `{key}` in `{spec}`"),
        };
        Ok(Some(Self {
            ctrl,
            alt,
            shift,
            ch,
        }))
    }
}

impl KeysConfig {
    pub fn parsed_direct_chords(&self) -> Result<Vec<(DirectAction, DirectChord)>> {
        let groups: &[(DirectAction, &[String])] = &[
            (DirectAction::FocusLeft, &self.focus_pane_left),
            (DirectAction::FocusDown, &self.focus_pane_down),
            (DirectAction::FocusUp, &self.focus_pane_up),
            (DirectAction::FocusRight, &self.focus_pane_right),
            (DirectAction::ToggleSidebar, &self.toggle_sidebar),
            (DirectAction::Goto, &self.goto),
            (DirectAction::NextAttention, &self.next_attention),
        ];
        let mut out = Vec::new();
        for &(action, specs) in groups {
            for spec in specs {
                if let Some(chord) = DirectChord::parse_optional(spec)? {
                    out.push((action, chord));
                }
            }
        }
        Ok(out)
    }
}

/// Parsed prefix chord (currently supports `ctrl+<ascii>` or `alt+<ascii>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrefixKey {
    pub ctrl: bool,
    pub alt: bool,
    pub ch: char,
}

impl PrefixKey {
    pub fn parse(spec: &str) -> Result<Self> {
        let lower = spec.trim().to_ascii_lowercase();
        let parts: Vec<&str> = lower.split('+').filter(|p| !p.is_empty()).collect();
        if parts.is_empty() {
            bail!("empty prefix keybinding");
        }
        let mut ctrl = false;
        let mut alt = false;
        for &m in &parts[..parts.len() - 1] {
            match m {
                "ctrl" | "control" => ctrl = true,
                "alt" | "meta" => alt = true,
                other => bail!("unsupported prefix modifier `{other}` in `{spec}`"),
            }
        }
        let key = parts[parts.len() - 1];
        let mut chars = key.chars();
        let ch = match (chars.next(), chars.next()) {
            (Some(c), None) if c.is_ascii_graphic() => c,
            _ => bail!("unsupported prefix key `{key}` in `{spec}`"),
        };
        if !ctrl && !alt {
            bail!("prefix key `{spec}` must include ctrl or alt");
        }
        if ctrl && !alt && matches!(ch, 'i' | 'm' | '[') {
            bail!(
                "prefix key `{spec}` cannot be distinguished from Tab/Enter/Esc on legacy terminals"
            );
        }
        Ok(Self { ctrl, alt, ch })
    }
}

impl Config {
    pub fn default_path() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME")
            && !xdg.trim().is_empty()
        {
            return Some(PathBuf::from(xdg).join("rtui/config.toml"));
        }
        std::env::var("HOME")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .map(|h| PathBuf::from(h).join(".config/rtui/config.toml"))
    }

    pub fn load(explicit: Option<&Path>) -> Result<Self> {
        let path = match explicit {
            Some(p) => p.to_path_buf(),
            None => match Self::default_path() {
                Some(p) if p.exists() => p,
                _ => return Ok(Self::default()),
            },
        };
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read config {}", path.display()))?;
        let cfg: Self = toml::from_str(&text)
            .with_context(|| format!("failed to parse config {}", path.display()))?;
        cfg.validate()?;
        Ok(cfg)
    }

    pub fn validate(&self) -> Result<()> {
        PrefixKey::parse(&self.keys.prefix)?;
        self.keys.parsed_direct_chords()?;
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

    pub fn prefix_key(&self) -> Result<PrefixKey> {
        PrefixKey::parse(&self.keys.prefix)
    }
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
    fn default_config_is_valid_and_serializes() {
        let cfg = Config::default();
        cfg.validate().unwrap();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let parsed: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg, parsed);
    }

    #[test]
    fn prefix_parsing_validates_modifiers_and_key() {
        assert_eq!(
            PrefixKey::parse("ctrl+b").unwrap(),
            PrefixKey {
                ctrl: true,
                alt: false,
                ch: 'b'
            }
        );
        assert_eq!(
            PrefixKey::parse("Alt+A").unwrap(),
            PrefixKey {
                ctrl: false,
                alt: true,
                ch: 'a'
            }
        );
        assert!(PrefixKey::parse("b").is_err());
        assert!(PrefixKey::parse("ctrl+enter").is_err());
        assert!(PrefixKey::parse("ctrl+i").is_err());
        assert!(PrefixKey::parse("ctrl+m").is_err());
        assert!(PrefixKey::parse("ctrl+[").is_err());
    }
}
