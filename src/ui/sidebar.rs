use crate::{
    rex::{
        activity::{GotoEntry, ProgramState},
        host::{ConnectionStatus, HostSnapshot},
        state::SessionItem,
    },
    ui::{
        agents::{agents, describe},
        icons::IconSet,
        layout::{ComputedLayout, SidebarAgentSlot, SidebarHostSlot, SidebarRowSlot},
        tabs::display_width,
        terminal::{ellipsize, sanitize_label},
        theme::theme,
    },
};
use ratatui::{
    Frame as RatatuiFrame,
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
};

/// `(glyph, color)` for a rolled-up agent/program state. `●` is East Asian ambiguous width:
/// one cell everywhere except terminals set to treat ambiguous characters as wide.
pub fn state_badge(state: ProgramState, unseen_bell: bool) -> (&'static str, Color) {
    match state {
        ProgramState::Blocked => ("!", theme().warning),
        ProgramState::Error => ("x", theme().error),
        // Coloured dots: an agent is working (green) / all agents are done (yellow).
        ProgramState::Working => ("●", theme().success),
        ProgramState::Done => ("●", theme().warning),
        ProgramState::Idle if unseen_bell => ("~", theme().warning),
        ProgramState::Idle => ("·", theme().dim),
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
    agents_collapsed: bool,
    icons: IconSet,
    layout: &mut ComputedLayout,
) {
    let Some(area) = layout.sidebar_rect else {
        return;
    };
    let buf = f.buffer_mut();

    let bg_style = theme().base();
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
            .fg(theme().accent)
            .add_modifier(Modifier::BOLD),
    );
    let btn_style = Style::default()
        .fg(theme().button_text)
        .bg(theme().button_bg);
    let multi_host = snap.host_groups.len() > 1;
    // `+` on the title creates a session on the active host (per-host `+` when multi-host).
    if !multi_host && area.width >= 12 {
        let r = Rect::new(area.x + area.width - 3, area.y, 3, 1);
        buf.set_string(r.x, r.y, " + ", btn_style);
        layout.new_session_btns.push((r, None));
    }

    let agents = agents(snap);
    let session_rows = if multi_host {
        snap.host_groups
            .iter()
            .map(|g| 1 + if g.collapsed { 0 } else { g.sessions.len() })
            .sum()
    } else {
        snap.sessions.len()
    };
    let (sessions_h, agents_h) = split_heights(
        area.height,
        1 + session_rows,
        agents.len(),
        agents_collapsed,
    );
    // The last row says how many don't fit.
    let hidden = (1 + session_rows).saturating_sub(usize::from(sessions_h));
    let sessions_end = area.y + sessions_h - u16::from(hidden > 0 && sessions_h > 1);

    let mut row_y = area.y + 1;
    if multi_host {
        for group in &snap.host_groups {
            if row_y >= sessions_end {
                break;
            }
            let host_rect = Rect::new(area.x, row_y, area.width, 1);
            layout.sidebar_hosts.push(SidebarHostSlot {
                host_id: group.host_id.clone(),
                rect: host_rect,
            });
            let arrow = icons.disclosure(group.collapsed);
            let status_tag = match &group.status {
                ConnectionStatus::Connected => String::new(),
                ConnectionStatus::Stale => " [stale]".into(),
                ConnectionStatus::Connecting => " [..]".into(),
                ConnectionStatus::Reconnecting(_) => " [reconn]".into(),
                ConnectionStatus::AccessDenied(_) => " [denied]".into(),
                ConnectionStatus::NoServer(_) => " [off]".into(),
            };
            let hdr_style = {
                let hdr_color = match &group.status {
                    ConnectionStatus::AccessDenied(_) => theme().prompt,
                    ConnectionStatus::NoServer(_) => theme().error,
                    _ if group.active => theme().accent,
                    _ => theme().text,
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
                layout
                    .new_session_btns
                    .push((r, Some(group.host_id.clone())));
            }
            row_y += 1;

            if group.collapsed {
                continue;
            }
            for s in &group.sessions {
                if row_y >= sessions_end {
                    break;
                }
                draw_session_row(buf, area, row_y, &group.host_id, s, layout, true);
                row_y += 1;
            }
        }
    } else {
        for s in &snap.sessions {
            if row_y >= sessions_end {
                break;
            }
            draw_session_row(buf, area, row_y, &snap.host_id, s, layout, false);
            row_y += 1;
        }
    }

    if hidden > 0 && sessions_h > 1 {
        draw_more_row(buf, area, sessions_end, hidden + 1, layout);
    }
    if agents_h > 0 {
        // At the bottom, so it stays put as sessions come and go. At least one blank row
        // separates the lists.
        let h = agents_h - 1;
        let agents_area = Rect::new(area.x, area.bottom() - h, area.width, h);
        draw_agents(buf, agents_area, &agents, agents_collapsed, icons, layout);
    }

    if let Some(border_x) = layout.sidebar_border_x {
        let border_style = theme().base().fg(theme().dim);
        for y in area.y..area.y + area.height {
            if let Some(cell) = buf.cell_mut((border_x, y)) {
                cell.reset();
                cell.set_symbol("│").set_style(border_style);
            }
        }
    }
}

/// Rows for `(sessions, agents)` in `height`, given how many each would like. The agents part
/// includes the blank row above it. Agents take what sessions leave, or up to half when both are
/// long, and disappear when there are none.
fn split_heights(height: u16, sessions: usize, agents: usize, collapsed: bool) -> (u16, u16) {
    if agents == 0 || height < 6 {
        return (height, 0);
    }
    let h = usize::from(height);
    let want = 2 + if collapsed { 0 } else { agents };
    let agents_h = want.min(h.saturating_sub(sessions).max(h / 2));
    let sessions_h = sessions.min(h - agents_h);
    (sessions_h as u16, agents_h as u16)
}

fn draw_more_row(buf: &mut Buffer, area: Rect, y: u16, count: usize, layout: &mut ComputedLayout) {
    let text = sanitize_label(&format!("   +{count} more"), usize::from(area.width));
    buf.set_string(area.x, y, text, theme().base().fg(theme().dim));
    layout
        .sidebar_more
        .push(Rect::new(area.x, y, area.width, 1));
}

/// The collapsible agents list: a heading with a count, then one row per agent.
fn draw_agents(
    buf: &mut Buffer,
    area: Rect,
    agents: &[&GotoEntry],
    collapsed: bool,
    icons: IconSet,
    layout: &mut ComputedLayout,
) {
    let width = usize::from(area.width);
    let heading = Rect::new(area.x, area.y, area.width, 1);
    layout.agents_header = Some(heading);
    let arrow = icons.disclosure(collapsed);
    let bold = theme().base().add_modifier(Modifier::BOLD);
    buf.set_string(
        area.x,
        area.y,
        sanitize_label(&format!(" {arrow} Agents"), width),
        bold.fg(theme().accent),
    );
    // Collapsing must not hide that someone is waiting.
    let blocked = agents
        .iter()
        .filter(|e| e.state == ProgramState::Blocked)
        .count();
    let (count, style) = if blocked > 0 {
        (format!("{blocked} blocked "), bold.fg(theme().warning))
    } else {
        (format!("{} ", agents.len()), bold.fg(theme().dim))
    };
    if count.len() + 9 <= width {
        buf.set_string(area.right() - count.len() as u16, area.y, count, style);
    }
    if collapsed {
        return;
    }

    let room = usize::from(area.height - 1);
    let shown = if agents.len() > room {
        room.saturating_sub(1)
    } else {
        agents.len()
    };
    let mut y = area.y + 1;
    for e in &agents[..shown] {
        let (glyph, color) = state_badge(e.state, e.unseen_bell);
        buf.set_string(area.x + 1, y, glyph, bold.fg(color));
        // The pane name stands out; the focused pane's in the accent colour.
        let name = sanitize_label(&e.block_label, width.saturating_sub(3));
        let name_style = if e.is_active {
            bold.fg(theme().accent)
        } else {
            theme().base()
        };
        buf.set_string(area.x + 3, y, &name, name_style);
        let used = 3 + display_width(&name);
        let description = describe(e);
        let rest = description.strip_prefix(&e.block_label).unwrap_or("");
        buf.set_string(
            area.x + used as u16,
            y,
            ellipsize(rest, width.saturating_sub(used)),
            theme().base().fg(theme().dim),
        );
        layout.sidebar_agents.push(SidebarAgentSlot {
            host_id: e.host_id.clone(),
            session_id: e.session_id.clone(),
            window_id: e.window_id.clone(),
            block_id: e.block_id.clone(),
            description,
            rect: Rect::new(area.x, y, area.width, 1),
        });
        y += 1;
    }
    if shown < agents.len() && room > 0 {
        draw_more_row(buf, area, y, agents.len() - shown, layout);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_session_row(
    buf: &mut Buffer,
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
        theme().active()
    } else {
        Style::default().fg(theme().text).bg(theme().bg)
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
            draw_sidebar(f, &snap, false, IconSet::Unicode, &mut layout);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let text: String = buf.content().iter().map(|c| c.symbol()).collect();
        assert!(!text.contains("working"), "{text}");
        assert!(
            buf.content()
                .iter()
                .any(|c| c.symbol() == "●" && c.fg == Color::Green)
        );
    }

    fn agent(id: &str, state: ProgramState, msg: Option<&str>) -> GotoEntry {
        GotoEntry {
            host_id: "local".into(),
            host_label: "local".into(),
            session_id: "s1".into(),
            session_label: "work".into(),
            window_id: "w1".into(),
            window_label: "main".into(),
            block_id: id.into(),
            block_label: id.into(),
            app_name: Some("pi".into()),
            process_name: None,
            title: None,
            cwd: None,
            state,
            blocked_kind: None,
            status_msg: msg.map(str::to_owned),
            unseen_bell: false,
            is_active: false,
        }
    }

    fn render(snap: &HostSnapshot, collapsed: bool, h: u16) -> (Vec<String>, ComputedLayout) {
        let mut term = Terminal::new(TestBackend::new(40, h)).unwrap();
        let mut layout = ComputedLayout {
            sidebar_rect: Some(Rect::new(0, 0, 40, h)),
            ..Default::default()
        };
        term.draw(|f| draw_sidebar(f, snap, collapsed, IconSet::Unicode, &mut layout))
            .unwrap();
        let buf = term.backend().buffer();
        let rows = (0..h)
            .map(|y| (0..40).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .map(|r| r.trim_end().to_owned())
            .collect();
        (rows, layout)
    }

    fn session(id: &str) -> SessionItem {
        SessionItem {
            session_id: id.into(),
            label: id.into(),
            active: false,
            state: ProgramState::Idle,
            attention_state: None,
            blocked_kind: None,
            progress: None,
            unseen_bell: false,
            attention_count: 0,
        }
    }

    #[test]
    fn agents_list_puts_blocked_first_and_collapses_to_a_count() {
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.sessions = vec![session("work")];
        let mut shell = agent("fish", ProgramState::Idle, None);
        shell.app_name = None;
        snap.goto_entries = vec![
            shell,
            agent("one", ProgramState::Working, Some("running tests")),
            agent("two", ProgramState::Blocked, None),
        ];
        let (rows, layout) = render(&snap, false, 10);
        assert_eq!(rows[1], " · work");
        assert!(rows[2..7].iter().all(String::is_empty), "{rows:?}");
        assert!(rows[7].starts_with(" ▼ Agents") && rows[7].ends_with("1 blocked"));
        assert_eq!(rows[8], " ! two · work · blocked");
        assert_eq!(rows[9], " ● one · work · running tests");
        let ids: Vec<_> = layout.sidebar_agents.iter().map(|a| &a.block_id).collect();
        assert_eq!(ids, ["two", "one"]);

        let (rows, layout) = render(&snap, true, 10);
        assert!(rows[9].starts_with(" ▶ Agents") && rows[9].ends_with("1 blocked"));
        assert!(layout.sidebar_agents.is_empty());
        assert!(layout.agents_header.is_some());

        snap.goto_entries.truncate(1);
        let (_, layout) = render(&snap, false, 10);
        assert!(layout.agents_header.is_none(), "no heading without agents");
    }

    #[test]
    fn long_lists_share_the_sidebar_and_count_what_is_hidden() {
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.sessions = (0..9).map(|i| session(&format!("s{i}"))).collect();
        snap.goto_entries = (0..9)
            .map(|i| agent(&format!("a{i}"), ProgramState::Working, None))
            .collect();
        for h in 1..40 {
            let (rows, layout) = render(&snap, false, h);
            let more = |r: &String| {
                r.trim()
                    .strip_prefix('+')
                    .and_then(|r| r.strip_suffix(" more"))
                    .map(|n| n.parse::<usize>().unwrap())
            };
            let hidden: Vec<usize> = rows.iter().filter_map(more).collect();
            assert_eq!(hidden.len(), layout.sidebar_more.len());
            if h >= 6 {
                let shown = layout.sidebar_rows.len() + layout.sidebar_agents.len();
                assert_eq!(
                    shown + hidden.iter().sum::<usize>(),
                    18,
                    "height {h}: {rows:?}"
                );
                assert!(!layout.sidebar_agents.is_empty() || h < 8, "height {h}");
            }
        }
    }
}
