use crate::{
    rex::host::HostSnapshot,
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

/// Draw the collapsible left workspace sidebar and vertical border, populating
/// `layout.sidebar_rows` so clicks map 1:1 to rendered session rows.
pub fn draw_sidebar(
    f: &mut RatatuiFrame<'_>,
    snap: &HostSnapshot,
    layout: &mut ComputedLayout,
    prefix_label: &str,
) {
    let Some(area) = layout.sidebar_rect else {
        return;
    };
    let buf = f.buffer_mut();

    // Fill sidebar background cleanly.
    let bg_style = Style::default().fg(Color::Reset).bg(Color::Reset);
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.reset();
                cell.set_symbol(" ").set_style(bg_style);
            }
        }
    }

    // Header row (`Sessions`).
    let header_text = sanitize_label(
        &format!(" Sessions ({prefix_label} b)"),
        usize::from(area.width),
    );
    buf.set_string(
        area.x,
        area.y,
        &header_text,
        Style::default()
            .fg(Color::Cyan)
            .add_modifier(Modifier::BOLD),
    );

    // Session rows starting at y + 1.
    let max_label_cols = usize::from(area.width.saturating_sub(3));
    for (row_y, s) in (area.y + 1..area.y + area.height).zip(snap.sessions.iter()) {
        let row_rect = Rect::new(area.x, row_y, area.width, 1);
        layout.sidebar_rows.push(SidebarRowSlot {
            session_id: s.session_id.clone(),
            rect: row_rect,
        });

        let style = if s.active {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        for x in row_rect.x..row_rect.x + row_rect.width {
            if let Some(cell) = buf.cell_mut((x, row_y)) {
                cell.set_symbol(" ").set_style(style);
            }
        }
        let marker = if s.active { "▸" } else { "·" };
        let label = sanitize_label(&s.label, max_label_cols);
        buf.set_string(area.x + 1, row_y, format!("{marker} {label}"), style);
    }

    // Draw 1-cell vertical sidebar separator (draggable hit target).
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
