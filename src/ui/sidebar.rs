use crate::{
    rex::{
        activity::ProgramState,
        host::HostSnapshot,
    },
    ui::{
        layout::{ComputedLayout, SidebarRowSlot},
        terminal::sanitize_label,
    },
};
use ratatui::{
    Frame as RatatuiFrame,
    layout::Rect,
    style::{Color, Modifier, Style},
};

/// Return unambiguous width-1 `(glyph, color)` for a rolled-up agent/program state.
pub fn state_badge(state: ProgramState, unseen_bell: bool) -> (&'static str, Color) {
    match state {
        ProgramState::Blocked => ("!", Color::Yellow),
        ProgramState::Error => ("x", Color::Red),
        ProgramState::Working => ("*", Color::Cyan),
        ProgramState::Done => ("+", Color::Green),
        ProgramState::Idle if unseen_bell => ("~", Color::Yellow),
        ProgramState::Idle => (".", Color::DarkGray),
    }
}

/// Draw the collapsible left workspace sidebar and vertical border, showing per-session rolled-up
/// agent status badges and attention counts, and populating `layout.sidebar_rows`.
pub fn draw_sidebar(
    f: &mut RatatuiFrame<'_>,
    snap: &HostSnapshot,
    layout: &mut ComputedLayout,
    prefix_label: &str,
    navigate_selected: Option<&str>,
) {
    let Some(area) = layout.sidebar_rect else {
        return;
    };
    let buf = f.buffer_mut();

    let bg_style = Style::default().fg(Color::Reset).bg(Color::Reset);
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.reset();
                cell.set_symbol(" ").set_style(bg_style);
            }
        }
    }

    let in_nav = navigate_selected.is_some();
    let header_raw = if in_nav {
        " Sessions [NAV]".to_owned()
    } else {
        format!(" Sessions ({prefix_label} b)")
    };
    let header_text = sanitize_label(&header_raw, usize::from(area.width));
    buf.set_string(
        area.x,
        area.y,
        &header_text,
        Style::default()
            .fg(if in_nav { Color::Yellow } else { Color::Cyan })
            .add_modifier(Modifier::BOLD),
    );

    for (row_y, s) in (area.y + 1..area.y + area.height).zip(snap.sessions.iter()) {
        let row_rect = Rect::new(area.x, row_y, area.width, 1);
        layout.sidebar_rows.push(SidebarRowSlot {
            session_id: s.session_id.clone(),
            rect: row_rect,
        });

        let (glyph, glyph_color) = state_badge(s.state, s.unseen_bell);
        let is_nav_sel = navigate_selected == Some(s.session_id.as_str());
        let row_bg = if is_nav_sel {
            Color::Yellow
        } else if s.active {
            Color::Cyan
        } else {
            Color::Reset
        };
        let highlighted = is_nav_sel || s.active;
        let base_style = if highlighted {
            Style::default()
                .fg(Color::Black)
                .bg(row_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White).bg(row_bg)
        };
        for x in row_rect.x..row_rect.x + row_rect.width {
            if let Some(cell) = buf.cell_mut((x, row_y)) {
                cell.set_symbol(" ").set_style(base_style);
            }
        }

        // Pair attention counts strictly with the highest *attention* state (never "2 working" or "2 ").
        let badge_text = if s.attention_count > 1 {
            let word = s
                .attention_state
                .map(ProgramState::short_word)
                .filter(|w| !w.is_empty())
                .unwrap_or("bell");
            format!("{} {word}", s.attention_count)
        } else if !s.state.short_word().is_empty() {
            s.state.short_word().to_owned()
        } else if s.unseen_bell {
            "bell".to_owned()
        } else {
            String::new()
        };
        let badge_cols = if badge_text.is_empty() || area.width < 18 {
            0
        } else {
            badge_text.len()
        };

        let glyph_style = if highlighted {
            base_style
        } else {
            Style::default()
                .fg(glyph_color)
                .add_modifier(Modifier::BOLD)
        };
        buf.set_string(area.x + 1, row_y, glyph, glyph_style);

        // Leave a 1-col gap BEFORE the right-aligned badge (and 1-col trailing margin).
        let reserved = if badge_cols > 0 { badge_cols + 2 } else { 0 };
        let max_label_cols = usize::from(area.width).saturating_sub(3 + reserved);
        let label = sanitize_label(&s.label, max_label_cols);
        buf.set_string(area.x + 3, row_y, &label, base_style);

        if badge_cols > 0 {
            let bx = area.x + area.width - (badge_cols as u16) - 1;
            let badge_style = if highlighted {
                base_style
            } else {
                Style::default().fg(glyph_color)
            };
            buf.set_string(bx, row_y, &badge_text, badge_style);
        }
    }

    if let Some(border_x) = layout.sidebar_border_x {
        let border_style = Style::default().fg(Color::DarkGray);
        for y in area.y..area.y + area.height {
            if let Some(cell) = buf.cell_mut((border_x, y)) {
                cell.reset();
                cell.set_symbol("│").set_style(border_style);
            }
        }
    }
}
