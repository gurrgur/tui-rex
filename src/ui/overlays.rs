use crate::{
    input::keys::UiMode,
    rex::{host::HostSnapshot, terminal::CursorShape},
    ui::terminal::{OuterCursor, sanitize_label},
};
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
    ("R", "Retry errored terminal streams"),
    ("q", "Detach (leave Rex sessions running)"),
    ("?", "Toggle this keybind help"),
];

/// Return total rendered line count in the Help overlay for scroll clamping.
pub fn help_line_count(filter: &str, snap: &HostSnapshot) -> usize {
    let needle = filter.to_ascii_lowercase();
    let mut count = 2; // filter header + blank line
    if !snap.shadowed_bindings.is_empty() {
        count += 2 + snap.shadowed_bindings.len();
    }
    for &(keys, desc) in HELP_ENTRIES {
        if needle.is_empty()
            || keys.to_ascii_lowercase().contains(&needle)
            || desc.to_ascii_lowercase().contains(&needle)
        {
            count += 1;
        }
    }
    count
}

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
    let w = width
        .min(total.width.saturating_sub(2))
        .max(10)
        .min(total.width);
    let h = height
        .min(total.height.saturating_sub(2))
        .max(3)
        .min(total.height);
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
        format!(
            "Filter: /{}_  (Enter done, Esc clear)",
            sanitize_label(filter, 32)
        )
    } else if !filter.is_empty() {
        format!(
            "Filter: `{}`  (/ edit, Esc clear)",
            sanitize_label(filter, 32)
        )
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

    let max_scroll = lines
        .len()
        .saturating_sub(usize::from(area.height.saturating_sub(2)));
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

/// Draw the Prompt overlay with cell-by-cell Ghostty `grapheme_width` horizontal scrolling on the
/// input row only (leaving the hint line un-scrolled and keeping cursor position exact for wide
/// CJK/emoji and combining marks).
fn draw_prompt_overlay(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    title: &str,
    input: &str,
    cursor_byte: usize,
) -> Option<OuterCursor> {
    let area = centered_rect(total, 56, 5);
    f.render_widget(Clear, area);

    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {title} "))
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return None;
    }

    let inner_w = usize::from(inner.width);
    let safe_cursor = cursor_byte.min(input.len());

    // Split `input` into `(grapheme_str, col_width, start_byte)` using Ghostty's `grapheme_width`.
    let char_indices: Vec<(usize, char)> = input.char_indices().collect();
    let only_chars: Vec<char> = char_indices.iter().map(|&(_, c)| c).collect();
    let mut graphemes: Vec<(&str, usize, usize)> = Vec::new();
    let mut idx = 0;
    while idx < only_chars.len() {
        let (consumed, width) = ghostty_vt::unicode::grapheme_width(&only_chars[idx..]);
        let step = consumed.max(1);
        let start_b = char_indices[idx].0;
        let end_b = char_indices
            .get(idx + step)
            .map_or(input.len(), |&(b, _)| b);
        graphemes.push((&input[start_b..end_b], usize::from(width), start_b));
        idx += step;
    }

    let cursor_col: usize = graphemes
        .iter()
        .take_while(|&&(_, _, start_b)| start_b < safe_cursor)
        .map(|&(_, w, _)| w)
        .sum();
    let scroll_x = cursor_col.saturating_sub(inner_w.saturating_sub(1));

    let buf = f.buffer_mut();
    let input_style = Style::default().fg(Color::White);
    let mut col_pos: usize = 0;
    for (g, w, _) in graphemes {
        if w == 0 {
            continue;
        }
        let next_col = col_pos + w;
        if next_col <= scroll_x {
            col_pos = next_col;
            continue;
        }
        if col_pos < scroll_x {
            // Wide grapheme straddling left edge: skip.
            col_pos = next_col;
            continue;
        }
        let rel_x = col_pos - scroll_x;
        if rel_x + w > inner_w {
            break;
        }
        let out_x = inner.x + rel_x as u16;
        if let Some(cell) = buf.cell_mut((out_x, inner.y)) {
            cell.set_symbol(g).set_style(input_style);
        }
        if w == 2
            && let Some(spacer) = buf.cell_mut((out_x + 1, inner.y))
        {
            spacer.set_skip(true);
        }
        col_pos = next_col;
    }

    // Hint row on inner.y + 1 stays fixed (never horizontally scrolled).
    if inner.height >= 2 {
        let hint = sanitize_label("Enter: confirm · Esc: cancel", inner_w);
        buf.set_string(
            inner.x,
            inner.y + 1,
            hint,
            Style::default().fg(Color::DarkGray),
        );
    }

    let cx = inner.x
        + cursor_col
            .saturating_sub(scroll_x)
            .min(inner_w.saturating_sub(1)) as u16;
    Some(OuterCursor {
        x: cx,
        y: inner.y,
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
