use crate::{
    input::keys::UiMode,
    rex::{
        activity::ProgramState,
        host::{ConnectionStatus, HostSnapshot},
    },
    ui::{
        layout::{ComputedLayout, MinimizedLayerChipSlot, TabSlot},
        sidebar::state_badge,
        terminal::sanitize_label,
    },
};
use ratatui::{
    Frame as RatatuiFrame,
    layout::Rect,
    style::{Color, Modifier, Style},
};

/// Draw the 1-row top tab strip (windows in server order with per-tab rolled-up activity glyph +
/// OSC 9;4 progress, `[+]` button, and right-aligned mode/zoom/health chips).
pub fn draw_tab_bar(
    f: &mut RatatuiFrame<'_>,
    snap: &HostSnapshot,
    layout: &mut ComputedLayout,
    mode: &UiMode,
    tab_numbers: bool,
    icons: crate::ui::icons::IconSet,
) {
    let area = layout.tab_bar_rect;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let buf = f.buffer_mut();
    let bar_bg = Style::default().fg(Color::Gray).bg(Color::Black);
    for x in area.x..area.x + area.width {
        if let Some(cell) = buf.cell_mut((x, area.y)) {
            cell.reset();
            cell.set_symbol(" ").set_style(bar_bg);
        }
    }

    let mut chips: Vec<(String, Style)> = Vec::new();
    if let Some(chip) = mode.chip_label() {
        chips.push((
            format!(" {chip} "),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if snap.active_prompt.is_some() {
        chips.push((
            " PROMPT ".to_owned(),
            Style::default()
                .fg(Color::White)
                .bg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if snap.zoomed_block_id.is_some() || snap.floating_zoomed_block_id.is_some() {
        chips.push((
            " ZOOM ".to_owned(),
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if snap.input_stalled {
        chips.push((
            " INPUT STALLED ".to_owned(),
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        ));
    }
    match &snap.status {
        ConnectionStatus::Stale => chips.push((
            " STALE ".to_owned(),
            Style::default().fg(Color::Black).bg(Color::Yellow),
        )),
        ConnectionStatus::Reconnecting(_) => chips.push((
            " RECONNECTING ".to_owned(),
            Style::default().fg(Color::Black).bg(Color::Yellow),
        )),
        ConnectionStatus::NeedsPairing(_) => chips.push((
            " PAIR ".to_owned(),
            Style::default()
                .fg(Color::White)
                .bg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        )),
        ConnectionStatus::NoServer(_) => chips.push((
            " OFFLINE ".to_owned(),
            Style::default().fg(Color::White).bg(Color::Red),
        )),
        ConnectionStatus::Connecting => chips.push((
            " CONNECTING ".to_owned(),
            Style::default().fg(Color::Black).bg(Color::Gray),
        )),
        ConnectionStatus::Connected => {}
    }

    let mut right_edge = area.x + area.width;
    // Far right: palette button.
    if area.width >= 30 {
        let r = Rect::new(right_edge - 3, area.y, 3, 1);
        buf.set_string(
            r.x,
            r.y,
            format!(" {} ", icons.palette()),
            Style::default().fg(Color::White).bg(Color::DarkGray),
        );
        layout.palette_btns.push(r);
        right_edge -= 4;
    }
    for (text, style) in chips.into_iter().rev() {
        let w = display_width(&text) as u16;
        if right_edge.saturating_sub(area.x) < w + 1 {
            break;
        }
        right_edge -= w;
        buf.set_string(right_edge, area.y, &text, style);
        right_edge = right_edge.saturating_sub(1);
    }

    // Clickable chips for minimized floating layers (restore + focus on click).
    for layer in snap.floating_layers.iter().filter(|l| l.minimized).rev() {
        let text = format!(" [v {}] ", sanitize_label(&layer.title, 12));
        let w = display_width(&text) as u16;
        if right_edge.saturating_sub(area.x) < w + 6 {
            break;
        }
        right_edge -= w;
        let rect = Rect::new(right_edge, area.y, w, 1);
        buf.set_string(
            right_edge,
            area.y,
            &text,
            Style::default()
                .fg(Color::Black)
                .bg(Color::LightCyan)
                .add_modifier(Modifier::BOLD),
        );
        layout.minimized_layer_chips.push(MinimizedLayerChipSlot {
            layer_id: layer.layer_id.clone(),
            rect,
        });
        right_edge = right_edge.saturating_sub(1);
    }

    let mut x = area.x;
    let tab_limit = right_edge.saturating_sub(4);
    for (idx, win) in snap.windows.iter().enumerate() {
        if x >= tab_limit {
            break;
        }
        let prefix = if tab_numbers && idx < 9 {
            format!("{}:", idx + 1)
        } else {
            String::new()
        };
        let state_suffix = if win.state != ProgramState::Idle || win.unseen_bell {
            let (g, _) = state_badge(win.state, win.unseen_bell);
            format!(" {g}")
        } else {
            String::new()
        };
        let prog_suffix = win
            .progress
            .map(|p| format!(" {}", p.short_label()))
            .unwrap_or_default();
        let zoom_mark = if win.zoomed { " [Z]" } else { "" };
        let clean_name = sanitize_label(&win.label, 16);
        let pill = format!(" {prefix}{clean_name}{state_suffix}{prog_suffix}{zoom_mark} ");
        let pill_w = display_width(&pill) as u16;
        let style = tab_style(win.active, win.state, win.unseen_bell);

        if x + pill_w > tab_limit {
            let avail = tab_limit.saturating_sub(x);
            if avail < 4 {
                break;
            }
            let truncated = sanitize_label(&pill, usize::from(avail));
            buf.set_string(x, area.y, &truncated, style);
            layout.tabs.push(TabSlot {
                window_id: win.window_id.clone(),
                rect: Rect::new(x, area.y, avail, 1),
            });
            x += avail + 1;
            break;
        }
        buf.set_string(x, area.y, &pill, style);
        layout.tabs.push(TabSlot {
            window_id: win.window_id.clone(),
            rect: Rect::new(x, area.y, pill_w, 1),
        });
        x += pill_w + 1;
    }

    if x + 3 <= right_edge {
        let btn_rect = Rect::new(x, area.y, 3, 1);
        buf.set_string(
            btn_rect.x,
            btn_rect.y,
            " + ",
            Style::default().fg(Color::White).bg(Color::DarkGray),
        );
        layout.new_tab_btn = Some(btn_rect);
    }
}

fn tab_style(active: bool, state: ProgramState, unseen_bell: bool) -> Style {
    if active {
        return Style::default()
            .fg(Color::Black)
            .bg(Color::White)
            .add_modifier(Modifier::BOLD);
    }
    match state {
        ProgramState::Blocked => Style::default()
            .fg(Color::Black)
            .bg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
        ProgramState::Error => Style::default()
            .fg(Color::White)
            .bg(Color::Red)
            .add_modifier(Modifier::BOLD),
        ProgramState::Done => Style::default()
            .fg(Color::Black)
            .bg(Color::Green)
            .add_modifier(Modifier::BOLD),
        ProgramState::Working => Style::default().fg(Color::Cyan).bg(Color::DarkGray),
        ProgramState::Idle if unseen_bell => Style::default().fg(Color::Yellow).bg(Color::DarkGray),
        ProgramState::Idle => Style::default().fg(Color::Gray).bg(Color::DarkGray),
    }
}

fn display_width(s: &str) -> usize {
    let chars: Vec<char> = s.chars().collect();
    let mut total = 0usize;
    let mut i = 0;
    while i < chars.len() {
        let (consumed, w) = ghostty_vt::unicode::grapheme_width(&chars[i..]);
        total += usize::from(w);
        i += consumed.max(1);
    }
    total
}
