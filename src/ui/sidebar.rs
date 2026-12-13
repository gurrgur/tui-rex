use crate::{
    rex::{
        activity::ProgramState,
        host::{ConnectionStatus, HostSnapshot},
        state::SessionItem,
    },
    ui::{
        layout::{ComputedLayout, SidebarHostSlot, SidebarRowSlot},
        terminal::sanitize_label,
    },
};
use ratatui::{
    Frame as RatatuiFrame,
    layout::Rect,
    style::{Color, Modifier, Style},
};

/// `(glyph, color)` for a rolled-up agent/program state. `●` is East Asian ambiguous width:
/// one cell everywhere except terminals set to treat ambiguous characters as wide.
pub fn state_badge(state: ProgramState, unseen_bell: bool) -> (&'static str, Color) {
    match state {
        ProgramState::Blocked => ("!", Color::Yellow),
        ProgramState::Error => ("x", Color::Red),
        // Coloured dots: an agent is working (green) / all agents are done (yellow).
        ProgramState::Working => ("●", Color::Green),
        ProgramState::Done => ("●", Color::Yellow),
        ProgramState::Idle if unseen_bell => ("~", Color::Yellow),
        ProgramState::Idle => ("·", Color::DarkGray),
    }
}

/// Whether `state` is shown as a coloured dot (working / done).
pub fn is_dot(state: ProgramState) -> bool {
    matches!(state, ProgramState::Working | ProgramState::Done)
}

/// Draw the collapsible left workspace sidebar and vertical border, showing per-session rolled-up
/// agent status badges and attention counts, and populating `layout.sidebar_rows`.
pub fn draw_sidebar(
    f: &mut RatatuiFrame<'_>,
    snap: &HostSnapshot,
    layout: &mut ComputedLayout,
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

    let header_text = sanitize_label(" Sessions", usize::from(area.width));
    buf.set_string(
        area.x,
        area.y,
        &header_text,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );
    let btn_style = Style::default().fg(Color::White).bg(Color::DarkGray);
    let multi_host = snap.host_groups.len() > 1;
    // `+` on the title creates a session on the active host (per-host `+` when multi-host).
    if !multi_host && area.width >= 12 {
        let r = Rect::new(area.x + area.width - 3, area.y, 3, 1);
        buf.set_string(r.x, r.y, " + ", btn_style);
        layout.new_session_btns.push((r, None));
    }

    let mut row_y = area.y + 1;
    if multi_host {
        for group in &snap.host_groups {
            if row_y >= area.y + area.height {
                break;
            }
            let host_rect = Rect::new(area.x, row_y, area.width, 1);
            layout.sidebar_hosts.push(SidebarHostSlot {
                host_id: group.host_id.clone(),
                rect: host_rect,
            });
            let arrow = if group.collapsed { ">" } else { "v" };
            let status_tag = match &group.status {
                ConnectionStatus::Connected => String::new(),
                ConnectionStatus::Stale => " [stale]".into(),
                ConnectionStatus::Connecting => " [..]".into(),
                ConnectionStatus::Reconnecting(_) => " [reconn]".into(),
                ConnectionStatus::NeedsPairing(_) => " [pair]".into(),
                ConnectionStatus::NoServer(_) => " [off]".into(),
            };
            let hdr_style = {
                let hdr_color = match &group.status {
                    ConnectionStatus::NeedsPairing(_) => Color::Magenta,
                    ConnectionStatus::NoServer(_) => Color::Red,
                    _ if group.active => Color::Cyan,
                    _ => Color::Gray,
                };
                Style::default().fg(hdr_color).add_modifier(Modifier::BOLD)
            };
            let hdr = format!(" {arrow} {}{status_tag}", group.label);
            buf.set_string(
                area.x,
                row_y,
                sanitize_label(&hdr, usize::from(area.width.saturating_sub(3))),
                hdr_style,
            );
            if area.width >= 12 {
                let r = Rect::new(area.x + area.width - 3, row_y, 3, 1);
                buf.set_string(r.x, r.y, " + ", btn_style);
                layout.new_session_btns.push((r, Some(group.host_id.clone())));
            }
            row_y += 1;

            if group.collapsed {
                continue;
            }
            row_y = draw_session_rows(buf, area, row_y, &group.host_id, &group.sessions, layout, true);
        }
    } else {
        draw_session_rows(buf, area, row_y, &snap.host_id, &snap.sessions, layout, false);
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

fn draw_session_rows(
    buf: &mut ratatui::buffer::Buffer,
    area: Rect,
    mut row_y: u16,
    host_id: &str,
    sessions: &[SessionItem],
    layout: &mut ComputedLayout,
    indented: bool,
) -> u16 {
    // Share one spacer between labels. Don't pad the start or end of the group.
    let padded = area.bottom().saturating_sub(row_y) >= 3;
    for (index, s) in sessions.iter().enumerate() {
        if row_y >= area.bottom() {
            break;
        }
        draw_session_row(buf, area, row_y, host_id, s, layout, indented);
        let gap_below = padded && index + 1 < sessions.len() && area.bottom() - row_y >= 3;
        if padded && s.active {
            let style = Style::default().fg(crate::ui::terminal::ACTIVE_STYLE.bg.unwrap_or(Color::Blue));
            for (y, glyph) in [
                (row_y.checked_sub(1).filter(|_| index > 0), "▄"),
                (gap_below.then(|| row_y + 1), "▀"),
            ] {
                if let Some(y) = y {
                    for x in area.x..area.right() {
                        if let Some(cell) = buf.cell_mut((x, y)) {
                            cell.set_symbol(glyph).set_style(style);
                        }
                    }
                }
            }
        }
        row_y = row_y.saturating_add(if gap_below { 2 } else { 1 });
        if padded && !gap_below && index + 1 < sessions.len() {
            return area.bottom();
        }
    }
    row_y
}

#[allow(clippy::too_many_arguments)]
fn draw_session_row(
    buf: &mut ratatui::buffer::Buffer,
    area: Rect,
    row_y: u16,
    host_id: &str,
    s: &SessionItem,
    layout: &mut ComputedLayout,
    indented: bool,
) {
    let row_rect = Rect::new(area.x, row_y, area.width, 1);
    layout.sidebar_rows.push(SidebarRowSlot {
        host_id: host_id.to_owned(),
        session_id: s.session_id.clone(),
        rect: row_rect,
    });

    let (glyph, glyph_color) = state_badge(s.state, s.unseen_bell);
    let highlighted = s.active;
    let base_style = if highlighted {
        crate::ui::terminal::ACTIVE_STYLE
    } else {
        Style::default().fg(Color::White).bg(Color::Reset)
    };
    for x in row_rect.x..row_rect.x + row_rect.width {
        if let Some(cell) = buf.cell_mut((x, row_y)) {
            cell.set_symbol(" ").set_style(base_style);
        }
    }

    // Working / done are shown by the coloured dot alone; words only for what needs attention.
    let attention = s.attention_state.filter(|st| !is_dot(*st));
    let badge_text = if s.attention_count > 1 && (attention.is_some() || s.unseen_bell) {
        let word = attention
            .map(ProgramState::short_word)
            .filter(|w| !w.is_empty())
            .unwrap_or("bell");
        format!("{} {word}", s.attention_count)
    } else if !is_dot(s.state) && !s.state.short_word().is_empty() {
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

    let glyph_x = area.x + if indented { 2 } else { 1 };
    let label_x = glyph_x + 2;
    // Dots keep their colour on the active row too; other glyphs take the row style.
    let glyph_style = if highlighted && !is_dot(s.state) {
        base_style
    } else if highlighted {
        base_style.fg(glyph_color)
    } else {
        Style::default()
            .fg(glyph_color)
            .add_modifier(Modifier::BOLD)
    };
    buf.set_string(glyph_x, row_y, glyph, glyph_style);

    let reserved = if badge_cols > 0 { badge_cols + 2 } else { 0 };
    let left_pad = usize::from(label_x.saturating_sub(area.x));
    let max_label_cols = usize::from(area.width).saturating_sub(left_pad + reserved);
    let label = sanitize_label(&s.label, max_label_cols);
    buf.set_string(label_x, row_y, &label, base_style);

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

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn active_session_extends_into_non_clickable_spacers() {
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.sessions = ["first", "active", "last"].into_iter().map(|label| SessionItem {
            session_id: label.into(),
            label: label.into(),
            active: label == "active",
            state: ProgramState::Idle,
            attention_state: None,
            blocked_kind: None,
            progress: None,
            unseen_bell: false,
            attention_count: 0,
        }).collect();
        let mut term = Terminal::new(TestBackend::new(30, 8)).unwrap();
        let mut layout = ComputedLayout {
            sidebar_rect: Some(Rect::new(0, 0, 30, 8)),
            ..Default::default()
        };
        term.draw(|f| draw_sidebar(f, &snap, &mut layout)).unwrap();
        let rows: Vec<_> = layout.sidebar_rows.iter().map(|r| (r.rect.y, r.rect.height)).collect();
        assert_eq!(rows, [(1, 1), (3, 1), (5, 1)]);
        let buf = term.backend().buffer();
        assert_eq!(buf[(0, 2)].symbol(), "▄");
        assert_eq!(buf[(0, 4)].symbol(), "▀");
        assert_eq!(buf[(0, 6)].symbol(), " ");
    }

    #[test]
    fn working_sessions_show_only_the_dot() {
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.sessions = vec![SessionItem {
            session_id: "s1".into(),
            label: "work".into(),
            active: false,
            state: ProgramState::Working,
            attention_state: None,
            blocked_kind: None,
            progress: None,
            unseen_bell: false,
            attention_count: 0,
        }];
        let mut term = Terminal::new(TestBackend::new(30, 4)).unwrap();
        term.draw(|f| {
            let mut layout = ComputedLayout {
                sidebar_rect: Some(Rect::new(0, 0, 30, 4)),
                ..Default::default()
            };
            draw_sidebar(f, &snap, &mut layout);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(!text.contains("working"), "{text}");
        assert!(buf.content().iter().any(|c| c.symbol() == "●" && c.fg == Color::Green));
    }
}
