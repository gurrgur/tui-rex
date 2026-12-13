//! Pane-header button glyphs (REDESIGN.md §5.1). Nerd Font codepoints were checked against
//! JetBrainsMono Nerd Font Mono; each glyph is assumed to be one cell wide.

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
            (Self::Nerd, SplitRight) => "\u{eb56}", // nf-cod-split_horizontal
            (Self::Nerd, SplitDown) => "\u{eb57}",  // nf-cod-split_vertical
            (Self::Nerd, Zoom) if zoomed => "\u{eb4d}", // nf-cod-screen_normal
            (Self::Nerd, Zoom) => "\u{eb4c}",       // nf-cod-screen_full
            (Self::Nerd, Menu) => "\u{eb94}",       // nf-cod-menu
            (Self::Nerd, Close) => "\u{ea76}",      // nf-cod-close
            (Self::Unicode, SplitRight) => "◫",
            (Self::Unicode, SplitDown) => "⊟",
            (Self::Unicode, Zoom) if zoomed => "▣",
            (Self::Unicode, Zoom) => "□",
            (Self::Unicode, Menu) => "≡",
            (Self::Unicode, Close) => "×",
            (Self::Ascii, SplitRight) => "|",
            (Self::Ascii, SplitDown) => "-",
            (Self::Ascii, Zoom) => "z",
            (Self::Ascii, Menu) => "=",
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
