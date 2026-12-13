//! Pane-header button glyphs (REDESIGN.md §5.1). Every glyph was checked to fit, centred, inside
//! one cell of both JetBrainsMono Nerd Font and Nerd Font Mono: the non-Mono variant draws many
//! icons (e.g. the codicon split icons) wider than a cell and left-anchored, so they look
//! off-centre. The split buttons therefore use JetBrains Mono's own box glyphs in every set.

use crate::ui::layout::HeaderButton;
use ratatui::{buffer::Buffer, layout::Rect, style::{Color, Style}};

pub(crate) fn draw_plus(buf: &mut Buffer, rect: Rect, icons: IconSet, fill: Color, surrounding: Color) {
    let body = Style::default().fg(Color::White).bg(fill);
    if icons == IconSet::Nerd {
        let cap = Style::default().fg(fill).bg(surrounding);
        buf.set_string(rect.x, rect.y, "\u{e0b6}", cap);
        buf.set_string(rect.x + 1, rect.y, "+", body);
        buf.set_string(rect.x + 2, rect.y, "\u{e0b4}", cap);
    } else {
        buf.set_string(rect.x, rect.y, " + ", body);
    }
}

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

    /// Glyph for buttons that open the command palette.
    pub fn palette(self) -> &'static str {
        match self {
            Self::Ascii => ">",
            _ => "⌘",
        }
    }
}
