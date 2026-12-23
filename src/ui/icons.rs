//! Pane-header button glyphs. Every glyph was checked to fit, centred, inside
//! one cell of both JetBrainsMono Nerd Font and Nerd Font Mono: the non-Mono variant draws many
//! icons (e.g. the codicon split icons) wider than a cell and left-anchored, so they look
//! off-centre. The split buttons therefore use JetBrains Mono's own box glyphs in every set.

use crate::ui::layout::HeaderButton;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum IconSet {
    #[default]
    Nerd,
    Unicode,
    Ascii,
}

impl IconSet {
    pub fn parse(s: &str) -> Self {
        match s {
            "unicode" => Self::Unicode,
            "ascii" => Self::Ascii,
            _ => Self::Nerd,
        }
    }

    pub fn button(self, b: HeaderButton, zoomed: bool) -> &'static str {
        use HeaderButton::*;
        match (self, b) {
            (Self::Nerd | Self::Unicode, SplitRight) => "◫",
            (Self::Nerd | Self::Unicode, SplitDown) => "⊟",
            (Self::Nerd, Zoom) if zoomed => "\u{f0294}", // nf-md-fullscreen_exit
            (Self::Nerd, Zoom) => "\u{f0293}",           // nf-md-fullscreen
            (Self::Nerd, Close) => "\u{f0156}",          // nf-md-close
            (Self::Unicode, Zoom) if zoomed => "⊡",
            (Self::Unicode, Zoom) => "□",
            (Self::Unicode, Close) => "×",
            (Self::Ascii, SplitRight) => "|",
            (Self::Ascii, SplitDown) => "-",
            (Self::Ascii, Zoom) => "z",
            (Self::Ascii, Close) => "x",
        }
    }

    /// Arrow of a sidebar heading that collapses.
    pub fn disclosure(self, collapsed: bool) -> &'static str {
        match (self, collapsed) {
            (Self::Ascii, true) => ">",
            (Self::Ascii, false) => "v",
            (_, true) => "▶",
            (_, false) => "▼",
        }
    }

    /// Glyph of the button that opens the settings. `⚙` is missing from common monospace fonts,
    /// and the replacement gets cut off.
    pub fn settings(self) -> &'static str {
        match self {
            Self::Nerd => "\u{f0493}", // nf-md-cog
            Self::Unicode => "≡",
            Self::Ascii => "=",
        }
    }

    /// Glyph for buttons that open the command palette.
    pub fn palette(self) -> &'static str {
        match self {
            Self::Ascii => ">",
            _ => "⌘",
        }
    }
}
