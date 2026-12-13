use crate::{
    input::{
        keys::{ContextMenuItem, UiMode, filtered_rex_prompt_items},
        palette::{self, Dest, PaletteEntry},
    },
    rex::{
        activity::{GotoFilter, ProgramState},
        host::HostSnapshot,
        prompt::{RexPrompt, RexPromptKind},
        terminal::CursorShape,
    },
    ui::{
        layout::{ComputedLayout, ContextMenuRowSlot, PaletteRowSlot},
        sidebar::state_badge,
        terminal::{OuterCursor, sanitize_label},
    },
};
use ratatui::{
    Frame as RatatuiFrame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};

const HELP_ENTRIES: &[(&str, &str)] = &[
    ("g", "Open Goto picker (all panes & agents)"),
    ("a", "Jump to next pane needing attention"),
    ("o", "Jump back in server focus history"),
    ("w", "Navigate sidebar (j/k, Enter, N/R/D)"),
    ("r", "Resize mode (h/j/k/l 5%, Shift 1%)"),
    ("[", "Copy / Yank mode (scrollback, search, prompt jumps)"),
    ("c", "New tab (window)"),
    ("v / -", "Split pane right / below"),
    ("h / j / k / l", "Focus pane left / down / up / right"),
    ("H / J / K / L", "Swap pane left / down / up / right"),
    ("z", "Toggle zoom on focused pane"),
    ("f", "Float focused pane / minimize floating layer"),
    ("x / X", "Close focused pane / active tab"),
    ("u", "Undo last close (pane, tab, or session)"),
    ("n / p / 1..9 / Tab", "Next / prev / numbered / last tab"),
    ("T", "Rename active tab"),
    ("N / W / D", "New / rename / destroy session"),
    ("b", "Toggle workspace sidebar"),
    ("Right-click", "Context menu on pane, tab, or session"),
    ("R", "Retry errored terminal streams"),
    ("q", "Detach (leave Rex sessions running)"),
    ("?", "Toggle this keybind help"),
];

/// Return total rendered line count in the Help overlay for scroll clamping.
pub fn help_line_count(filter: &str, snap: &HostSnapshot) -> usize {
    let needle = filter.to_ascii_lowercase();
    let mut count = 2;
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

/// Draw any active modal overlay (`Help`, `Goto`, `Prompt`, `Confirm`) centered over `total`.
/// Populates `layout.palette_rows` when the palette is active and returns an `OuterCursor` for text prompts.
pub fn draw_overlay(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    mode: &UiMode,
    snap: &HostSnapshot,
    layout: &mut ComputedLayout,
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
        UiMode::Palette {
            query,
            filter,
            selected,
            dest,
        } => draw_palette_overlay(
            f,
            total,
            query,
            *filter,
            selected.as_deref(),
            dest.as_ref(),
            snap,
            layout,
        ),
        UiMode::ContextMenu {
            title,
            x,
            y,
            items,
            selected,
        } => {
            draw_context_menu(f, total, title, *x, *y, items, *selected, layout);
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
        UiMode::RexPrompt {
            input,
            cursor,
            filter,
            selected_idx,
            selected_ids,
            ..
        } => {
            if let Some(prompt) = snap.active_prompt.as_ref() {
                draw_rex_prompt_overlay(
                    f,
                    total,
                    prompt,
                    input,
                    *cursor,
                    filter,
                    *selected_idx,
                    selected_ids,
                )
            } else {
                None
            }
        }
        UiMode::Terminal
        | UiMode::Prefix
        | UiMode::Navigate { .. }
        | UiMode::Resize
        | UiMode::Copy { .. } => None,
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

#[allow(clippy::too_many_arguments)]
fn draw_palette_overlay(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    query: &str,
    filter: GotoFilter,
    selected: Option<&str>,
    dest: Option<&Dest>,
    snap: &HostSnapshot,
    layout: &mut ComputedLayout,
) -> Option<OuterCursor> {
    let w = (total.width * 4 / 5).clamp(52, 92);
    let h = (total.height * 4 / 5).clamp(12, 28);
    let area = centered_rect(total, w, h);
    f.render_widget(Clear, area);

    let block = Block::default()
        .borders(Borders::ALL)
        .title(palette::title(query, dest))
        .border_style(Style::default().fg(Color::Cyan));
    let inner = block.inner(area);
    f.render_widget(block, area);
    if inner.width < 10 || inner.height < 5 {
        return None;
    }

    let goto_view = dest.is_none() && !query.starts_with('>');
    let entries = palette::entries(query, filter, dest, snap);
    let sel = palette::selected_index(&entries, selected);
    let buf = f.buffer_mut();
    let iw = usize::from(inner.width);

    // Row 0: query input (cursor at end) + view hint on the right.
    let shown_query = sanitize_label(query, iw.saturating_sub(24));
    buf.set_string(inner.x, inner.y, &shown_query, Style::default().fg(Color::White));
    let hint = if goto_view {
        format!("[{}] Tab filter · > commands", filter.label())
    } else if dest.is_none() {
        "⌫ > to go to panes".to_owned()
    } else {
        String::new()
    };
    let hint = sanitize_label(&hint, iw.saturating_sub(shown_query.chars().count() + 2));
    let hint_x = inner.x + inner.width.saturating_sub(hint.chars().count() as u16);
    buf.set_string(hint_x, inner.y, &hint, Style::default().fg(Color::DarkGray));

    // Reserve the top row for the input and the bottom 2 rows for divider + footer.
    let list_y = inner.y + 1;
    let list_h = usize::from(inner.height.saturating_sub(3));
    let footer_div_y = inner.y + inner.height - 2;
    let footer_y = inner.y + inner.height - 1;

    // Goto view groups panes under session headers.
    let mut rows: Vec<Option<usize>> = Vec::new();
    let mut header_labels: Vec<String> = Vec::new();
    let mut last_sid: Option<&str> = None;
    let mut selected_row = 0;
    for (idx, entry) in entries.iter().enumerate() {
        if let PaletteEntry::Goto(e) = entry
            && last_sid != Some(e.session_id.as_str())
        {
            rows.push(None);
            header_labels.push(e.session_label.clone());
            last_sid = Some(&e.session_id);
        }
        if idx == sel {
            selected_row = rows.len();
        }
        rows.push(Some(idx));
    }

    if rows.is_empty() {
        let empty = if goto_view { "No matching panes." } else { "No matches." };
        buf.set_string(inner.x + 1, list_y, empty, Style::default().fg(Color::DarkGray));
    } else if list_h > 0 {
        let scroll_top = (selected_row + 1).saturating_sub(list_h);
        let mut header_iter = header_labels.iter().skip(
            rows[..scroll_top].iter().filter(|r| r.is_none()).count(),
        );
        for (offset, row) in rows.iter().skip(scroll_top).take(list_h).enumerate() {
            let y = list_y + offset as u16;
            let Some(idx) = *row else {
                let label = header_iter.next().map(String::as_str).unwrap_or("");
                buf.set_string(
                    inner.x,
                    y,
                    format!("▾ {}", sanitize_label(label, iw.saturating_sub(2))),
                    Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
                );
                continue;
            };
            let entry = &entries[idx];
            let is_sel = idx == sel;
            let row_rect = Rect::new(inner.x, y, inner.width, 1);
            layout.palette_rows.push(PaletteRowSlot {
                key: entry.key(),
                rect: row_rect,
            });
            let row_style = if is_sel {
                Style::default().fg(Color::Black).bg(Color::Cyan).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::White)
            };
            for x in row_rect.x..row_rect.x + row_rect.width {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol(" ").set_style(row_style);
                }
            }
            let dim = if is_sel { row_style } else { Style::default().fg(Color::DarkGray) };
            match entry {
                PaletteEntry::Command {
                    title,
                    category,
                    chord,
                    ..
                } => {
                    let right = match chord {
                        Some(c) => format!("{category}  {c} "),
                        None => format!("{category} "),
                    };
                    let right = sanitize_label(&right, iw / 2);
                    let rw = right.chars().count();
                    buf.set_string(
                        inner.x + 1,
                        y,
                        sanitize_label(title, iw.saturating_sub(rw + 2)),
                        row_style,
                    );
                    buf.set_string(inner.x + inner.width - rw as u16, y, right, dim);
                }
                PaletteEntry::Destination { label, .. } => {
                    buf.set_string(inner.x + 1, y, sanitize_label(label, iw.saturating_sub(1)), row_style);
                }
                PaletteEntry::Goto(entry) => {
                    let (glyph, glyph_color) = state_badge(entry.state, entry.unseen_bell);
                    let glyph_style = if is_sel {
                        row_style
                    } else {
                        Style::default().fg(glyph_color).add_modifier(Modifier::BOLD)
                    };
                    buf.set_string(inner.x + 2, y, glyph, glyph_style);
                    let app_or_proc = entry
                        .app_name
                        .as_deref()
                        .or(entry.process_name.as_deref())
                        .unwrap_or("");
                    let state_str = if entry.state != ProgramState::Idle {
                        format!(" [{}]", entry.state.label(entry.blocked_kind))
                    } else if entry.unseen_bell {
                        " [bell]".to_owned()
                    } else {
                        String::new()
                    };
                    let active_mark = if entry.is_active { " *" } else { "" };
                    let line_text = if !app_or_proc.is_empty() && app_or_proc != entry.block_label {
                        format!(
                            "{} ({}) · tab:{}{state_str}{active_mark}",
                            sanitize_label(&entry.block_label, 22),
                            sanitize_label(app_or_proc, 14),
                            sanitize_label(&entry.window_label, 14),
                        )
                    } else {
                        format!(
                            "{} · tab:{}{state_str}{active_mark}",
                            sanitize_label(&entry.block_label, 24),
                            sanitize_label(&entry.window_label, 14),
                        )
                    };
                    buf.set_string(
                        inner.x + 4,
                        y,
                        sanitize_label(&line_text, iw.saturating_sub(4)),
                        row_style,
                    );
                }
            }
        }
    }

    for x in inner.x..inner.x + inner.width {
        if let Some(cell) = buf.cell_mut((x, footer_div_y)) {
            cell.set_symbol("─").set_style(Style::default().fg(Color::DarkGray));
        }
    }
    let footer_text = match entries.get(sel) {
        Some(PaletteEntry::Goto(sel)) => {
            let cwd = sel.cwd.as_deref().unwrap_or("~");
            let msg = sel.status_msg.as_deref().map(|m| format!(" · {m}")).unwrap_or_default();
            if snap.host_groups.len() > 1 {
                format!("{} · {} · {} · {}{msg}", sel.host_label, sel.session_label, sel.window_label, cwd)
            } else {
                format!("{} · {} · {}{msg}", sel.session_label, sel.window_label, cwd)
            }
        }
        _ if !goto_view && dest.is_none() && !snap.shadowed_bindings.is_empty() => format!(
            "⚠ rtui shortcuts shadow rex bindings: {}",
            snap.shadowed_bindings.join(" · ")
        ),
        _ => "Enter run · ↑↓ select · Esc close".to_owned(),
    };
    buf.set_string(
        inner.x,
        footer_y,
        sanitize_label(&footer_text, iw),
        Style::default().fg(Color::Gray),
    );

    let cursor_x = inner.x + (shown_query.chars().count() as u16).min(inner.width.saturating_sub(1));
    Some(OuterCursor {
        x: cursor_x,
        y: inner.y,
        blinking: true,
        shape: CursorShape::Bar,
    })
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

#[allow(clippy::too_many_arguments)]
fn draw_context_menu(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    title: &str,
    anchor_x: u16,
    anchor_y: u16,
    items: &[ContextMenuItem],
    selected: usize,
    layout: &mut ComputedLayout,
) {
    if items.is_empty() || total.width < 12 || total.height < 4 {
        return;
    }
    let chords: Vec<String> = items
        .iter()
        .map(|i| crate::commands::chord_label(i.cmd).unwrap_or_default())
        .collect();
    let max_label = items
        .iter()
        .zip(&chords)
        .map(|(i, c)| i.label.chars().count() + if c.is_empty() { 0 } else { c.chars().count() + 2 })
        .max()
        .unwrap_or(10)
        .clamp(12, 50);
    let w = ((max_label + 4) as u16).min(total.width);
    let h = ((items.len() + 2) as u16).min(total.height);
    let max_x = total.x + total.width.saturating_sub(w);
    let max_y = total.y + total.height.saturating_sub(h);
    let area = Rect::new(anchor_x.clamp(total.x, max_x), anchor_y.clamp(total.y, max_y), w, h);

    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {} ", sanitize_label(title, 20)))
        .border_style(Style::default().fg(Color::Yellow));
    let inner = block.inner(area);
    f.render_widget(block, area);
    layout.context_menu_rect = Some(area);

    let buf = f.buffer_mut();
    let iw = usize::from(inner.width);
    // Scroll so the selected row stays visible when the menu is taller than the screen.
    let visible = usize::from(inner.height);
    let top = (selected + 1).saturating_sub(visible);
    for (idx, item) in items.iter().enumerate().skip(top).take(visible) {
        let y = inner.y + (idx - top) as u16;
        let row_rect = Rect::new(inner.x, y, inner.width, 1);
        layout
            .context_menu_rows
            .push(ContextMenuRowSlot { index: idx, rect: row_rect });

        let is_sel = idx == selected;
        let style = if is_sel {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White).bg(Color::Black)
        };
        for x in row_rect.x..row_rect.x + row_rect.width {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ").set_style(style);
            }
        }
        let chord = &chords[idx];
        let cw = if chord.is_empty() { 0 } else { chord.chars().count() + 1 };
        let text = sanitize_label(&format!(" {}", item.label), iw.saturating_sub(cw));
        buf.set_string(inner.x, y, text, style);
        if cw > 0 && cw < iw {
            let dim = if is_sel { style } else { style.fg(Color::DarkGray) };
            buf.set_string(inner.x + (iw - cw) as u16, y, chord, dim);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_rex_prompt_overlay(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    prompt: &RexPrompt,
    input: &str,
    cursor: usize,
    filter: &str,
    selected_idx: usize,
    selected_ids: &[String],
) -> Option<OuterCursor> {
    let title = match prompt.action.as_deref() {
        Some(act) => format!(" {} ({}) ", sanitize_label(&prompt.title, 44), sanitize_label(act, 20)),
        None => format!(" {} ", sanitize_label(&prompt.title, 56)),
    };

    match &prompt.kind {
        RexPromptKind::Input => {
            let h = if prompt.rejection.is_some() { 6 } else { 5 };
            let area = centered_rect(total, 64, h);
            f.render_widget(Clear, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(Style::default().fg(Color::Magenta));
            let inner = block.inner(area);
            f.render_widget(block, area);
            if inner.width == 0 || inner.height == 0 {
                return None;
            }
            let iw = usize::from(inner.width);
            let buf = f.buffer_mut();

            if input.is_empty()
                && let Some(ph) = prompt.placeholder.as_deref()
            {
                buf.set_string(
                    inner.x,
                    inner.y,
                    sanitize_label(ph, iw),
                    Style::default().fg(Color::DarkGray),
                );
            } else {
                buf.set_string(
                    inner.x,
                    inner.y,
                    sanitize_label(input, iw),
                    Style::default().fg(Color::White),
                );
            }
            if let Some(rej) = prompt.rejection.as_deref()
                && inner.height >= 2
            {
                buf.set_string(
                    inner.x,
                    inner.y + 1,
                    sanitize_label(rej, iw),
                    Style::default().fg(Color::Red),
                );
            }
            let hint_y = inner.y + inner.height.saturating_sub(1);
            if hint_y > inner.y {
                let confirm_lbl = prompt.confirm.as_deref().unwrap_or("submit");
                buf.set_string(
                    inner.x,
                    hint_y,
                    sanitize_label(&format!("Enter: {confirm_lbl} · Esc: cancel"), iw),
                    Style::default().fg(Color::DarkGray),
                );
            }
            let clamped = cursor.min(input.len());
            let prefix_cols = sanitize_label(&input[..clamped], iw).chars().count();
            Some(OuterCursor {
                x: inner.x + prefix_cols.min(iw.saturating_sub(1)) as u16,
                y: inner.y,
                blinking: true,
                shape: CursorShape::Bar,
            })
        }
        RexPromptKind::Pick {
            multiple,
            allow_other,
            items,
        } => {
            let area = centered_rect(total, 68, 18);
            f.render_widget(Clear, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .title(title)
                .border_style(Style::default().fg(Color::Magenta));
            let inner = block.inner(area);
            f.render_widget(block, area);
            if inner.width < 8 || inner.height < 4 {
                return None;
            }
            let iw = usize::from(inner.width);
            let buf = f.buffer_mut();

            let filter_bar = if filter.is_empty() {
                prompt
                    .placeholder
                    .clone()
                    .unwrap_or_else(|| "Type to filter...".to_owned())
            } else {
                format!("Filter: {filter}_")
            };
            buf.set_string(
                inner.x,
                inner.y,
                sanitize_label(&filter_bar, iw),
                Style::default().fg(if filter.is_empty() {
                    Color::DarkGray
                } else {
                    Color::Yellow
                }),
            );

            let matches = filtered_rex_prompt_items(items, filter);
            let list_y = inner.y + 1;
            let list_h = usize::from(inner.height.saturating_sub(2));
            let sel = selected_idx.min(matches.len().saturating_sub(1));
            let scroll = if sel >= list_h && list_h > 0 {
                sel + 1 - list_h
            } else {
                0
            };

            if matches.is_empty() {
                let msg = if *allow_other && !filter.trim().is_empty() {
                    format!("Press Enter to submit `{}`", sanitize_label(filter, 32))
                } else {
                    "No matching items.".to_owned()
                };
                buf.set_string(
                    inner.x,
                    list_y,
                    sanitize_label(&msg, iw),
                    Style::default().fg(Color::DarkGray),
                );
            } else {
                for (row_off, (_, item)) in matches.iter().skip(scroll).take(list_h).enumerate() {
                    let y = list_y + row_off as u16;
                    let is_sel = scroll + row_off == sel;
                    let style = if is_sel {
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::Magenta)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::White)
                    };
                    for x in inner.x..inner.x + inner.width {
                        if let Some(cell) = buf.cell_mut((x, y)) {
                            cell.set_symbol(" ").set_style(style);
                        }
                    }
                    let check = if *multiple {
                        if selected_ids.contains(&item.id) {
                            "[x] "
                        } else {
                            "[ ] "
                        }
                    } else {
                        "  "
                    };
                    let mut line = format!("{check}{}", item.title);
                    if let Some(sub) = item.subtitle.as_deref() {
                        line.push_str(&format!(" — {sub}"));
                    }
                    if let Some(det) = item.detail.as_deref() {
                        line.push_str(&format!(" [{det}]"));
                    }
                    buf.set_string(inner.x, y, sanitize_label(&line, iw), style);
                }
            }

            let footer_y = inner.y + inner.height - 1;
            let footer = if let Some(rej) = prompt.rejection.as_deref() {
                rej.to_owned()
            } else if *multiple {
                "↑/↓: move · Space: toggle · Enter: submit · Esc: cancel".to_owned()
            } else {
                "↑/↓: move · Enter: select · Esc: cancel".to_owned()
            };
            buf.set_string(
                inner.x,
                footer_y,
                sanitize_label(&footer, iw),
                Style::default().fg(if prompt.rejection.is_some() {
                    Color::Red
                } else {
                    Color::DarkGray
                }),
            );
            None
        }
    }
}
