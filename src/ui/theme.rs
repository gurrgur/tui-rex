//! Chrome colours. Every colour tui-rex itself draws is a role here; pane contents keep the
//! colours their programs chose.

use crate::{config::ThemeConfig, ui::terminal::rgb_to_color};
use anyhow::{Result, bail};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::Clear,
};
use std::sync::OnceLock;

static THEME: OnceLock<Theme> = OnceLock::new();

/// Set the theme once at startup, before anything is drawn.
pub fn set_theme(theme: Theme) {
    let _ = THEME.set(theme);
}

/// The active theme.
pub fn theme() -> &'static Theme {
    THEME.get_or_init(|| TERMINAL)
}

macro_rules! roles {
    ($($(#[$doc:meta])* $name:ident,)*) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct Theme {
            $($(#[$doc])* pub $name: Color,)*
        }

        impl Theme {
            /// Names a `[theme]` entry can override.
            pub const ROLES: &'static [&'static str] = &[$(stringify!($name)),*];

            fn role_mut(&mut self, name: &str) -> Option<&mut Color> {
                match name {
                    $(stringify!($name) => Some(&mut self.$name),)*
                    _ => None,
                }
            }

            fn map(self, f: impl Fn(Color) -> Color) -> Self {
                Self { $($name: f(self.$name),)* }
            }
        }
    };
}

roles! {
    /// Sidebar and dialog background.
    bg,
    /// Text on `bg`.
    text,
    /// Hints, borders and dividers.
    dim,
    /// Headings, dialog borders and highlighted rows.
    accent,
    /// Active session, tab and pane header.
    active_bg,
    active_text,
    /// Tab bar and status bar.
    bar_bg,
    bar_text,
    /// Buttons, inactive tabs and inactive pane headers.
    button_bg,
    button_text,
    success,
    warning,
    error,
    /// Prompts from Rex itself.
    prompt,
    /// Text on `accent` and `warning`.
    badge_text,
    /// Text on `error`, `prompt` and `danger_bg`.
    alert_text,
    /// The confirm button of a destructive dialog.
    danger_bg,
    selection_bg,
    selection_text,
    scroll_track,
    scroll_thumb,
    /// Scrollbar thumb of the focused pane.
    scroll_thumb_focused,
    /// Shading where a dragged pane would land, or can't.
    drop_valid,
    drop_invalid,
}

/// The terminal's own colours, so it follows the terminal's light or dark palette.
const TERMINAL: Theme = Theme {
    bg: Color::Reset,
    text: Color::Reset,
    dim: Color::DarkGray,
    accent: Color::Cyan,
    // xterm-256 colour 24 is fixed across terminal palettes (unlike `Blue`, which is often
    // bright) and keeps white text at ~6.9:1 contrast.
    active_bg: Color::Indexed(24),
    active_text: Color::Indexed(231),
    bar_bg: Color::Black,
    bar_text: Color::Gray,
    button_bg: Color::DarkGray,
    button_text: Color::White,
    success: Color::Green,
    warning: Color::Yellow,
    error: Color::Red,
    prompt: Color::Magenta,
    badge_text: Color::Black,
    alert_text: Color::White,
    danger_bg: Color::Indexed(88),
    selection_bg: Color::LightBlue,
    selection_text: Color::Black,
    scroll_track: Color::Indexed(238),
    scroll_thumb: Color::Indexed(243),
    scroll_thumb_focused: Color::Indexed(248),
    drop_valid: rgb(0x00465a),
    drop_invalid: rgb(0x5a1414),
};

const DARK: Theme = Theme {
    bg: rgb(0x16181d),
    text: rgb(0xd7dae0),
    dim: rgb(0x6b7280),
    accent: rgb(0x56b6c2),
    active_bg: rgb(0x005f87),
    active_text: rgb(0xffffff),
    bar_bg: rgb(0x1e2127),
    bar_text: rgb(0xb4bac5),
    button_bg: rgb(0x3a3f4b),
    button_text: rgb(0xe6e8ec),
    success: rgb(0x98c379),
    warning: rgb(0xe5c07b),
    error: rgb(0xc9484f),
    prompt: rgb(0x9a57b8),
    badge_text: rgb(0x16181d),
    alert_text: rgb(0xffffff),
    danger_bg: rgb(0x870000),
    selection_bg: rgb(0x7aa2f7),
    selection_text: rgb(0x16181d),
    scroll_track: rgb(0x3a3f4b),
    scroll_thumb: rgb(0x6b7280),
    scroll_thumb_focused: rgb(0xa9b0bd),
    drop_valid: rgb(0x00465a),
    drop_invalid: rgb(0x5a1414),
};

const LIGHT: Theme = Theme {
    bg: rgb(0xfafafa),
    text: rgb(0x24292f),
    dim: rgb(0x6e7781),
    accent: rgb(0x0b7285),
    active_bg: rgb(0xc4e0f5),
    active_text: rgb(0x0b3350),
    bar_bg: rgb(0xe4e7eb),
    bar_text: rgb(0x3d444d),
    button_bg: rgb(0xd0d5db),
    button_text: rgb(0x24292f),
    success: rgb(0x1a7f37),
    warning: rgb(0x8a5a00),
    error: rgb(0xcf222e),
    prompt: rgb(0x8250df),
    badge_text: rgb(0xffffff),
    alert_text: rgb(0xffffff),
    danger_bg: rgb(0xa40e26),
    selection_bg: rgb(0x9cc9ff),
    selection_text: rgb(0x24292f),
    scroll_track: rgb(0xd8dde3),
    scroll_thumb: rgb(0xaab2bd),
    scroll_thumb_focused: rgb(0x7a828e),
    drop_valid: rgb(0xb6e3ec),
    drop_invalid: rgb(0xf5c2c0),
};

const fn rgb(v: u32) -> Color {
    Color::Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

impl Theme {
    /// Build the configured theme. Unknown roles are skipped here; `Config` warns about them.
    pub fn from_config(cfg: &ThemeConfig, truecolor: bool) -> Result<Self> {
        let mut theme = match cfg.name.as_str() {
            "terminal" => TERMINAL,
            "dark" => DARK,
            "light" => LIGHT,
            other => bail!("invalid theme.name `{other}` (expected terminal|dark|light)"),
        };
        for (role, value) in &cfg.colors {
            let Some(slot) = theme.role_mut(role) else {
                continue;
            };
            *slot = value.parse().map_err(|_| {
                anyhow::anyhow!(
                    "invalid color `{value}` for theme.{role} (expected #rrggbb, 0-255 or a name like cyan)"
                )
            })?;
        }
        Ok(theme.map(|c| match c {
            Color::Rgb(r, g, b) => rgb_to_color(u32::from_be_bytes([0, r, g, b]), truecolor),
            c => c,
        }))
    }

    /// The one "active" look shared by the active session row, active tab and focused pane header.
    pub fn active(&self) -> Style {
        Style::new()
            .fg(self.active_text)
            .bg(self.active_bg)
            .add_modifier(Modifier::BOLD)
    }

    /// Plain chrome text on the chrome background.
    pub fn base(&self) -> Style {
        Style::new().fg(self.text).bg(self.bg)
    }

    pub fn button(&self) -> Style {
        Style::new().fg(self.button_text).bg(self.button_bg)
    }

    /// Bold label on a `warning` background.
    pub fn warning_badge(&self) -> Style {
        Style::new()
            .fg(self.badge_text)
            .bg(self.warning)
            .add_modifier(Modifier::BOLD)
    }

    /// Bold label on an `error` background.
    pub fn error_badge(&self) -> Style {
        Style::new()
            .fg(self.alert_text)
            .bg(self.error)
            .add_modifier(Modifier::BOLD)
    }

    /// Bold label on an `accent` background.
    pub fn accent_badge(&self) -> Style {
        Style::new()
            .fg(self.badge_text)
            .bg(self.accent)
            .add_modifier(Modifier::BOLD)
    }
}

/// Blank `area` for a dialog: whatever is below must not show through.
pub fn clear_dialog(f: &mut ratatui::Frame<'_>, area: Rect) {
    f.render_widget(Clear, area);
    f.buffer_mut().set_style(area, theme().base());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(name: &str, colors: &[(&str, &str)]) -> ThemeConfig {
        ThemeConfig {
            name: name.into(),
            colors: colors
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn overrides_apply_and_bad_values_are_rejected() {
        let t = Theme::from_config(&cfg("dark", &[("accent", "#ff8800")]), true).unwrap();
        assert_eq!(t.accent, Color::Rgb(0xff, 0x88, 0));
        assert_eq!(t.text, DARK.text);
        assert!(Theme::from_config(&cfg("dark", &[("accent", "orangeish")]), true).is_err());
        assert!(Theme::from_config(&cfg("solarized", &[]), true).is_err());
    }

    #[test]
    fn no_rgb_without_truecolor() {
        for name in ["terminal", "dark", "light"] {
            let t = Theme::from_config(&cfg(name, &[]), false).unwrap();
            t.map(|c| {
                assert!(!matches!(c, Color::Rgb(..)), "{name}: {c:?}");
                c
            });
        }
    }

    /// WCAG contrast of the text pairs the chrome draws, for the themes with fixed colours.
    #[test]
    fn dark_and_light_text_is_readable() {
        let lum = |c: Color| {
            let Color::Rgb(r, g, b) = c else {
                panic!("{c:?}")
            };
            let ch = |v: u8| {
                let v = f64::from(v) / 255.0;
                if v <= 0.03928 {
                    v / 12.92
                } else {
                    ((v + 0.055) / 1.055).powf(2.4)
                }
            };
            0.2126 * ch(r) + 0.7152 * ch(g) + 0.0722 * ch(b)
        };
        for (name, t) in [("dark", DARK), ("light", LIGHT)] {
            for (what, fg, bg, min) in [
                ("text", t.text, t.bg, 4.5),
                ("dim", t.dim, t.bg, 3.0),
                ("accent", t.accent, t.bg, 4.5),
                ("warning", t.warning, t.bg, 4.5),
                ("success", t.success, t.bg, 4.5),
                ("active", t.active_text, t.active_bg, 4.5),
                ("working on active", t.success, t.active_bg, 3.0),
                ("done on active", t.warning, t.active_bg, 3.0),
                ("bar", t.bar_text, t.bar_bg, 4.5),
                ("tab", t.bar_text, t.button_bg, 4.5),
                ("button", t.button_text, t.button_bg, 4.5),
                ("accent badge", t.badge_text, t.accent, 4.5),
                ("warning badge", t.badge_text, t.warning, 4.5),
                ("error badge", t.alert_text, t.error, 4.5),
                ("prompt badge", t.alert_text, t.prompt, 4.5),
                ("danger", t.alert_text, t.danger_bg, 4.5),
                ("selection", t.selection_text, t.selection_bg, 4.5),
            ] {
                let (a, b) = (lum(fg), lum(bg));
                let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(ratio >= min, "{name} {what}: {ratio:.2}");
            }
        }
    }
}
