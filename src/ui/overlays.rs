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
        layout::{
            ComputedLayout, ContextMenuRowSlot, DialogId, PaletteRowSlot, PaletteScrollbarSlot,
            list_scrollbar_thumb,
        },
        sidebar::state_badge,
        terminal::{OuterCursor, draw_scrollbar_track, sanitize_label},
        theme::{clear_dialog, theme},
    },
};
use ratatui::{
    Frame as RatatuiFrame,
    layout::{Alignment, Rect},
    style::{Modifier, Style},
    widgets::{Block, Borders, Paragraph, Wrap},
};

/// Draw any active modal overlay (palette, menu, prompt, confirm) centered over `total`.
/// Populates `layout.palette_rows` when the palette is active and returns an `OuterCursor` for text prompts.
pub fn draw_overlay(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    mode: &UiMode,
    snap: &HostSnapshot,
    hovered_scrollbar: Option<Rect>,
    layout: &mut ComputedLayout,
) -> Option<OuterCursor> {
    let cursor = match mode {
        UiMode::Palette {
            query,
            filter,
            selected,
            scroll,
            follow_selection,
            dest,
        } => draw_palette_overlay(
            f,
            total,
            query,
            *filter,
            (selected.as_deref(), *scroll, *follow_selection),
            dest.as_ref(),
            snap,
            hovered_scrollbar,
            layout,
        ),
        UiMode::ContextMenu {
            title,
            x,
            y,
            items,
            selected,
            scroll,
        } => {
            draw_context_menu(f, total, title, *x, *y, items, (*selected, *scroll), layout);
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
        UiMode::Terminal | UiMode::SendNextKey | UiMode::Resize | UiMode::Copy { .. } => None,
    };
    if let Some(id) = DialogId::from_mode(mode) {
        let footer = match mode {
            UiMode::Confirm { .. } if confirm_area(total).height >= 5 => {
                Some((confirm_area(total), "Confirm", true))
            }
            UiMode::Prompt { kind, .. } => Some((
                prompt_area(total),
                match kind {
                    crate::input::keys::PromptKind::NewSession { .. } => "Create",
                    _ => "Save",
                },
                false,
            )),
            UiMode::RexPrompt {
                host_id, call_id, ..
            } => snap
                .active_prompt
                .as_ref()
                .filter(|p| p.host_id == *host_id && p.call_id == *call_id)
                .and_then(|p| {
                    let area = rex_prompt_area(total, p);
                    let min_height = match p.kind {
                        RexPromptKind::Pick { .. } => 6,
                        RexPromptKind::Input if p.rejection.is_some() => 5,
                        RexPromptKind::Input => 4,
                    };
                    (area.height >= min_height).then_some((
                        area,
                        p.confirm.as_deref().unwrap_or("Submit"),
                        false,
                    ))
                }),
            _ => None,
        };
        if let Some((area, label, destructive)) = footer
            && let Some((accept, cancel)) = draw_dialog_buttons(f, area, label, destructive)
        {
            layout.dialog_buttons = Some((id, accept, cancel));
        }
    }
    cursor
}

fn prompt_area(total: Rect) -> Rect {
    centered_rect(total, 56, 5)
}

fn confirm_area(total: Rect) -> Rect {
    centered_rect(total, 60, 6)
}

fn rex_prompt_area(total: Rect, prompt: &RexPrompt) -> Rect {
    match prompt.kind {
        RexPromptKind::Input => {
            centered_rect(total, 64, if prompt.rejection.is_some() { 6 } else { 5 })
        }
        RexPromptKind::Pick { .. } => centered_rect(total, 68, 18),
    }
}

fn draw_dialog_buttons(
    f: &mut RatatuiFrame<'_>,
    area: Rect,
    label: &str,
    destructive: bool,
) -> Option<(Rect, Rect)> {
    if area.height < 4 || area.width < 24 {
        return None;
    }
    let label = sanitize_label(label, usize::from((area.width - 17).min(20)));
    let label = if label.trim().is_empty() {
        "OK"
    } else {
        &label
    };
    let width = crate::ui::tabs::display_width(label) as u16 + 4;
    let y = area.bottom() - 2;
    let group_width = width + 11;
    let cancel = Rect::new(area.x + (area.width - group_width) / 2, y, 10, 1);
    let accept = Rect::new(cancel.right() + 1, y, width, 1);
    let buf = f.buffer_mut();
    for x in area.x + 1..area.right() - 1 {
        buf[(x, y)].set_symbol(" ").set_style(theme().base());
    }
    buf.set_string(
        cancel.x,
        y,
        " [Cancel] ",
        Style::default()
            .fg(theme().button_text)
            .bg(theme().button_bg),
    );
    buf.set_string(
        accept.x,
        y,
        format!(" [{label}] "),
        if destructive {
            Style::default()
                .fg(theme().alert_text)
                .bg(theme().danger_bg)
        } else {
            theme().active()
        },
    );
    Some((accept, cancel))
}

/// First visible row: keep `top` unless `selected` would leave the window, and never scroll past
/// the end.
fn keep_visible(top: usize, selected: usize, visible: usize, total: usize) -> usize {
    let visible = visible.max(1);
    let top = if selected < top {
        selected
    } else if selected >= top + visible {
        selected + 1 - visible
    } else {
        top
    };
    top.min(total.saturating_sub(visible))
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
    (selected, scroll, follow_selection): (Option<&str>, usize, bool),
    dest: Option<&Dest>,
    snap: &HostSnapshot,
    hovered_scrollbar: Option<Rect>,
    layout: &mut ComputedLayout,
) -> Option<OuterCursor> {
    let w = (total.width * 4 / 5).clamp(52, 92);
    let h = (total.height * 4 / 5).clamp(12, 28);
    let area = centered_rect(total, w, h);
    clear_dialog(f, area);

    let block = Block::default()
        .borders(Borders::ALL)
        .title(palette::title(query, dest))
        .border_style(Style::default().fg(theme().accent));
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

    // Row 0: query input (cursor at end) + view hint on the right when there is room.
    let hint_room = if iw > 48 { 30 } else { 0 };
    let shown_query = sanitize_label(query, iw.saturating_sub(hint_room + 1));
    buf.set_string(
        inner.x,
        inner.y,
        &shown_query,
        Style::default().fg(theme().text),
    );
    let hint = if goto_view {
        format!("[{}] Tab filter · > commands", filter.label())
    } else if dest.is_none() {
        "⌫ > to go to panes".to_owned()
    } else {
        String::new()
    };
    let hint = sanitize_label(&hint, hint_room);
    let hint_x = inner.x + inner.width.saturating_sub(hint.chars().count() as u16);
    buf.set_string(hint_x, inner.y, &hint, Style::default().fg(theme().dim));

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
        let empty = if goto_view {
            "No matching panes."
        } else {
            "No matches."
        };
        buf.set_string(inner.x + 1, list_y, empty, Style::default().fg(theme().dim));
    } else if list_h > 0 {
        let max_scroll = rows.len().saturating_sub(list_h);
        let scroll_top = if follow_selection {
            keep_visible(scroll, selected_row, list_h, rows.len())
        } else {
            scroll.min(max_scroll)
        };
        layout.overlay_scroll = scroll_top;
        let has_scrollbar = max_scroll > 0 && inner.width > 12;
        let list_w = if has_scrollbar {
            inner.width - 1
        } else {
            inner.width
        };
        let list_iw = usize::from(list_w);
        let mut header_iter = header_labels
            .iter()
            .skip(rows[..scroll_top].iter().filter(|r| r.is_none()).count());
        for (offset, row) in rows.iter().skip(scroll_top).take(list_h).enumerate() {
            let y = list_y + offset as u16;
            let Some(idx) = *row else {
                let label = header_iter.next().map(String::as_str).unwrap_or("");
                buf.set_string(
                    inner.x,
                    y,
                    format!("▾ {}", sanitize_label(label, list_iw.saturating_sub(2))),
                    Style::default()
                        .fg(theme().accent)
                        .add_modifier(Modifier::BOLD),
                );
                continue;
            };
            let entry = &entries[idx];
            let is_sel = idx == sel;
            let row_rect = Rect::new(inner.x, y, list_w, 1);
            layout.palette_rows.push(PaletteRowSlot {
                key: entry.key(),
                rect: row_rect,
            });
            let row_style = if is_sel {
                Style::default()
                    .fg(theme().badge_text)
                    .bg(theme().accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme().text)
            };
            for x in row_rect.x..row_rect.x + row_rect.width {
                if let Some(cell) = buf.cell_mut((x, y)) {
                    cell.set_symbol(" ").set_style(row_style);
                }
            }
            let dim = if is_sel {
                row_style
            } else {
                Style::default().fg(theme().dim)
            };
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
                    let right = sanitize_label(&right, list_iw / 2);
                    let rw = right.chars().count();
                    buf.set_string(
                        inner.x + 1,
                        y,
                        sanitize_label(title, list_iw.saturating_sub(rw + 2)),
                        row_style,
                    );
                    buf.set_string(inner.x + list_w - rw as u16, y, right, dim);
                }
                PaletteEntry::Session { label, .. } => {
                    buf.set_string(
                        inner.x + 2,
                        y,
                        sanitize_label(
                            &format!("▸ session {label} (no panes)"),
                            list_iw.saturating_sub(2),
                        ),
                        row_style,
                    );
                }
                PaletteEntry::Destination { label, .. } => {
                    buf.set_string(
                        inner.x + 1,
                        y,
                        sanitize_label(label, list_iw.saturating_sub(1)),
                        row_style,
                    );
                }
                PaletteEntry::Goto(entry) => {
                    let (glyph, glyph_color) = state_badge(entry.state, entry.unseen_bell);
                    let glyph_style = if is_sel {
                        row_style
                    } else {
                        Style::default()
                            .fg(glyph_color)
                            .add_modifier(Modifier::BOLD)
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
                        sanitize_label(&line_text, list_iw.saturating_sub(4)),
                        row_style,
                    );
                }
            }
        }
        if has_scrollbar {
            let track = Rect::new(inner.x + list_w, list_y, 1, list_h as u16);
            let thumb = list_scrollbar_thumb(rows.len(), scroll_top, list_h, track);
            draw_scrollbar_track(
                buf,
                track,
                thumb,
                hovered_scrollbar == Some(track),
                true,
                theme().bg,
            );
            layout.palette_scrollbar = Some(PaletteScrollbarSlot {
                track,
                total_rows: rows.len(),
                visible_rows: list_h,
            });
        }
    }

    for x in inner.x..inner.x + inner.width {
        if let Some(cell) = buf.cell_mut((x, footer_div_y)) {
            cell.set_symbol("─")
                .set_style(Style::default().fg(theme().dim));
        }
    }
    let footer_text = match entries.get(sel) {
        Some(PaletteEntry::Goto(sel)) => {
            let cwd = sel.cwd.as_deref().unwrap_or("~");
            let msg = sel
                .status_msg
                .as_deref()
                .map(|m| format!(" · {m}"))
                .unwrap_or_default();
            if snap.host_groups.len() > 1 {
                format!(
                    "{} · {} · {} · {}{msg}",
                    sel.host_label, sel.session_label, sel.window_label, cwd
                )
            } else {
                format!(
                    "{} · {} · {}{msg}",
                    sel.session_label, sel.window_label, cwd
                )
            }
        }
        _ if !goto_view && dest.is_none() && !snap.shadowed_bindings.is_empty() => format!(
            "⚠ tui-rex shortcuts shadow rex bindings: {}",
            snap.shadowed_bindings.join(" · ")
        ),
        _ => "Enter run · ↑↓ select · Esc close".to_owned(),
    };
    buf.set_string(
        inner.x,
        footer_y,
        sanitize_label(&footer_text, iw),
        Style::default().fg(theme().text),
    );

    let cursor_x =
        inner.x + (shown_query.chars().count() as u16).min(inner.width.saturating_sub(1));
    Some(OuterCursor {
        x: cursor_x,
        y: inner.y,
        blinking: true,
        shape: CursorShape::Bar,
    })
}

fn draw_prompt_overlay(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    title: &str,
    input: &str,
    cursor_byte: usize,
) -> Option<OuterCursor> {
    let area = prompt_area(total);
    clear_dialog(f, area);

    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {title} "))
        .title_alignment(Alignment::Center)
        .border_style(Style::default().fg(theme().warning));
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
    let input_style = Style::default().fg(theme().text);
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
        buf.set_string(inner.x, inner.y + 1, hint, Style::default().fg(theme().dim));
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
    let area = confirm_area(total);
    clear_dialog(f, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Confirm ")
        .title_alignment(Alignment::Center)
        .border_style(Style::default().fg(theme().error));
    let mut inner = block.inner(area);
    f.render_widget(block, area);
    if area.width >= 24 && area.height >= 5 {
        inner.height -= 1;
    }
    let message = sanitize_label(message, 240);
    if inner.height > 1 && crate::ui::tabs::display_width(&message) <= usize::from(inner.width) {
        inner.y += (inner.height - 1) / 2;
        inner.height = 1;
    }
    f.render_widget(
        Paragraph::new(message).centered().wrap(Wrap { trim: true }),
        inner,
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_context_menu(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    title: &str,
    anchor_x: u16,
    anchor_y: u16,
    items: &[ContextMenuItem],
    (selected, scroll): (usize, usize),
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
        .map(|(i, c)| {
            i.label.chars().count()
                + if c.is_empty() {
                    0
                } else {
                    c.chars().count() + 2
                }
        })
        .max()
        .unwrap_or(10)
        .clamp(12, 50);
    let w = ((max_label + 4) as u16).min(total.width);
    let h = ((items.len() + 2) as u16).min(total.height);
    let max_x = total.x + total.width.saturating_sub(w);
    let max_y = total.y + total.height.saturating_sub(h);
    let area = Rect::new(
        anchor_x.clamp(total.x, max_x),
        anchor_y.clamp(total.y, max_y),
        w,
        h,
    );

    clear_dialog(f, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .title(format!(" {} ", sanitize_label(title, 20)))
        .border_style(Style::default().fg(theme().warning));
    let inner = block.inner(area);
    f.render_widget(block, area);
    layout.context_menu_rect = Some(area);

    let buf = f.buffer_mut();
    let iw = usize::from(inner.width);
    // Scroll so the selected row stays visible when the menu is taller than the screen.
    let visible = usize::from(inner.height);
    let top = keep_visible(scroll, selected, visible, items.len());
    layout.overlay_scroll = top;
    for (idx, item) in items.iter().enumerate().skip(top).take(visible) {
        let y = inner.y + (idx - top) as u16;
        let row_rect = Rect::new(inner.x, y, inner.width, 1);
        layout.context_menu_rows.push(ContextMenuRowSlot {
            index: idx,
            rect: row_rect,
        });

        let is_sel = idx == selected;
        let style = if is_sel {
            Style::default()
                .fg(theme().badge_text)
                .bg(theme().warning)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme().text).bg(theme().bg)
        };
        for x in row_rect.x..row_rect.x + row_rect.width {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol(" ").set_style(style);
            }
        }
        let chord = &chords[idx];
        let cw = if chord.is_empty() {
            0
        } else {
            chord.chars().count() + 1
        };
        let text = sanitize_label(&format!(" {}", item.label), iw.saturating_sub(cw));
        buf.set_string(inner.x, y, text, style);
        if cw > 0 && cw < iw {
            let dim = if is_sel { style } else { style.fg(theme().dim) };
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
        Some(act) => format!(
            " {} ({}) ",
            sanitize_label(&prompt.title, 44),
            sanitize_label(act, 20)
        ),
        None => format!(" {} ", sanitize_label(&prompt.title, 56)),
    };

    match &prompt.kind {
        RexPromptKind::Input => {
            let area = rex_prompt_area(total, prompt);
            clear_dialog(f, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .title(title)
                .title_alignment(Alignment::Center)
                .border_style(Style::default().fg(theme().prompt));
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
                    Style::default().fg(theme().dim),
                );
            } else {
                buf.set_string(
                    inner.x,
                    inner.y,
                    sanitize_label(input, iw),
                    Style::default().fg(theme().text),
                );
            }
            if let Some(rej) = prompt.rejection.as_deref()
                && inner.height >= 2
            {
                buf.set_string(
                    inner.x,
                    inner.y + 1,
                    sanitize_label(rej, iw),
                    Style::default().fg(theme().error),
                );
            }
            let hint_y = inner.y + inner.height.saturating_sub(1);
            if hint_y > inner.y {
                let confirm_lbl = prompt.confirm.as_deref().unwrap_or("submit");
                buf.set_string(
                    inner.x,
                    hint_y,
                    sanitize_label(&format!("Enter: {confirm_lbl} · Esc: cancel"), iw),
                    Style::default().fg(theme().dim),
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
            let area = rex_prompt_area(total, prompt);
            clear_dialog(f, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .title(title)
                .title_alignment(Alignment::Center)
                .border_style(Style::default().fg(theme().prompt));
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
                    theme().dim
                } else {
                    theme().warning
                }),
            );

            let matches = filtered_rex_prompt_items(items, filter);
            let list_y = inner.y + 1;
            let list_h = usize::from(inner.height.saturating_sub(3));
            let sel = selected_idx.min(matches.len().saturating_sub(1));
            let scroll = if sel >= list_h && list_h > 0 {
                sel + 1 - list_h
            } else {
                0
            };

            if matches.is_empty() {
                let msg = if *allow_other && !filter.trim().is_empty() {
                    format!("Custom choice: `{}`", sanitize_label(filter, 32))
                } else {
                    "No matching items.".to_owned()
                };
                buf.set_string(
                    inner.x,
                    list_y,
                    sanitize_label(&msg, iw),
                    Style::default().fg(theme().dim),
                );
            } else {
                for (row_off, (_, item)) in matches.iter().skip(scroll).take(list_h).enumerate() {
                    let y = list_y + row_off as u16;
                    let is_sel = scroll + row_off == sel;
                    let style = if is_sel {
                        Style::default()
                            .fg(theme().alert_text)
                            .bg(theme().prompt)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme().text)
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

            let footer_y = inner.y + inner.height - 2;
            let footer = if let Some(rej) = prompt.rejection.as_deref() {
                rej.to_owned()
            } else if area.width < 24 {
                "Enter: submit · Esc: cancel".to_owned()
            } else if *multiple {
                "Space: toggle selection".to_owned()
            } else {
                String::new()
            };
            buf.set_string(
                inner.x,
                footer_y,
                sanitize_label(&footer, iw),
                Style::default().fg(if prompt.rejection.is_some() {
                    theme().error
                } else {
                    theme().dim
                }),
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{commands::Command, input::palette::Dest};
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn confirmation_buttons_dispatch_and_ignore_stale_frames() {
        use crate::input::{
            keys::{InputAction, InputRouter},
            mouse::{MouseController, MouseOutcome},
        };
        use crate::rex::host::HostCommand;
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let snap = HostSnapshot::initial("unix:///tmp/rex.sock".into());
        let mut router = InputRouter::new("always".into(), false);
        router.request_close_block("b1".into(), "shell", &snap);
        let mut term = Terminal::new(TestBackend::new(80, 12)).unwrap();
        let mut layout = ComputedLayout::default();
        term.draw(|f| {
            draw_overlay(f, f.area(), router.mode(), &snap, None, &mut layout);
        })
        .unwrap();
        let (id, accept, cancel) = layout.dialog_buttons.clone().unwrap();
        let mut mouse = MouseController::default();
        let click = |r: Rect| MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: r.x + 1,
            row: r.y,
            modifiers: KeyModifiers::NONE,
        };
        assert!(matches!(
            mouse.handle_mouse(click(cancel), &layout, &snap, &mut router),
            MouseOutcome::Actions(_)
        ));
        assert!(matches!(router.mode(), UiMode::Terminal));

        router.request_close_block("b2".into(), "shell", &snap);
        let DialogId::Confirm(opened_at) = id else {
            panic!("expected confirm buttons")
        };
        layout.dialog_buttons = Some((
            DialogId::Confirm(opened_at - std::time::Duration::from_secs(1)),
            accept,
            cancel,
        ));
        assert!(matches!(
            mouse.handle_mouse(click(accept), &layout, &snap, &mut router),
            MouseOutcome::None
        ));
        // Opening a fresh confirmation is guarded by the same arm delay as keyboard Enter.
        assert!(matches!(router.mode(), UiMode::Confirm { .. }));

        // A prompt's primary button submits through the same path as Enter.
        router.close_overlay();
        router.open_new_session(None);
        layout = ComputedLayout::default();
        term.draw(|f| {
            draw_overlay(f, f.area(), router.mode(), &snap, None, &mut layout);
        })
        .unwrap();
        let accept = layout.dialog_buttons.as_ref().unwrap().1;
        let result = mouse.handle_mouse(click(accept), &layout, &snap, &mut router);
        assert!(matches!(result, MouseOutcome::Actions(ref acts)
            if matches!(acts.as_slice(), [InputAction::Host(HostCommand::CreateSession { .. })])));
    }

    fn render(mode: &UiMode, w: u16, h: u16) -> String {
        let snap = HostSnapshot::initial("unix:///tmp/rex.sock".into());
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut layout = ComputedLayout::default();
        term.draw(|f| {
            draw_overlay(f, f.area(), mode, &snap, None, &mut layout);
        })
        .unwrap();
        let buf = term.backend().buffer();
        buf.content().iter().map(|c| c.symbol()).collect()
    }

    #[test]
    fn palette_views_render_at_small_and_normal_sizes() {
        let palette = |query: &str, dest| UiMode::Palette {
            query: query.into(),
            filter: GotoFilter::All,
            selected: None,
            scroll: 0,
            follow_selection: true,
            dest,
        };
        let commands = render(&palette(">", None), 100, 30);
        assert!(commands.contains("Commands"));
        assert!(commands.contains(Command::TabNew.spec().title));
        assert!(render(&palette("", None), 100, 30).contains("No matching panes."));
        let dest = Some(Dest::TabToSession {
            window_id: "w1".into(),
        });
        assert!(render(&palette("", dest), 100, 30).contains("Move Tab to Session"));
        for (w, h) in [(12, 5), (30, 8), (1, 1)] {
            render(&palette(">tab", None), w, h);
        }
        // Narrow: the query stays visible (no hint reserves its space).
        assert!(render(&palette(">new t", None), 28, 10).contains(">new t"));
    }

    #[test]
    fn keep_visible_scrolls_minimally() {
        // Hovering a visible row keeps the window; moving past either edge scrolls by one.
        assert_eq!(keep_visible(6, 6, 10, 30), 6);
        assert_eq!(keep_visible(6, 15, 10, 30), 6);
        assert_eq!(keep_visible(6, 16, 10, 30), 7);
        assert_eq!(keep_visible(6, 5, 10, 30), 5);
        assert_eq!(keep_visible(25, 29, 10, 30), 20, "never past the end");
        assert_eq!(keep_visible(0, 0, 0, 0), 0);
    }

    #[test]
    fn palette_scrollbar_and_wheel_scroll_content_not_selection() {
        use crate::input::{
            keys::InputRouter,
            mouse::{MouseController, MouseOutcome},
        };
        use crossterm::event::{
            KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
        };

        let mut snap = HostSnapshot::initial("unix:///tmp/rex.sock".into());
        snap.status = crate::rex::host::ConnectionStatus::Connected;
        let mut router = InputRouter::new("always".into(), false);
        router.run_command(
            Command::PaletteCommands,
            &crate::commands::Target::Focused,
            &snap,
        );
        let mut mouse = MouseController::default();
        let draw = |router: &InputRouter, hovered: Option<Rect>| -> (ComputedLayout, String) {
            let mut term = Terminal::new(TestBackend::new(80, 12)).unwrap();
            let mut layout = ComputedLayout::default();
            term.draw(|f| {
                draw_overlay(f, f.area(), router.mode(), &snap, hovered, &mut layout);
            })
            .unwrap();
            let text = term
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();
            (layout, text)
        };

        let (layout, text) = draw(&router, None);
        let sb = layout
            .palette_scrollbar
            .clone()
            .expect("command list overflows height 14");
        assert!(sb.total_rows > sb.visible_rows);
        assert!(
            text.contains('▐') || text.contains('▕'),
            "scrollbar glyphs drawn"
        );
        let first_key = layout.palette_rows[0].key.clone();

        // Wheel down scrolls the viewport without changing selection.
        let wheel_down = MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: layout.palette_rows[0].rect.x + 2,
            row: layout.palette_rows[0].rect.y,
            modifiers: KeyModifiers::NONE,
        };
        assert!(matches!(
            mouse.handle_mouse(wheel_down, &layout, &snap, &mut router),
            MouseOutcome::Actions(_)
        ));
        let (layout2, _) = draw(&router, None);
        assert_eq!(layout2.overlay_scroll, 3, "viewport scrolled down 3 rows");
        assert_ne!(
            layout2.palette_rows[0].key, first_key,
            "visible content advanced"
        );
        let UiMode::Palette {
            selected,
            follow_selection,
            ..
        } = router.mode()
        else {
            panic!("palette still open");
        };
        assert_eq!(selected.as_deref(), None, "selection stayed on first item");
        assert!(!follow_selection);

        // Hovering and clicking the bottom of the scrollbar jumps to the end without closing or
        // moving selection.
        let move_sb = MouseEvent {
            kind: MouseEventKind::Moved,
            column: sb.track.x,
            row: sb.track.y + sb.track.height - 1,
            modifiers: KeyModifiers::NONE,
        };
        mouse.handle_mouse(move_sb, &layout2, &snap, &mut router);
        assert_eq!(
            mouse.take_pointer().unwrap().hovered_scrollbar,
            Some(sb.track)
        );

        let click_bottom = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: sb.track.x,
            row: sb.track.y + sb.track.height - 1,
            modifiers: KeyModifiers::NONE,
        };
        mouse.handle_mouse(click_bottom, &layout2, &snap, &mut router);
        let (layout3, _) = draw(&router, Some(sb.track));
        assert_eq!(layout3.overlay_scroll, sb.total_rows - sb.visible_rows);
        assert!(matches!(
            router.mode(),
            UiMode::Palette { selected: None, .. }
        ));

        // Keyboard Down re-enables follow_selection and brings selection back into view.
        router.handle_key(
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            false,
            &snap,
        );
        let (layout4, _) = draw(&router, None);
        assert!(
            layout4.overlay_scroll <= 1,
            "scrolled back to follow keyboard selection: {}",
            layout4.overlay_scroll
        );
    }

    #[test]
    fn context_menu_scrolls_and_survives_tiny_terminals() {
        let target = crate::commands::Target::Focused;
        let items: Vec<ContextMenuItem> = Command::ALL
            .iter()
            .map(|&cmd| ContextMenuItem {
                label: cmd.spec().title.into(),
                cmd,
                target: target.clone(),
            })
            .collect();
        let menu = |selected| UiMode::ContextMenu {
            title: "Pane".into(),
            x: 3,
            y: 2,
            items: items.clone(),
            selected,
            scroll: 0,
        };
        let last = items.len() - 1;
        assert!(render(&menu(last), 60, 12).contains(Command::ALL[last].spec().title));
        for (w, h) in [(12, 4), (13, 5), (1, 1)] {
            render(&menu(last), w, h);
        }
    }
}
