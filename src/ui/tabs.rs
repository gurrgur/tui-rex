use crate::{
    input::keys::UiMode,
    rex::host::{ConnectionStatus, HostSnapshot},
    ui::{
        layout::{ComputedLayout, TabSlot},
        terminal::sanitize_label,
    },
};
use ratatui::{
    Frame as RatatuiFrame,
    layout::Rect,
    style::{Color, Modifier, Style},
};

/// Draw the 1-row top tab strip (windows in server order + `[+]` button + right-aligned mode and
/// health chips), populating `layout.tabs` and `layout.new_tab_btn`.
pub fn draw_tab_bar(
    f: &mut RatatuiFrame<'_>,
    snap: &HostSnapshot,
    layout: &mut ComputedLayout,
    mode: &UiMode,
    tab_numbers: bool,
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

    // Build right-aligned status chips first so we know how much width remains for tabs.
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
    if snap.zoomed_block_id.is_some() {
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
    for (text, style) in chips.into_iter().rev() {
        let w = display_width(&text) as u16;
        if right_edge.saturating_sub(area.x) < w + 1 {
            break;
        }
        right_edge -= w;
        buf.set_string(right_edge, area.y, &text, style);
        right_edge = right_edge.saturating_sub(1);
    }

    // Draw tab pills from left up to `right_edge - 4` (leaving space for ` + `).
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
        let zoom_mark = if win.zoomed { " [Z]" } else { "" };
        let clean_name = sanitize_label(&win.label, 18);
        let pill = format!(" {prefix}{clean_name}{zoom_mark} ");
        let pill_w = display_width(&pill) as u16;
        if x + pill_w > tab_limit {
            let avail = tab_limit.saturating_sub(x);
            if avail < 4 {
                break;
            }
            let truncated = sanitize_label(&pill, usize::from(avail));
            let style = tab_style(win.active);
            buf.set_string(x, area.y, &truncated, style);
            layout.tabs.push(TabSlot {
                window_id: win.window_id.clone(),
                rect: Rect::new(x, area.y, avail, 1),
            });
            x += avail + 1;
            break;
        }
        let style = tab_style(win.active);
        buf.set_string(x, area.y, &pill, style);
        layout.tabs.push(TabSlot {
            window_id: win.window_id.clone(),
            rect: Rect::new(x, area.y, pill_w, 1),
        });
        x += pill_w + 1;
    }

    // Trailing `[+]` new-tab button.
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

fn tab_style(active: bool) -> Style {
    if active {
        Style::default()
            .fg(Color::Black)
            .bg(Color::White)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(Color::Gray).bg(Color::DarkGray)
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
