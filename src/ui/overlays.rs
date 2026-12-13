use crate::{
    input::keys::UiMode,
    rex::host::HostSnapshot,
    ui::terminal::{OuterCursor, sanitize_label},
};
use crate::rex::terminal::CursorShape;
use ratatui::{
    Frame as RatatuiFrame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

const HELP_ENTRIES: &[(&str, &str)] = &[
    ("c", "New tab (window)"),
    ("v / -", "Split pane right / below"),
    ("h / j / k / l", "Focus pane left / down / up / right"),
    ("H / J / K / L", "Swap pane left / down / up / right"),
    ("z", "Toggle zoom on focused pane"),
    ("x / X", "Close focused pane / active tab"),
    ("u", "Undo last close (pane, tab, or session)"),
    ("n / p / 1..9 / Tab", "Next / prev / numbered / last tab"),
    ("T", "Rename active tab"),
    ("N / W / D", "New / rename / destroy session"),
    ("b", "Toggle workspace sidebar"),
    ("r", "Retry stream / server connection"),
    ("q", "Detach (leave Rex sessions running)"),
    ("?", "Toggle this keybind help"),
];

/// Draw any active modal overlay (`Help`, `Prompt`, `Confirm`) centered over `total`.
/// Returns an `OuterCursor` when a text input prompt is active so the real terminal cursor tracks it.
pub fn draw_overlay(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    mode: &UiMode,
    snap: &HostSnapshot,
    prefix_label: &str,
) -> Option<OuterCursor> {
    match mode {
        UiMode::Help {
            filter,
            scroll,
            searching,
        } => {
            draw_help_overlay(f, total, filter, *scroll, *searching, snap, prefix_label);
            None
        }
        UiMode::Prompt {
            kind,
            input,
            cursor,
        } => draw_prompt_overlay(f, total, kind.title(), input, *cursor),
        UiMode::Confirm { message, .. } => {
            draw_confirm_overlay(f, total, message);
            None
        }
        UiMode::Terminal | UiMode::Prefix => None,
    }
}

fn centered_rect(total: Rect, width: u16, height: u16) -> Rect {
    let w = width.min(total.width.saturating_sub(2)).max(10).min(total.width);
    let h = height.min(total.height.saturating_sub(2)).max(3).min(total.height);
    let x = total.x + total.width.saturating_sub(w) / 2;
    let y = total.y + total.height.saturating_sub(h) / 2;
    Rect::new(x, y, w, h)
}

fn draw_help_overlay(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    filter: &str,
    scroll: usize,
    searching: bool,
    snap: &HostSnapshot,
    prefix_label: &str,
) {
    let area = centered_rect(total, 68, 22);
    f.render_widget(Clear, area);

    let needle = filter.to_ascii_lowercase();
    let mut lines: Vec<Line<'_>> = Vec::new();

    let search_header = if searching {
        format!("Filter: /{}_  (Enter done, Esc clear)", sanitize_label(filter, 32))
    } else if !filter.is_empty() {
        format!("Filter: `{}`  (/ edit, Esc clear)", sanitize_label(filter, 32))
    } else {
        format!("Prefix: `{prefix_label}`  (/ filter, j/k scroll, Esc/q close)")
    };
    lines.push(Line::from(Span::styled(
        search_header,
        Style::default().fg(Color::Yellow),
    )));
    lines.push(Line::raw(""));

    if !snap.shadowed_bindings.is_empty() {
        lines.push(Line::from(Span::styled(
            "Warning: prefix shadows Rex server keymap bindings:",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )));
        for b in &snap.shadowed_bindings {
            lines.push(Line::from(Span::styled(
                format!("  ! {}", sanitize_label(b, 58)),
                Style::default().fg(Color::Yellow),
            )));
        }
        lines.push(Line::raw(""));
    }

    for &(keys, desc) in HELP_ENTRIES {
        let full_key = format!("{prefix_label} {keys}");
        if !needle.is_empty()
            && !full_key.to_ascii_lowercase().contains(&needle)
            && !desc.to_ascii_lowercase().contains(&needle)
        {
            continue;
        }
        lines.push(Line::from(vec![
            Span::styled(
                format!("{full_key:<26}"),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(desc),
        ]));
    }

    let max_scroll = lines.len().saturating_sub(usize::from(area.height.saturating_sub(2)));
    let clamped_scroll = scroll.min(max_scroll) as u16;

    let widget = Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Keybindings ")
                .border_style(Style::default().fg(Color::Cyan)),
        )
        .scroll((clamped_scroll, 0));
    f.render_widget(widget, area);
}

fn draw_prompt_overlay(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    title: &str,
    input: &str,
    cursor_byte: usize,
) -> Option<OuterCursor> {
    let area = centered_rect(total, 56, 5);
    f.render_widget(Clear, area);

    let inner_w = usize::from(area.width.saturating_sub(2));
    let safe_cursor = cursor_byte.min(input.len());
    let prefix = &input[..safe_cursor];
    let prefix_w = display_width(prefix);
    let scroll_x = prefix_w.saturating_sub(inner_w.saturating_sub(1));

    let widget = Paragraph::new(vec![
        Line::raw(sanitize_label(input, 256)),
        Line::from(Span::styled(
            "Enter: confirm · Esc: cancel",
            Style::default().fg(Color::DarkGray),
        )),
    ])
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(format!(" {title} "))
            .border_style(Style::default().fg(Color::Yellow)),
    )
    .scroll((0, scroll_x as u16));
    f.render_widget(widget, area);

    if inner_w == 0 || area.height < 3 {
        return None;
    }
    let cursor_x = area.x + 1 + prefix_w.saturating_sub(scroll_x).min(inner_w.saturating_sub(1)) as u16;
    let cursor_y = area.y + 1;
    Some(OuterCursor {
        x: cursor_x,
        y: cursor_y,
        blinking: true,
        shape: CursorShape::Bar,
    })
}

fn draw_confirm_overlay(f: &mut RatatuiFrame<'_>, total: Rect, message: &str) {
    let area = centered_rect(total, 60, 5);
    f.render_widget(Clear, area);
    let widget = Paragraph::new(sanitize_label(message, 240))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(" Confirm ")
                .border_style(Style::default().fg(Color::Red)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(widget, area);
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
