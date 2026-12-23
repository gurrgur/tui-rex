//! Chrome colours. Every colour tui-rex itself draws is a role here; pane contents keep the
//! colours their programs chose.

use crate::{config::ThemeConfig, ui::terminal::rgb_to_color};
use anyhow::{Result, bail};
use ratatui::{
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::{Block, Clear},
};
use std::sync::RwLock;

static THEME: RwLock<&Theme> = RwLock::new(&TERMINAL);

/// Change the theme; the next frame uses it. Leaks a few bytes, once per change the user makes.
pub fn set_theme(theme: Theme) {
    *THEME.write().unwrap_or_else(|e| e.into_inner()) = Box::leak(Box::new(theme));
}

/// The active theme.
pub fn theme() -> &'static Theme {
    *THEME.read().unwrap_or_else(|e| e.into_inner())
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
    /// Hints and secondary text on `bg`.
    dim,
    /// Lines between panes and around dialogs.
    border,
    /// Focus ring of floating layers, the default dialog button, mode labels.
    accent,
    /// The selected row, active tab and focused pane header.
    active_bg,
    active_text,
    /// The button under the pointer (with `active_text`).
    hover_bg,
    /// The sidebar row under the pointer, which keeps its text colours.
    row_hover_bg,
    /// Tab bar, status bar and the headers of unfocused panes.
    bar_bg,
    bar_text,
    button_bg,
    button_text,
    success,
    warning,
    error,
    /// Text on `accent` and `warning`.
    badge_text,
    /// Destructive buttons and failure labels.
    danger_bg,
    danger_text,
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

/// The terminal's own colours, for terminals whose background is unknown or unusual.
static TERMINAL: Theme = Theme {
    bg: Color::Reset,
    text: Color::Reset,
    dim: Color::DarkGray,
    border: Color::DarkGray,
    accent: Color::Cyan,
    active_bg: Color::DarkGray,
    active_text: Color::White,
    hover_bg: Color::Indexed(244),
    // Unknown background: `row_hover` underlines instead.
    row_hover_bg: Color::Reset,
    bar_bg: Color::Black,
    bar_text: Color::Gray,
    button_bg: Color::DarkGray,
    button_text: Color::White,
    success: Color::Green,
    warning: Color::Yellow,
    error: Color::Red,
    badge_text: Color::Black,
    danger_bg: Color::Indexed(88),
    danger_text: Color::White,
    selection_bg: Color::LightBlue,
    selection_text: Color::Black,
    scroll_track: Color::Indexed(238),
    scroll_thumb: Color::Indexed(243),
    scroll_thumb_focused: Color::Indexed(248),
    drop_valid: rgb(0x263f5e),
    drop_invalid: rgb(0x5c2428),
};

// `dark` and `light` follow libadwaita: neutral grey surfaces, selection as a grey step, and
// colour only for status, focus rings and default buttons.
const DARK: Theme = Theme {
    bg: rgb(0x28282c),
    text: rgb(0xe6e6e8),
    dim: rgb(0x98989e),
    border: rgb(0x4a4a50),
    accent: rgb(0x78aeed),
    active_bg: rgb(0x45454b),
    active_text: rgb(0xffffff),
    hover_bg: rgb(0x5a5a61),
    row_hover_bg: rgb(0x323237),
    bar_bg: rgb(0x2e2e32),
    bar_text: rgb(0xc0c0c5),
    button_bg: rgb(0x3d3d42),
    button_text: rgb(0xffffff),
    success: rgb(0x78e9ab),
    warning: rgb(0xffc252),
    error: rgb(0xff938c),
    badge_text: rgb(0x1d1d20),
    danger_bg: rgb(0xc01c28),
    danger_text: rgb(0xffffff),
    selection_bg: rgb(0x2b4f7d),
    selection_text: rgb(0xffffff),
    scroll_track: rgb(0x3a3a3f),
    scroll_thumb: rgb(0x6a6a70),
    scroll_thumb_focused: rgb(0x98989e),
    drop_valid: rgb(0x263f5e),
    drop_invalid: rgb(0x5c2428),
};

const LIGHT: Theme = Theme {
    bg: rgb(0xf3f3f5),
    text: rgb(0x2e2e33),
    dim: rgb(0x6c6c72),
    border: rgb(0xc8c8cd),
    accent: rgb(0x0461be),
    active_bg: rgb(0xd6d6da),
    active_text: rgb(0x1a1a1e),
    hover_bg: rgb(0xc4c4c9),
    row_hover_bg: rgb(0xe8e8eb),
    bar_bg: rgb(0xebebed),
    bar_text: rgb(0x505056),
    button_bg: rgb(0xdedee2),
    button_text: rgb(0x2e2e33),
    success: rgb(0x007c3d),
    warning: rgb(0x905400),
    error: rgb(0xc30000),
    badge_text: rgb(0xffffff),
    danger_bg: rgb(0xc01c28),
    danger_text: rgb(0xffffff),
    selection_bg: rgb(0xb9d5f7),
    selection_text: rgb(0x1a1a1e),
    scroll_track: rgb(0xdcdce0),
    scroll_thumb: rgb(0xb4b4ba),
    scroll_thumb_focused: rgb(0x8c8c93),
    drop_valid: rgb(0xcfe1f9),
    drop_invalid: rgb(0xf7cfd1),
};

const fn rgb(v: u32) -> Color {
    Color::Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
}

impl Theme {
    /// Build the configured theme. Unknown roles are skipped here; `Config` warns about them.
    ///
    /// `background` is the terminal's, if it told us; `auto` picks the matching theme.
    pub fn from_config(
        cfg: &ThemeConfig,
        truecolor: bool,
        background: Option<(u8, u8, u8)>,
    ) -> Result<Self> {
        let name = match cfg.name.as_str() {
            "auto" => Self::matching(background),
            name => name,
        };
        let mut theme = match name {
            "terminal" => TERMINAL,
            "dark" => DARK,
            "light" => LIGHT,
            other => bail!("invalid theme.name `{other}` (expected auto|dark|light|terminal)"),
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

    /// The theme `auto` picks for a terminal with this background.
    pub fn matching(background: Option<(u8, u8, u8)>) -> &'static str {
        match background {
            Some((r, g, b)) => {
                let luma = 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b);
                if luma > 127_500 { "light" } else { "dark" }
            }
            None => "terminal",
        }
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

    /// Text on the tab bar, status bar and unfocused pane headers.
    pub fn bar(&self) -> Style {
        Style::new().fg(self.bar_text).bg(self.bar_bg)
    }

    pub fn hover(&self) -> Style {
        Style::new().fg(self.active_text).bg(self.hover_bg)
    }

    /// Changes only the background, or underlines where that isn't known.
    pub fn row_hover(&self) -> Style {
        match self.row_hover_bg {
            Color::Reset => Style::new().add_modifier(Modifier::UNDERLINED),
            bg => Style::new().bg(bg),
        }
    }

    /// Bold section heading.
    pub fn heading(&self) -> Style {
        self.base().add_modifier(Modifier::BOLD)
    }

    /// Bold label that wants attention.
    pub fn warning_badge(&self) -> Style {
        badge(self.badge_text, self.warning)
    }

    /// Bold label for a failure or a destructive action.
    pub fn danger_badge(&self) -> Style {
        badge(self.danger_text, self.danger_bg)
    }

    /// Bold label for a mode, or the default button of a dialog.
    pub fn accent_badge(&self) -> Style {
        badge(self.badge_text, self.accent)
    }
}

fn badge(fg: Color, bg: Color) -> Style {
    Style::new().fg(fg).bg(bg).add_modifier(Modifier::BOLD)
}

/// Frame of a dialog or menu.
pub fn dialog_block<'a>(title: impl Into<ratatui::widgets::block::Title<'a>>) -> Block<'a> {
    Block::bordered()
        .title(title)
        .title_style(theme().heading())
        .border_style(Style::new().fg(theme().border))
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
        let t = Theme::from_config(&cfg("dark", &[("accent", "#ff8800")]), true, None).unwrap();
        assert_eq!(t.accent, Color::Rgb(0xff, 0x88, 0));
        assert_eq!(t.text, DARK.text);
        assert!(Theme::from_config(&cfg("dark", &[("accent", "orangeish")]), true, None).is_err());
        assert!(Theme::from_config(&cfg("solarized", &[]), true, None).is_err());
    }

    #[test]
    fn auto_follows_the_terminal_background() {
        let auto = |bg| Theme::from_config(&cfg("auto", &[]), true, bg).unwrap();
        assert_eq!(auto(Some((0xff, 0xff, 0xff))), LIGHT);
        assert_eq!(auto(Some((0xfd, 0xf6, 0xe3))), LIGHT);
        assert_eq!(auto(Some((0x00, 0x2b, 0x36))), DARK);
        assert_eq!(auto(None), TERMINAL);
    }

    #[test]
    fn no_rgb_without_truecolor() {
        for name in ["terminal", "dark", "light"] {
            let t = Theme::from_config(&cfg(name, &[]), false, None).unwrap();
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
                ("dim", t.dim, t.bg, 4.5),
                ("accent", t.accent, t.bg, 4.5),
                ("warning", t.warning, t.bg, 4.5),
                ("success", t.success, t.bg, 4.5),
                ("active", t.active_text, t.active_bg, 4.5),
                ("working on active", t.success, t.active_bg, 3.0),
                ("done on active", t.warning, t.active_bg, 3.0),
                ("bar", t.bar_text, t.bar_bg, 4.5),
                ("bar warning", t.warning, t.bar_bg, 4.5),
                ("bar error", t.error, t.bar_bg, 4.5),
                ("row hover", t.text, t.row_hover_bg, 4.5),
                ("row hover dim", t.dim, t.row_hover_bg, 4.0),
                ("row hover warning", t.warning, t.row_hover_bg, 4.5),
                ("hover", t.active_text, t.hover_bg, 4.5),
                ("button", t.button_text, t.button_bg, 4.5),
                ("accent badge", t.badge_text, t.accent, 4.5),
                ("warning badge", t.badge_text, t.warning, 4.5),
                ("error", t.error, t.bg, 4.5),
                ("danger", t.danger_text, t.danger_bg, 4.5),
                ("selection", t.selection_text, t.selection_bg, 4.5),
            ] {
                let (a, b) = (lum(fg), lum(bg));
                let ratio = (a.max(b) + 0.05) / (a.min(b) + 0.05);
                assert!(ratio >= min, "{name} {what}: {ratio:.2}");
            }
        }
    }
}
