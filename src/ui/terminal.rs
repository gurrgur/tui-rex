use crate::{
    commands::{Command, key_hint},
    input::{keys::UiMode, mouse::hover_target},
    rex::{
        activity::ProgramState,
        host::{ConnectionStatus, HostSnapshot},
        state::PaneInfo,
        terminal::{CellWidthKind, CursorInfo, CursorShape, Frame},
    },
    ui::{
        agents::Counts,
        icons::IconSet,
        layout::{
            ChromeLayoutConfig, ComputedLayout, DividerSlot, DropPreview, FloatingLayerSlot,
            HeaderButton, PaneSlot, PointerUi, compute_layout_with_layers, crop_row_start,
            rect_contains, scrollbar_thumb,
        },
        overlays::draw_overlay,
        sidebar::{draw_sidebar, state_badge},
        tabs::draw_tab_bar,
        theme::theme,
    },
};
use ratatui::{
    Frame as RatatuiFrame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph, Wrap},
};
use rexrs::api::Direction as SplitDirection;

/// Result of rendering one frame, including the outer cursor placement/style to apply after draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OuterCursor {
    pub x: u16,
    pub y: u16,
    pub blinking: bool,
    pub shape: CursorShape,
}

/// Grace period before showing the "Restoring terminal snapshot..." placeholder so fast tab
/// switches render content directly without a 1-frame flash.
pub const RESTORE_NOTICE_DELAY: std::time::Duration = std::time::Duration::from_millis(150);

#[derive(Clone, Debug)]
pub struct UiRenderConfig {
    pub chrome: ChromeLayoutConfig,
    pub tab_numbers: bool,
    pub truecolor: bool,
    pub icons: IconSet,
    pub pointer: PointerUi,
}

/// Strip C0/C1 control characters, Unicode line/paragraph separators, and bidi overrides from
/// untrusted server-supplied text, then truncate to `max_cols` display cells using Ghostty's
/// `grapheme_width` (mode 2027 aware) so CJK/emoji labels never overflow chrome.
pub fn sanitize_label(input: &str, max_cols: usize) -> String {
    let cleaned: Vec<char> = input
        .chars()
        .filter(|&ch| {
            let cp = ch as u32;
            let is_control = cp <= 0x1f || (0x7f..=0x9f).contains(&cp);
            let is_bidi_or_sep = matches!(
                cp,
                0x061c | 0x200e | 0x200f | 0x2028..=0x202e | 0x2066..=0x2069
            );
            !(is_control || is_bidi_or_sep)
        })
        .collect();

    let mut out = String::with_capacity(cleaned.len());
    let mut used_cols: usize = 0;
    let mut idx = 0;
    while idx < cleaned.len() {
        let (consumed, width) = ghostty_vt::unicode::grapheme_width(&cleaned[idx..]);
        let step = consumed.max(1);
        let w = usize::from(width);
        if used_cols + w > max_cols {
            break;
        }
        for &ch in &cleaned[idx..idx + step] {
            out.push(ch);
        }
        used_cols += w;
        idx += step;
    }
    out
}

/// `sanitize_label`, ending in `…` when something was cut off.
pub fn ellipsize(input: &str, max_cols: usize) -> String {
    let full = sanitize_label(input, max_cols);
    if max_cols == 0 || full == sanitize_label(input, max_cols + 2) {
        return full;
    }
    format!("{}…", sanitize_label(input, max_cols - 1).trim_end())
}

/// Convert a 24-bit RGB integer into a ratatui [`Color`], quantizing to the 256-color xterm cube
/// when the outer terminal does not support truecolor.
pub fn rgb_to_color(rgb: u32, truecolor: bool) -> Color {
    let r = ((rgb >> 16) & 0xff) as u8;
    let g = ((rgb >> 8) & 0xff) as u8;
    let b = (rgb & 0xff) as u8;
    if truecolor {
        Color::Rgb(r, g, b)
    } else {
        Color::Indexed(rgb_to_xterm256(r, g, b))
    }
}

fn rgb_to_xterm256(r: u8, g: u8, b: u8) -> u8 {
    if r == g && g == b {
        if r < 8 {
            return 16;
        }
        if r > 248 {
            return 231;
        }
        return 232 + (((u16::from(r) - 8) * 24) / 247) as u8;
    }
    let ri = (u16::from(r) * 5 / 255) as u8;
    let gi = (u16::from(g) * 5 / 255) as u8;
    let bi = (u16::from(b) * 5 / 255) as u8;
    16 + 36 * ri + 6 * gi + bi
}

/// Draw the full Milestone 2 Herdr-style workspace UI and return `(ComputedLayout, Option<OuterCursor>)`.
pub fn draw_workspace(
    f: &mut RatatuiFrame<'_>,
    snap: &HostSnapshot,
    mode: &UiMode,
    cfg: &UiRenderConfig,
) -> (ComputedLayout, Option<OuterCursor>) {
    let total = f.area();
    let fallback_block = snap.target.as_ref().map(|t| t.block_id.as_str());
    // While a pane drag dwells on another tab, show that tab's tiled layout (client-local peek).
    let peek_root = cfg
        .pointer
        .peek_window
        .as_ref()
        .and_then(|w| snap.window_layouts.get(w));
    let mut layout = match peek_root {
        Some(root) => ComputedLayout {
            peeked: true,
            ..compute_layout_with_layers(total, cfg.chrome, Some(root), None, None, &[], None)
        },
        None => compute_layout_with_layers(
            total,
            cfg.chrome,
            snap.layout_root.as_ref(),
            snap.zoomed_block_id.as_deref(),
            snap.floating_zoomed_block_id.as_deref(),
            &snap.floating_layers,
            fallback_block,
        ),
    };
    let hovered_pane = cfg
        .pointer
        .position
        .and_then(|(x, y)| layout.pane_at(x, y))
        .map(|p| p.block_id.clone());
    // Alternate-screen apps and non-terminal blocks have no scrollback: no scrollbar lane.
    let no_scrollback = |p: &PaneSlot| {
        snap.frames.get(&p.block_id).is_some_and(|f| f.alt_screen)
            || snap.panes.get(&p.block_id).is_some_and(|i| !i.is_terminal)
    };
    for p in layout.panes.iter_mut().chain(
        layout
            .floating_layers
            .iter_mut()
            .flat_map(|l| l.panes.iter_mut()),
    ) {
        if no_scrollback(p) {
            p.reclaim_scrollbar();
        }
        // Buttons only where they are likely to be used; other headers keep the space for status.
        if fallback_block != Some(p.block_id.as_str())
            && hovered_pane.as_deref() != Some(p.block_id.as_str())
        {
            p.hide_buttons();
        }
    }

    draw_sidebar(f, snap, cfg.chrome.agents_collapsed, cfg.icons, &mut layout);
    draw_tab_bar(f, snap, &mut layout, cfg.tab_numbers, cfg.icons);

    let focused_block_id = snap.target.as_ref().map(|t| t.block_id.as_str());

    let mut pane_cursor: Option<OuterCursor> = None;
    let leave = if snap.on_remote_host() {
        "`Esc` to go back"
    } else {
        "`q` to quit"
    };
    match &snap.status {
        ConnectionStatus::AccessDenied(err) => {
            draw_notice(
                f,
                layout.viewport_rect,
                "Access Denied",
                &format!(
                    "Host `{}` refused this client.\n\n{}\n\nCheck on that host that this device may connect.\n\nPress `r` to retry, `s` for settings or {leave}.",
                    sanitize_label(&snap.host_label, 48),
                    sanitize_label(err, 200),
                ),
            );
        }
        ConnectionStatus::Reconnecting(err) if snap.no_workspace() => {
            draw_notice(
                f,
                layout.viewport_rect,
                "Cannot Connect",
                &format!(
                    "{}\n\nEndpoint: {}\n\nRetrying automatically. Press `r` to retry now, `s` for settings or {leave}.",
                    sanitize_label(err, 240),
                    sanitize_label(&snap.endpoint, 120)
                ),
            );
        }
        ConnectionStatus::NoServer(err) => {
            draw_notice(
                f,
                layout.viewport_rect,
                "No Rex Server Available",
                &format!(
                    "{}\n\nEndpoint: {}\n\nPress `r` to retry, `s` for settings or {leave}.",
                    sanitize_label(err, 240),
                    sanitize_label(&snap.endpoint, 120)
                ),
            );
        }
        ConnectionStatus::Connecting if snap.frames.is_empty() && layout.panes.is_empty() => {
            draw_notice(
                f,
                layout.viewport_rect,
                "Connecting",
                &format!(
                    "Connecting to Rex at {}...\n\nPress {leave}.",
                    sanitize_label(&snap.endpoint, 120)
                ),
            );
        }
        _ if snap.session_empty => {
            let label = snap
                .active_session_label
                .as_deref()
                .map(|s| sanitize_label(s, 48))
                .unwrap_or_else(|| "session".to_owned());
            draw_notice(
                f,
                layout.viewport_rect,
                "Empty Session",
                &format!(
                    "Session `{label}` has no windows.\n\nPress `{}` to create a tab or `{}` for commands.",
                    key_hint(Command::TabNew),
                    key_hint(Command::PaletteCommands)
                ),
            );
        }
        _ if layout.panes.is_empty() && layout.floating_layers.is_empty() => {
            draw_notice(
                f,
                layout.viewport_rect,
                "Restoring",
                "Waiting for session layout...",
            );
        }
        _ => {
            layout.panes_rendered = true;
            draw_dividers(f, &layout.dividers);
            let any_zoomed =
                snap.zoomed_block_id.is_some() || snap.floating_zoomed_block_id.is_some();
            for pane in &layout.panes {
                let is_focused = focused_block_id == Some(pane.block_id.as_str());
                let is_hovered = hovered_pane.as_deref() == Some(pane.block_id.as_str());
                let info = snap.panes.get(&pane.block_id);
                let frame = snap.frames.get(&pane.block_id).map(|arc| arc.as_ref());
                if let Some(hdr) = pane.header_rect {
                    let label = pane_label(snap, &pane.block_id);
                    draw_pane_header(
                        f, hdr, pane, info, &label, is_focused, any_zoomed, is_hovered, cfg.icons,
                    );
                }
                // Peeked panes usually have no stream: a labelled placeholder, not "Restoring".
                if layout.peeked && frame.is_none() {
                    let label = pane_label(snap, &pane.block_id);
                    draw_notice(
                        f,
                        pane.content_rect,
                        &sanitize_label(&label, 40),
                        "drop on an edge to place the pane here",
                    );
                    continue;
                }
                let copy_cursor = match mode {
                    UiMode::Copy {
                        block_id,
                        cursor_x,
                        cursor_y,
                        ..
                    } if block_id == &pane.block_id => Some((*cursor_x, *cursor_y)),
                    _ => None,
                };
                let c = draw_pane_content(
                    f,
                    pane.content_rect,
                    info,
                    frame,
                    snap.restoring_since.get(&pane.block_id).copied(),
                    cfg.truecolor,
                    copy_cursor,
                );
                draw_scrollbar(f, pane, frame, is_focused, cfg.pointer.hovered_scrollbar);
                if copy_cursor.is_some() || is_focused {
                    pane_cursor = c;
                }
            }

            // Render non-minimized Rex floating layers in back-to-front z-order over tiled panes.
            // If an upper floating layer covers a lower pane's cursor, suppress the covered cursor.
            for layer in &layout.floating_layers {
                if let Some(c) = pane_cursor
                    && rect_contains(layer.outer_rect, c.x, c.y)
                {
                    pane_cursor = None;
                }
                if let Some(c) = draw_floating_layer(
                    f,
                    layer,
                    snap,
                    mode,
                    focused_block_id,
                    hovered_pane.as_deref(),
                    cfg,
                ) {
                    pane_cursor = Some(c);
                }
            }
        }
    }

    if layout.status_bar_rect.height > 0 {
        draw_status_bar(f, &mut layout, snap, mode, cfg);
    }
    let hover = hovered(&layout, snap, mode, cfg);
    draw_pointer(f, &cfg.pointer, hover.map(|(rect, _)| rect), &layout);

    // Overlays draw last and own the outer cursor (e.g., Prompt input bar).
    let overlay_cursor = draw_overlay(
        f,
        total,
        mode,
        snap,
        cfg.pointer.hovered_scrollbar,
        cfg.truecolor,
        &mut layout,
    );
    let final_cursor = if mode.is_overlay() {
        overlay_cursor
    } else {
        pane_cursor
    };

    if let Some(c) = final_cursor {
        f.set_cursor_position((c.x, c.y));
    }
    (layout, final_cursor)
}

fn draw_floating_layer(
    f: &mut RatatuiFrame<'_>,
    layer: &FloatingLayerSlot,
    snap: &HostSnapshot,
    mode: &UiMode,
    focused_block_id: Option<&str>,
    hovered_pane: Option<&str>,
    cfg: &UiRenderConfig,
) -> Option<OuterCursor> {
    f.render_widget(Clear, layer.outer_rect);
    let layer_focused = layer
        .panes
        .iter()
        .any(|p| focused_block_id == Some(p.block_id.as_str()));
    let border_style = if layer_focused {
        Style::default()
            .fg(theme().accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme().border)
    };
    let title = format!(
        " {} ",
        sanitize_label(
            &layer.title,
            usize::from(layer.outer_rect.width.saturating_sub(10))
        )
    );
    let block = Block::default()
        .borders(Borders::ALL)
        .title(title)
        .style(theme().base())
        .border_style(border_style);
    f.render_widget(block, layer.outer_rect);

    let buf = f.buffer_mut();
    if let Some(min_btn) = layer.minimize_btn {
        buf.set_string(min_btn.x, min_btn.y, "[-]", border_style);
    }
    if let Some(handle) = layer.resize_handle
        && let Some(cell) = buf.cell_mut((handle.x, handle.y))
    {
        cell.set_symbol("◢").set_style(border_style);
    }

    draw_dividers(f, &layer.dividers);
    let mut out_cursor = None;
    for pane in &layer.panes {
        let is_focused = focused_block_id == Some(pane.block_id.as_str());
        let is_hovered = hovered_pane == Some(pane.block_id.as_str());
        let info = snap.panes.get(&pane.block_id);
        let frame = snap.frames.get(&pane.block_id).map(|arc| arc.as_ref());
        if let Some(hdr) = pane.header_rect {
            let label = pane_label(snap, &pane.block_id);
            draw_pane_header(
                f, hdr, pane, info, &label, is_focused, false, is_hovered, cfg.icons,
            );
        }
        let copy_cursor = match mode {
            UiMode::Copy {
                block_id,
                cursor_x,
                cursor_y,
                ..
            } if block_id == &pane.block_id => Some((*cursor_x, *cursor_y)),
            _ => None,
        };
        let c = draw_pane_content(
            f,
            pane.content_rect,
            info,
            frame,
            snap.restoring_since.get(&pane.block_id).copied(),
            cfg.truecolor,
            copy_cursor,
        );
        draw_scrollbar(f, pane, frame, is_focused, cfg.pointer.hovered_scrollbar);
        if copy_cursor.is_some() || is_focused {
            out_cursor = c;
        }
    }
    out_cursor
}

fn draw_dividers(f: &mut RatatuiFrame<'_>, dividers: &[DividerSlot]) {
    if dividers.is_empty() {
        return;
    }
    let buf = f.buffer_mut();
    let style = Style::default().fg(theme().border).bg(theme().pane_bg);
    // Collect divider bitmasks per cell (1=up, 2=down, 4=left, 8=right) so nested splits draw
    // clean box-drawing tees (`├`, `┤`, `┬`, `┴`) and crosses (`┼`) instead of gaps.
    let mut cells: std::collections::HashMap<(u16, u16), u8> = std::collections::HashMap::new();
    for d in dividers {
        match d.direction {
            SplitDirection::Vertical => {
                for x in d.span_start..d.span_end {
                    *cells.entry((x, d.line_pos)).or_insert(0) |= 4 | 8;
                }
            }
            _ => {
                for y in d.span_start..d.span_end {
                    *cells.entry((d.line_pos, y)).or_insert(0) |= 1 | 2;
                }
            }
        }
    }
    // Check orthogonal neighbors of every divider cell to upgrade T-junctions where a child
    // divider meets a parent divider line without overlapping it.
    let keys: Vec<(u16, u16)> = cells.keys().copied().collect();
    for (x, y) in keys {
        let mut mask = cells[&(x, y)];
        if y > 0 && cells.get(&(x, y - 1)).is_some_and(|m| m & 2 != 0) {
            mask |= 1;
        }
        if cells.get(&(x, y + 1)).is_some_and(|m| m & 1 != 0) {
            mask |= 2;
        }
        if x > 0 && cells.get(&(x - 1, y)).is_some_and(|m| m & 8 != 0) {
            mask |= 4;
        }
        if cells.get(&(x + 1, y)).is_some_and(|m| m & 4 != 0) {
            mask |= 8;
        }
        let sym = match mask {
            15 => "┼",
            11 => "├", // up + down + right
            7 => "┤",  // up + down + left
            14 => "┬", // down + left + right
            13 => "┴", // up + left + right
            12 => "─",
            _ => "│",
        };
        if let Some(cell) = buf.cell_mut((x, y)) {
            cell.set_symbol(sym).set_style(style);
        }
    }
}

/// Header label: the pane's name, or its goto entry when peeking at another tab.
fn pane_label(snap: &HostSnapshot, block_id: &str) -> String {
    snap.panes
        .get(block_id)
        .map(|i| i.label.clone())
        .or_else(|| {
            snap.goto_entries
                .iter()
                .find(|e| e.host_id == snap.host_id && e.block_id == block_id)
                .map(|e| e.block_label.clone())
        })
        .unwrap_or_else(|| "Pane".to_owned())
}

/// Herdr-style scrollbar in the pane's reserved lane: a thin `▕` track with a thumb sized to the
/// visible share of history, only while there is scrollback. Brighter for the focused pane.
fn draw_scrollbar(
    f: &mut RatatuiFrame<'_>,
    pane: &PaneSlot,
    frame: Option<&Frame>,
    focused: bool,
    hovered_scrollbar: Option<Rect>,
) {
    let Some(track) = pane.scrollbar_rect else {
        return;
    };
    let expanded = hovered_scrollbar == Some(track);
    let buf = f.buffer_mut();
    let track = track.intersection(*buf.area());
    let thumb = frame
        .and_then(|fr| scrollbar_thumb(fr.scrollback_total, fr.scrollback_offset, fr.rows, track));
    draw_scrollbar_track(buf, track, thumb, expanded, focused, theme().pane_bg);
}

pub(crate) fn draw_scrollbar_track(
    buf: &mut ratatui::buffer::Buffer,
    track: Rect,
    thumb: Option<(u16, u16)>,
    expanded: bool,
    focused: bool,
    bg: Color,
) {
    let track_color = theme().scroll_track;
    let (thumb_color, thumb_glyph) = if focused {
        (theme().scroll_thumb_focused, "▐")
    } else {
        (theme().scroll_thumb, "▕")
    };
    for y in track.y..track.y + track.height {
        let Some(cell) = buf.cell_mut((track.x, y)) else {
            continue;
        };
        cell.reset();
        cell.set_bg(bg);
        match thumb {
            Some((top, len)) if (top..top + len).contains(&y) => {
                cell.set_symbol(if expanded { "█" } else { thumb_glyph })
                    .set_fg(thumb_color);
            }
            Some(_) if expanded => {
                cell.set_bg(track_color);
            }
            Some(_) => {
                cell.set_symbol("▕").set_fg(track_color);
            }
            None => {
                cell.set_symbol(" ");
            }
        }
    }
}

/// What the pointer is on, unless a dialog or a drag has its attention.
fn hovered(
    layout: &ComputedLayout,
    snap: &HostSnapshot,
    mode: &UiMode,
    cfg: &UiRenderConfig,
) -> Option<(Rect, String)> {
    let (x, y) = cfg.pointer.position?;
    if mode.is_overlay() || cfg.pointer.drop.is_some() {
        return None;
    }
    hover_target(layout, snap, x, y)
}

/// Hover highlight and drag preview, drawn over the workspace (below overlays).
fn draw_pointer(
    f: &mut RatatuiFrame<'_>,
    pointer: &PointerUi,
    hover: Option<Rect>,
    layout: &ComputedLayout,
) {
    let buf = f.buffer_mut();
    let area = *buf.area();
    let clip = |r: Rect| r.intersection(area);
    if let Some(r) = hover {
        // Rows and tabs are wide: a hint of a highlight is enough, and their colours mean
        // something. The active ones keep their stronger look.
        let surface = layout.hover_surface(r);
        if let Some((area, on_bar)) = surface {
            let active = theme().active().bg;
            for p in clip(area).positions() {
                if let Some(cell) = buf.cell_mut(p)
                    && Some(cell.bg) != active
                {
                    cell.set_style(if on_bar {
                        theme().bar_hover()
                    } else {
                        theme().row_hover()
                    });
                }
            }
        }
        // A button, possibly on one of those.
        if !layout.is_hover_surface(r) {
            for p in clip(r).positions() {
                if let Some(cell) = buf.cell_mut(p) {
                    cell.set_style(theme().hover());
                }
            }
        }
    }
    if let Some(DropPreview {
        rect,
        marker,
        valid,
        ..
    }) = &pointer.drop
    {
        let color = if *valid {
            theme().accent
        } else {
            theme().error
        };
        let r = clip(*rect);
        for p in r.positions() {
            if let Some(cell) = buf.cell_mut(p) {
                if *marker {
                    cell.set_symbol(if r.width == 1 { "┃" } else { "━" })
                        .set_style(Style::default().fg(color).add_modifier(Modifier::BOLD));
                } else {
                    cell.set_bg(if *valid {
                        theme().drop_valid
                    } else {
                        theme().drop_invalid
                    });
                }
            }
        }
    }
}

/// Keep two path components so panes in identically named directories are distinguishable.
pub(crate) fn short_cwd(cwd: &str) -> &str {
    let path = cwd.trim_end_matches('/');
    if path.is_empty() {
        return cwd;
    }
    let mut separators = path.rmatch_indices('/');
    separators.next();
    match separators.next() {
        Some((index, _)) if index > 0 => &path[index + 1..],
        _ => path,
    }
}

/// Name and attention state take priority over progress and location when space is tight.
fn pane_title(label: &str, info: Option<&PaneInfo>, width: usize) -> String {
    use crate::ui::tabs::display_width;

    let padding = if width > 1 { " " } else { "" };
    let available = width - padding.len();
    let name = sanitize_label(label, available);
    let name = if name.trim().is_empty() {
        "Pane"
    } else {
        &name
    };
    let state = info.map_or(ProgramState::Idle, |p| p.state);
    let bell = info.is_some_and(|p| p.unseen_bell);
    let status = match state {
        ProgramState::Blocked => Some(match info.and_then(|p| p.blocked_kind) {
            Some(crate::rex::activity::BlockedKind::Permission) => "permission needed",
            Some(crate::rex::activity::BlockedKind::Auth) => "auth needed",
            Some(crate::rex::activity::BlockedKind::Question) => "awaiting answer",
            None => "blocked",
        }),
        ProgramState::Error => Some("failed"),
        ProgramState::Idle if bell => Some("bell"),
        _ => None,
    };
    let (glyph, _) = state_badge(state, bell);
    let activity_room = available.saturating_sub(display_width(name).min(8));
    let activity = if let Some(text) = status.filter(|s| display_width(s) + 3 <= activity_room) {
        format!(" · {text}")
    } else if status.is_some() && available >= 3 {
        format!(" {glyph}")
    } else {
        String::new()
    };
    let name_budget = available.saturating_sub(display_width(&activity));
    let name = sanitize_label(name, name_budget);
    let mut remaining = name_budget.saturating_sub(display_width(&name));
    let progress = info
        .and_then(|p| p.progress)
        .map(|p| format!(" {}", p.short_label()))
        .filter(|s| display_width(s) <= remaining);
    if let Some(s) = &progress {
        remaining -= display_width(s);
    }
    let mut title = format!("{padding}{name}");
    if let Some(cwd) = info.and_then(|p| p.cwd.as_deref()) {
        let cwd = sanitize_label(short_cwd(cwd), 32);
        if !cwd.is_empty() && display_width(&cwd) + 3 <= remaining {
            title.push_str(" · ");
            title.push_str(&cwd);
        }
    }
    title.push_str(&activity);
    if let Some(progress) = progress {
        title.push_str(&progress);
    }
    // What the agent is doing gets whatever room is left, if it is enough to be useful.
    if let Some(msg) = info
        .filter(|_| state != ProgramState::Idle)
        .and_then(|p| p.status_msg.as_deref())
    {
        let room = width.saturating_sub(display_width(&title) + 3);
        let msg = ellipsize(msg.trim(), room);
        if room >= 8 && !msg.is_empty() {
            title.push_str(" · ");
            title.push_str(&msg);
        }
    }
    title
}

#[allow(clippy::too_many_arguments)]
fn draw_pane_header(
    f: &mut RatatuiFrame<'_>,
    area: Rect,
    pane: &PaneSlot,
    info: Option<&PaneInfo>,
    label: &str,
    focused: bool,
    zoomed: bool,
    hovered: bool,
    icons: IconSet,
) {
    let buf = f.buffer_mut();
    let state = info.map_or(ProgramState::Idle, |i| i.state);
    let style = if focused {
        theme().active()
    } else {
        match state {
            ProgramState::Blocked => theme().bar().fg(theme().warning),
            ProgramState::Error => theme().bar().fg(theme().error),
            ProgramState::Working | ProgramState::Done | ProgramState::Idle => theme().bar(),
        }
    };
    let style = if hovered && !focused {
        style.patch(theme().bar_hover())
    } else {
        style
    };
    for x in area.x..area.x + area.width {
        if let Some(cell) = buf.cell_mut((x, area.y)) {
            cell.reset();
            cell.set_symbol(" ").set_style(style);
        }
    }

    let max_title = usize::from(pane.title_rect.map_or(area.width, |r| r.width));
    let title = pane_title(label, info, max_title);
    buf.set_string(area.x, area.y, title, style);

    for (b, r) in &pane.buttons {
        let glyph = icons.button(*b, zoomed && *b == HeaderButton::Zoom);
        buf.set_string(r.x + r.width / 2, r.y, glyph, style);
    }
}

fn draw_pane_content(
    f: &mut RatatuiFrame<'_>,
    area: Rect,
    info: Option<&PaneInfo>,
    frame: Option<&Frame>,
    restoring_since: Option<std::time::Instant>,
    truecolor: bool,
    copy_cursor: Option<(u16, u16)>,
) -> Option<OuterCursor> {
    if let Some(i) = info {
        if let Some(err) = i.stream_error.as_deref() {
            draw_notice(
                f,
                area,
                "Stream Error",
                &format!(
                    "{}\n\nRun `{}` from the command palette ({}) to retry.",
                    sanitize_label(err, 200),
                    Command::HostRetry.spec().title,
                    key_hint(Command::PaletteCommands)
                ),
            );
            return None;
        }
        if !i.is_terminal {
            let desc = i
                .description
                .as_deref()
                .map(|d| sanitize_label(d, 100))
                .unwrap_or_default();
            draw_notice(
                f,
                area,
                "Non-Terminal Block",
                &format!(
                    "Block: {}\nCreator: {}\n{}\n\nPlaceholder pane (preserved in layout).",
                    sanitize_label(&i.label, 64),
                    sanitize_label(&i.creator_name, 64),
                    desc
                ),
            );
            return None;
        }
    }

    if let Some(fr) = frame {
        draw_terminal_frame(f, area, fr, truecolor, copy_cursor)
    } else if restoring_since.is_some_and(|s| s.elapsed() < RESTORE_NOTICE_DELAY) {
        None
    } else {
        draw_notice(f, area, "Restoring", "Restoring terminal snapshot...");
        None
    }
}

fn draw_notice(f: &mut RatatuiFrame<'_>, area: Rect, title: &str, body: &str) {
    if area.width < 4 || area.height < 3 {
        return;
    }
    let widget = Paragraph::new(body)
        .style(Style::default().fg(theme().pane_text).bg(theme().pane_bg))
        .block(
            Block::bordered()
                .title(title)
                .border_style(Style::default().fg(theme().border)),
        )
        .wrap(Wrap { trim: false });
    f.render_widget(widget, area);
}

pub(crate) fn draw_terminal_frame(
    f: &mut RatatuiFrame<'_>,
    area: Rect,
    frame: &Frame,
    truecolor: bool,
    copy_cursor: Option<(u16, u16)>,
) -> Option<OuterCursor> {
    let buf = f.buffer_mut();
    let vis_rows = usize::from(area.height);
    let vis_cols = usize::from(area.width);
    if vis_rows == 0 || vis_cols == 0 {
        return None;
    }

    let base_bg = if frame.bg_from_program || frame.reverse_colors {
        rgb_to_color(frame.bg, truecolor)
    } else {
        theme().pane_bg
    };
    let blank_style = Style::default().fg(theme().pane_text).bg(base_bg);
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            if let Some(dst) = buf.cell_mut((x, y)) {
                dst.reset();
                dst.set_symbol(" ").set_style(blank_style);
            }
        }
    }

    let row_start = crop_row_start(frame, vis_rows);

    for rel_y in 0..vis_rows {
        let src_y = row_start + rel_y;
        let out_y = area.y + rel_y as u16;
        let Some(row) = frame.cells.get(src_y) else {
            break;
        };
        let sel_range = frame.selection_rows.get(src_y).copied().flatten();
        for rel_x in 0..vis_cols {
            let out_x = area.x + rel_x as u16;
            let Some(cell) = row.get(rel_x) else {
                break;
            };
            match cell.wide {
                CellWidthKind::SpacerTail => {
                    if let Some(dst) = buf.cell_mut((out_x, out_y)) {
                        dst.set_skip(true);
                    }
                    continue;
                }
                CellWidthKind::SpacerHead => continue,
                CellWidthKind::Wide if rel_x + 1 >= vis_cols => continue,
                CellWidthKind::Narrow | CellWidthKind::Wide => {}
            }

            let is_selected =
                sel_range.is_some_and(|(sx, ex)| (rel_x as u16) >= sx && (rel_x as u16) <= ex);
            let fg_color = if is_selected {
                theme().selection_text
            } else if !cell.explicit_fg && !frame.bg_from_program && !frame.reverse_colors {
                theme().pane_text
            } else {
                rgb_to_color(cell.fg, truecolor)
            };
            let bg_color = if is_selected {
                theme().selection_bg
            } else if cell.explicit_bg || frame.bg_from_program || frame.reverse_colors {
                rgb_to_color(cell.bg, truecolor)
            } else {
                theme().pane_bg
            };

            let mut style = Style::default().fg(fg_color).bg(bg_color);
            let mut mods = Modifier::empty();
            if cell.bold {
                mods |= Modifier::BOLD;
            }
            if cell.italic {
                mods |= Modifier::ITALIC;
            }
            if cell.faint {
                mods |= Modifier::DIM;
            }
            if cell.strikethrough {
                mods |= Modifier::CROSSED_OUT;
            }
            if cell.underline {
                mods |= Modifier::UNDERLINED;
            }
            style = style.add_modifier(mods);

            if let Some(dst) = buf.cell_mut((out_x, out_y)) {
                let sym = if cell.text.is_empty() {
                    " "
                } else {
                    &cell.text
                };
                dst.set_symbol(sym).set_style(style);
            }
        }
    }

    if let Some((cx, cy)) = copy_cursor {
        let cy_u = usize::from(cy);
        let cx_u = usize::from(cx);
        if cy_u >= row_start && cy_u < row_start + vis_rows && cx_u < vis_cols {
            return Some(OuterCursor {
                x: area.x + cx,
                y: area.y + (cy_u - row_start) as u16,
                blinking: false,
                shape: CursorShape::Block,
            });
        }
        return None;
    }

    if let Some((done, total)) = frame.images_loading
        && area.width >= 16
        && area.height >= 1
    {
        const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let spin = FRAMES[((ms / 80) as usize) % FRAMES.len()];
        let label = format!(" {spin} images {done}/{total} ");
        let w = label.chars().count() as u16;
        if w <= area.width {
            let x = area.x + area.width - w;
            buf.set_string(x, area.y, &label, theme().accent_badge());
        }
    }

    gate_cursor(frame.cursor, area, row_start, vis_cols, vis_rows)
}

/// Gate cursor visibility, password input, cropping, and `at_wide_tail` head snapping.
pub fn gate_cursor(
    cursor: Option<CursorInfo>,
    area: Rect,
    row_start: usize,
    vis_cols: usize,
    vis_rows: usize,
) -> Option<OuterCursor> {
    let c = cursor?;
    if !c.visible || c.password_input {
        return None;
    }
    let cy = usize::from(c.y);
    if cy < row_start || cy >= row_start + vis_rows {
        return None;
    }
    let cx = if c.at_wide_tail {
        usize::from(c.x).saturating_sub(1)
    } else {
        usize::from(c.x)
    };
    if cx >= vis_cols {
        return None;
    }
    Some(OuterCursor {
        x: area.x + cx as u16,
        y: area.y + (cy - row_start) as u16,
        blinking: c.blinking,
        shape: c.shape,
    })
}

/// Narrower status bars keep their space for status.
const SETTINGS_BUTTON_MIN_WIDTH: u16 = 90;

/// Folder, scroll position and agent message of the focused pane, for the status bar.
fn focused_pane_context(snap: &HostSnapshot, width: usize) -> Option<String> {
    let block_id = snap.target.as_ref().map(|t| t.block_id.as_str())?;
    let mut parts = Vec::new();
    // First, because it explains why typing seems to do nothing.
    if let Some(frame) = snap.frames.get(block_id)
        && frame.scrollback_offset > 0
    {
        parts.push(format!("↑ {} lines", frame.scrollback_offset));
    }
    if let Some(info) = snap.panes.get(block_id) {
        if let Some(cwd) = info.cwd.as_deref().filter(|c| !c.is_empty()) {
            parts.push(display_path(cwd, 40));
        }
        parts.extend(
            info.status_msg
                .as_deref()
                .map(|m| m.trim().to_owned())
                .filter(|m| !m.is_empty()),
        );
    }
    let text = sanitize_label(&parts.join(" · "), width.saturating_sub(2));
    (!text.is_empty()).then_some(text)
}

/// `path` with `$HOME` as `~`, or only its last two folders when longer than `max` cells.
pub fn display_path(path: &str, max: usize) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    let home = home.trim_end_matches('/');
    let full = match path.strip_prefix(home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => path.to_owned(),
    };
    if crate::ui::tabs::display_width(&full) <= max {
        full
    } else {
        format!("…/{}", short_cwd(path))
    }
}

fn draw_status_bar(
    f: &mut RatatuiFrame<'_>,
    layout: &mut ComputedLayout,
    snap: &HostSnapshot,
    mode: &UiMode,
    cfg: &UiRenderConfig,
) {
    let full = layout.status_bar_rect;
    let bar = theme().bar();
    f.render_widget(Block::default().style(bar), full);
    // Right edge: clickable palette button.
    let btn_text = format!(" {} Commands ", cfg.icons.palette());
    let btn_w = sanitize_label(&btn_text, 64).chars().count() as u16;
    let area = if full.width > btn_w + 20 {
        let btn = Rect::new(full.x + full.width - btn_w, full.y, btn_w, 1);
        f.buffer_mut()
            .set_string(btn.x, btn.y, &btn_text, theme().button());
        layout.palette_btns.push(btn);
        let mut right = btn.x;
        // The palette has it too, so it is the first to go when space is short.
        let label = format!(" {} Settings ", cfg.icons.settings());
        let w = label.chars().count() as u16;
        if full.width >= SETTINGS_BUTTON_MIN_WIDTH {
            let settings = Rect::new(btn.x - w - 1, full.y, w, 1);
            f.buffer_mut()
                .set_string(settings.x, settings.y, label, theme().button());
            layout.settings_btn = Some(settings);
            right = settings.x;
        }
        // One cell apart from the status labels.
        Rect::new(full.x, full.y, right - full.x - 1, 1)
    } else {
        full
    };
    // Status indicators (mode, prompt, zoom, stall, connection) right-aligned before it.
    let mut right = area.x + area.width;
    for (text, style) in crate::ui::tabs::status_chips(snap, mode).into_iter().rev() {
        let w = sanitize_label(&text, 64).chars().count() as u16;
        if right.saturating_sub(area.x) < w + 24 {
            break;
        }
        right -= w;
        f.buffer_mut().set_string(right, area.y, &text, style);
        right -= 1;
    }
    // What the agents elsewhere are up to; the part that needs you is a button.
    let counts = Counts::of(snap.goto_entries.iter().filter(|e| !e.is_active));
    if let Some(text) = counts.attention() {
        let text = format!(" {text} ");
        let w = text.chars().count() as u16;
        if right.saturating_sub(area.x) >= w + 24 {
            right -= w;
            let style = if counts.blocked > 0 {
                theme().warning_badge()
            } else if counts.failed > 0 {
                theme().danger_badge()
            } else {
                theme().button()
            };
            f.buffer_mut().set_string(right, area.y, &text, style);
            layout.attention_btn = Some(Rect::new(right, area.y, w, 1));
            right -= 1;
        }
    }
    if counts.working > 0 {
        let text = format!(" ● {} working ", counts.working);
        let w = text.chars().count() as u16;
        if right.saturating_sub(area.x) >= w + 24 {
            right -= w;
            f.buffer_mut().set_string(right, area.y, &text, bar);
            f.buffer_mut()[(right + 1, area.y)].set_fg(theme().success);
        }
    }
    let area = Rect::new(area.x, area.y, right - area.x, 1);
    let mut spans = Vec::new();

    // Pointer feedback outranks notices: it describes what the mouse is about to do.
    if let Some(drop) = &cfg.pointer.drop {
        spans.push(Span::styled(
            format!(" {} ", sanitize_label(&drop.label, 60)),
            if drop.valid {
                theme().accent_badge()
            } else {
                theme().danger_badge()
            },
        ));
    } else if let Some((_, hint)) = hovered(layout, snap, mode, cfg) {
        spans.push(Span::styled(
            format!(" {} ", sanitize_label(&hint, 120)),
            theme().bar(),
        ));
    } else if let Some(notice) = snap.notice.as_deref() {
        spans.push(Span::styled(
            format!(" {} ", sanitize_label(notice, 120)),
            theme().active(),
        ));
    } else if *mode == UiMode::Terminal
        && let Some(context) = focused_pane_context(snap, usize::from(area.width))
    {
        spans.push(Span::styled(
            format!(" {context} "),
            Style::default().fg(theme().bar_text),
        ));
    } else if !snap.shadowed_bindings.is_empty() && *mode == UiMode::Terminal {
        spans.push(Span::styled(
            format!(
                " ! tui-rex shortcuts shadow {} rex binding(s): see Commands ",
                snap.shadowed_bindings.len()
            ),
            Style::default().fg(theme().warning),
        ));
    }

    let hint = match mode {
        UiMode::Resize => "  h/j/k/l: resize 5% · Shift: 1% · Enter/Esc: exit".to_owned(),
        UiMode::Copy {
            block_id,
            searching,
            search_backward,
            search_query,
            visual,
            ..
        } => {
            let fr = snap.frames.get(block_id);
            let scroll_tag = fr
                .filter(|f| f.scrollback_offset > 0)
                .map(|f| format!(" [-{}/{}]", f.scrollback_offset, f.scrollback_total))
                .unwrap_or_default();
            if *searching {
                let sigil = if *search_backward { '?' } else { '/' };
                format!(
                    "  Search{scroll_tag}: {sigil}{}_  (Enter: find · Esc: cancel)",
                    sanitize_label(search_query, 32)
                )
            } else {
                let match_tag = fr
                    .filter(|f| f.search_total > 0)
                    .map(|f| {
                        format!(
                            " [{}/{}]",
                            f.search_index.map(|i| i + 1).unwrap_or(0),
                            f.search_total
                        )
                    })
                    .unwrap_or_default();
                let vis_tag = match visual {
                    Some(crate::input::keys::CopyVisual::Char) => " VISUAL",
                    Some(crate::input::keys::CopyVisual::Line) => " V-LINE",
                    Some(crate::input::keys::CopyVisual::Block) => " V-BLOCK",
                    None => "",
                };
                format!(
                    " {vis_tag}{scroll_tag}{match_tag}  hjkl/wbe · v/V/^v · y/Y/A yank · /? n/N · [/] prompt · g/G · Esc"
                )
            }
        }
        UiMode::ContextMenu { .. } => "  j/k: select · Enter: run · Esc: close".to_owned(),
        _ => String::new(),
    };
    if spans.is_empty() && !hint.is_empty() {
        spans.push(Span::styled(hint, Style::default().fg(theme().bar_text)));
    }

    // Where the focused pane is, as far as the sidebar doesn't already show it.
    let host = sanitize_label(&snap.host_label, 14);
    let remote = snap.host_id != "local" || !snap.endpoint.starts_with("unix://");
    let session = snap
        .active_session_label
        .as_deref()
        .filter(|_| layout.sidebar_rect.is_none());
    let location = match session {
        Some(session) if remote && !host.is_empty() => format!("{host} / {session}"),
        Some(session) => session.to_owned(),
        None if remote => host,
        None => String::new(),
    };
    // Cap it when feedback needs room.
    let budget = if spans.is_empty() {
        area.width
    } else {
        area.width / 3
    };
    let location = sanitize_label(&location, usize::from(budget.saturating_sub(2).min(32)));
    if !location.is_empty() {
        spans.insert(
            0,
            Span::styled(
                format!(" {location} "),
                Style::default()
                    .fg(theme().bar_text)
                    .add_modifier(Modifier::BOLD),
            ),
        );
    }

    let bar = Paragraph::new(Line::from(spans)).style(Style::default().bg(theme().bar_bg));
    f.render_widget(bar, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{rex::terminal::Cell, ui::layout::PaneHeaderMode};
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::Arc;

    #[test]
    fn pane_title_drops_location_before_name_or_activity() {
        let mut info = PaneInfo {
            block_id: "b1".into(),
            label: "Claude Code".into(),
            creator_name: String::new(),
            flavor: String::new(),
            owner: None,
            owned_by_self: true,
            is_terminal: true,
            description: None,
            stream_error: None,
            state: ProgramState::Idle,
            blocked_kind: None,
            app_name: None,
            status_msg: Some("Verbose agent message".into()),
            process_name: None,
            title: None,
            cwd: Some("/home/user/Workspace/tui-rex/src/".into()),
            progress: None,
            unseen_bell: false,
            shell_idle: false,
            exited: false,
            floating_layer_id: None,
        };
        assert_eq!(
            pane_title(&info.label, Some(&info), 48),
            " Claude Code · tui-rex/src"
        );
        assert_eq!(pane_title(&info.label, Some(&info), 14), " Claude Code");
        info.state = ProgramState::Working;
        assert_eq!(
            pane_title(&info.label, Some(&info), 60),
            " Claude Code · tui-rex/src · Verbose agent message"
        );
        assert_eq!(
            pane_title(&info.label, Some(&info), 34),
            " Claude Code · tui-rex/src",
            "no message fragment too short to read"
        );
        info.state = ProgramState::Blocked;
        info.blocked_kind = Some(crate::rex::activity::BlockedKind::Permission);
        assert_eq!(
            pane_title(&info.label, Some(&info), 48),
            " Claude Code · tui-rex/src · permission needed"
        );
        assert_eq!(pane_title(&info.label, Some(&info), 14), " Claude Code !");
    }

    #[test]
    fn sanitize_strips_controls_separators_and_truncates_by_display_width() {
        let dirty = "ok\x1b]9;evil\x07\u{2028}\u{202e}name\u{009c}!";
        assert_eq!(sanitize_label(dirty, 64), "ok]9;evilname!");
        assert_eq!(sanitize_label("世界界", 5), "世界");
        assert_eq!(ellipsize("running tests", 13), "running tests");
        assert_eq!(ellipsize("running tests", 9), "running…");
        assert_eq!(ellipsize("世界界", 5), "世界…");
        assert_eq!(ellipsize("ab", 1), "…");
        assert_eq!(ellipsize("ab", 0), "");
    }

    #[test]
    fn cursor_gating_respects_visibility_password_crop_and_wide_tail() {
        let area = Rect::new(0, 0, 10, 5);
        let hidden = CursorInfo {
            x: 2,
            y: 1,
            at_wide_tail: false,
            visible: false,
            blinking: false,
            password_input: false,
            shape: CursorShape::Block,
        };
        assert!(gate_cursor(Some(hidden), area, 0, 10, 5).is_none());

        let pwd = CursorInfo {
            visible: true,
            password_input: true,
            ..hidden
        };
        assert!(gate_cursor(Some(pwd), area, 0, 10, 5).is_none());

        let tail = CursorInfo {
            x: 5,
            y: 2,
            at_wide_tail: true,
            visible: true,
            blinking: true,
            password_input: false,
            shape: CursorShape::Bar,
        };
        let out = gate_cursor(Some(tail), area, 1, 10, 5).unwrap();
        assert_eq!(out.x, 4);
        assert_eq!(out.y, 1);
        assert!(out.blinking);
        assert_eq!(out.shape, CursorShape::Bar);
    }

    #[test]
    fn render_blanks_stale_cells_marks_spacer_skip_and_uses_reset_for_default_fg() {
        let backend = TestBackend::new(6, 4);
        let mut term = Terminal::new(backend).unwrap();
        let make_cell = |text: &str, wide: CellWidthKind| Cell {
            text: text.to_owned(),
            wide,
            explicit_fg: false,
            explicit_bg: false,
            fg: 0xffffff,
            bg: 0x000000,
            underline_color: None,
            bold: false,
            italic: false,
            faint: false,
            strikethrough: false,
            underline: false,
            overline: false,
        };
        let frame = Arc::new(Frame {
            cols: 3,
            rows: 1,
            cell_width_px: 0,
            cell_height_px: 0,
            cells: vec![vec![
                make_cell("A", CellWidthKind::Narrow),
                make_cell("界", CellWidthKind::Wide),
                make_cell("", CellWidthKind::SpacerTail),
            ]],
            fg: 0xffffff,
            bg: 0x000000,
            bg_from_program: false,
            reverse_colors: false,
            cursor: None,
            mouse_tracking: false,
            alt_screen: false,
            alternate_scroll: false,
            exit_code: None,
            scrollback_offset: 0,
            scrollback_total: 0,
            screen_epoch: 0,
            selection_rows: Vec::new(),
            search_total: 0,
            search_index: None,
            search_cursor: None,
            placements: Vec::new(),
            images_loading: None,
        });
        let mut snap = HostSnapshot::initial("unix:///tmp/rex.sock".into());
        snap.status = ConnectionStatus::Connected;
        snap.target = Some(crate::rex::state::ActiveTarget {
            session_id: "s1".into(),
            session_label: "work".into(),
            window_id: "w1".into(),
            window_label: "main".into(),
            block_id: "b1".into(),
            block_label: "sh".into(),
            creator_name: crate::rex::state::TERMINAL_CREATOR.into(),
            owner: None,
            is_terminal: true,
        });
        snap.frames.insert("b1".into(), frame.clone());
        snap.frame = Some(frame);

        let cfg = UiRenderConfig {
            chrome: ChromeLayoutConfig {
                sidebar_visible: false,
                sidebar_width: 24,
                sidebar_auto_collapse_cols: 90,
                pane_headers: PaneHeaderMode::Hidden,
                pane_scrollbars: false,
                agents_collapsed: false,
            },
            tab_numbers: true,
            truecolor: true,
            icons: IconSet::Unicode,
            pointer: PointerUi::default(),
        };

        // Row 0 is tab bar, row 1..=2 is pane viewport, row 3 is status bar.
        term.draw(|f| {
            draw_workspace(f, &snap, &UiMode::Terminal, &cfg);
            assert!(f.buffer_mut()[(2, 1)].skip);
        })
        .unwrap();

        let buf = term.backend().buffer();
        assert_eq!(buf[(0, 1)].symbol(), "A");
        assert_eq!(buf[(0, 1)].fg, Color::Reset);
        assert_eq!(buf[(0, 1)].bg, Color::Reset);
        assert_eq!(buf[(1, 1)].symbol(), "界");
        assert_eq!(buf[(4, 2)].symbol(), " ");
    }

    #[test]
    fn rgb_quantization_produces_valid_256_indices() {
        assert_eq!(rgb_to_color(0xff0000, true), Color::Rgb(255, 0, 0));
        assert_eq!(rgb_to_color(0xff0000, false), Color::Indexed(196));
        assert_eq!(rgb_to_color(0x000000, false), Color::Indexed(16));
        assert_eq!(rgb_to_color(0xffffff, false), Color::Indexed(231));
    }
}

#[cfg(test)]
mod pointer_tests {
    use super::*;
    use crate::ui::layout::{ChromeLayoutConfig, PaneHeaderMode};
    use ratatui::{Terminal, backend::TestBackend};
    use rexrs::api::session::{Split, ViewLayoutNode};

    fn leaf(b: &str) -> Option<Box<ViewLayoutNode>> {
        Some(Box::new(ViewLayoutNode {
            block_id: Some(b.into()),
            ..Default::default()
        }))
    }

    #[test]
    fn header_buttons_show_on_focused_and_hovered_panes_only() {
        let leaf = |id: &str| {
            Some(Box::new(rexrs::api::session::ViewLayoutNode {
                block_id: Some(id.into()),
                ..Default::default()
            }))
        };
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.status = ConnectionStatus::Connected;
        snap.layout_root = Some(rexrs::api::session::ViewLayoutNode {
            split: Some(rexrs::api::session::Split {
                split_id: None,
                direction: SplitDirection::Horizontal,
                ratio: 0.5,
                before: leaf("b1"),
                after: leaf("b2"),
            }),
            ..Default::default()
        });
        snap.target = Some(crate::rex::state::ActiveTarget {
            session_id: "s".into(),
            session_label: "s".into(),
            window_id: "w".into(),
            window_label: "w".into(),
            block_id: "b1".into(),
            block_label: "b1".into(),
            creator_name: String::new(),
            owner: None,
            is_terminal: true,
        });
        let buttons = |position: Option<(u16, u16)>| {
            let cfg = UiRenderConfig {
                chrome: ChromeLayoutConfig {
                    sidebar_visible: false,
                    sidebar_width: 20,
                    sidebar_auto_collapse_cols: 0,
                    pane_headers: PaneHeaderMode::Always,
                    pane_scrollbars: true,
                    agents_collapsed: false,
                },
                tab_numbers: true,
                truecolor: true,
                icons: IconSet::Unicode,
                pointer: PointerUi {
                    position,
                    ..Default::default()
                },
            };
            let mut term = Terminal::new(TestBackend::new(100, 10)).unwrap();
            let mut lay = ComputedLayout::default();
            term.draw(|f| lay = draw_workspace(f, &snap, &UiMode::Terminal, &cfg).0)
                .unwrap();
            lay.panes
                .iter()
                .map(|p| {
                    // Hit areas follow what is drawn: without buttons the title fills the header.
                    assert_eq!(p.buttons.is_empty(), p.title_rect == p.header_rect);
                    p.buttons.len()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(buttons(None), [4, 0]);
        assert_eq!(buttons(Some((70, 5))), [4, 4]);
    }

    #[test]
    fn unfocused_tabs_and_panes_react_to_the_pointer_but_contents_do_not() {
        let leaf = |id: &str| {
            Some(Box::new(rexrs::api::session::ViewLayoutNode {
                block_id: Some(id.into()),
                ..Default::default()
            }))
        };
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.status = ConnectionStatus::Connected;
        snap.layout_root = Some(rexrs::api::session::ViewLayoutNode {
            split: Some(rexrs::api::session::Split {
                split_id: None,
                direction: SplitDirection::Horizontal,
                ratio: 0.5,
                before: leaf("b1"),
                after: leaf("b2"),
            }),
            ..Default::default()
        });
        snap.target = Some(crate::rex::state::ActiveTarget {
            session_id: "s".into(),
            session_label: "s".into(),
            window_id: "w1".into(),
            window_label: "one".into(),
            block_id: "b1".into(),
            block_label: "b1".into(),
            creator_name: String::new(),
            owner: None,
            is_terminal: true,
        });
        snap.windows = ["one", "two"]
            .map(|label| crate::rex::state::WindowTab {
                window_id: label.into(),
                label: label.into(),
                named: true,
                active: label == "one",
                zoomed: false,
                pane_count: 2,
                state: ProgramState::Idle,
                blocked_kind: None,
                progress: None,
                unseen_bell: false,
                anchor_block_id: None,
            })
            .into();
        // Columns of `y` with the quiet and with the button highlight, for the pointer at `at`.
        let draw = |at: (u16, u16), y: u16| {
            let cfg = UiRenderConfig {
                chrome: ChromeLayoutConfig {
                    sidebar_visible: false,
                    sidebar_width: 20,
                    sidebar_auto_collapse_cols: 0,
                    pane_headers: PaneHeaderMode::Always,
                    pane_scrollbars: true,
                    agents_collapsed: false,
                },
                tab_numbers: false,
                truecolor: true,
                icons: IconSet::Unicode,
                pointer: PointerUi {
                    position: Some(at),
                    ..Default::default()
                },
            };
            let mut term = Terminal::new(TestBackend::new(100, 10)).unwrap();
            let mut lay = ComputedLayout::default();
            term.draw(|f| lay = draw_workspace(f, &snap, &UiMode::Terminal, &cfg).0)
                .unwrap();
            let buf = term.backend().buffer();
            let columns = |test: &dyn Fn(&ratatui::buffer::Cell) -> bool| -> Vec<u16> {
                (0..100).filter(|&x| test(&buf[(x, y)])).collect()
            };
            let quiet = columns(&|c| c.modifier.contains(Modifier::UNDERLINED));
            let button = columns(&|c| c.bg == theme().hover_bg);
            (quiet, button, lay)
        };
        let span = |r: Rect| (r.x..r.right()).collect::<Vec<_>>();
        let none = Vec::<u16>::new();

        let (_, _, lay) = draw((50, 5), 0);
        let (one, two) = (lay.tabs[0].clone(), lay.tabs[1].clone());
        let close = two.close_btn.unwrap();
        let header = lay.panes[1].header_rect.unwrap();

        let (quiet, button, _) = draw((two.rect.x + 1, 0), 0);
        assert_eq!((quiet, button), (span(two.rect), none.clone()));
        // Its close button stands out on the highlighted tab.
        let (quiet, button, _) = draw((close.x + 1, 0), 0);
        assert_eq!((quiet, button), (span(two.rect), span(close)));
        // The active tab keeps its look.
        let (quiet, button, _) = draw((one.rect.x + 1, 0), 0);
        assert_eq!((quiet, button), (none.clone(), none.clone()));

        let (quiet, button, lay) = draw((header.x + 1, 1), 1);
        assert_eq!((quiet, button), (span(header), none.clone()));
        let zoom = lay.panes[1].buttons[2].1;
        let (quiet, button, _) = draw((zoom.x + 1, 1), 1);
        assert_eq!((quiet, button), (span(header), span(zoom)));

        // Anywhere in the pane does the same as on its header, where the buttons appear too. The
        // contents, and the focused pane, stay as they are.
        for y in 0..9 {
            let (quiet, button, lay) = draw((header.x + 5, 5), y);
            let want = if y == header.y {
                span(header)
            } else {
                none.clone()
            };
            assert_eq!((quiet, button), (want, none.clone()), "row {y}");
            assert!(!lay.panes[1].buttons.is_empty());
            let (quiet, button, _) = draw((5, 5), y);
            assert_eq!((quiet, button), (none.clone(), none.clone()), "row {y}");
        }
    }

    #[test]
    fn hover_stays_under_the_pointer_when_sidebar_rows_move() {
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.status = ConnectionStatus::Connected;
        snap.sessions = vec![crate::rex::state::SessionItem {
            session_id: "s1".into(),
            label: "work".into(),
            active: false,
            state: ProgramState::Idle,
            attention_state: None,
            blocked_kind: None,
            progress: None,
            unseen_bell: false,
            attention_count: 0,
        }];
        snap.goto_entries = vec![crate::rex::activity::GotoEntry {
            block_label: "pi".into(),
            app_name: Some("pi".into()),
            ..Default::default()
        }];
        // Rows with the hover look, given the pointer's row.
        let hovered = |y: u16, agents_collapsed| -> Vec<u16> {
            let cfg = UiRenderConfig {
                chrome: ChromeLayoutConfig {
                    sidebar_visible: true,
                    sidebar_width: 20,
                    sidebar_auto_collapse_cols: 0,
                    pane_headers: PaneHeaderMode::Always,
                    pane_scrollbars: true,
                    agents_collapsed,
                },
                tab_numbers: true,
                truecolor: true,
                icons: IconSet::Unicode,
                pointer: PointerUi {
                    position: Some((5, y)),
                    ..Default::default()
                },
            };
            let mut term = Terminal::new(TestBackend::new(100, 12)).unwrap();
            term.draw(|f| {
                draw_workspace(f, &snap, &UiMode::Terminal, &cfg);
            })
            .unwrap();
            let look = theme().row_hover().add_modifier;
            (0..12)
                .filter(|&y| term.backend().buffer()[(5, y)].modifier.contains(look))
                .collect()
        };
        assert_eq!(hovered(1, false), [1], "sessions highlight too");
        // The heading was clicked: it moves down and the pointer is on nothing.
        assert_eq!(hovered(9, false), [9]);
        assert!(hovered(9, true).is_empty());
        assert_eq!(hovered(10, true), [10]);
    }

    #[test]
    fn failed_first_connection_shows_reason_endpoint_and_keys() {
        let mut snap = HostSnapshot::initial("ws://nowhere:1".into());
        snap.status = ConnectionStatus::Reconnecting("connection refused".into());
        let cfg = UiRenderConfig {
            chrome: ChromeLayoutConfig {
                sidebar_visible: false,
                sidebar_width: 20,
                sidebar_auto_collapse_cols: 0,
                pane_headers: PaneHeaderMode::Always,
                pane_scrollbars: true,
                agents_collapsed: false,
            },
            tab_numbers: true,
            truecolor: true,
            icons: IconSet::Unicode,
            pointer: PointerUi::default(),
        };
        let mut term = Terminal::new(TestBackend::new(100, 12)).unwrap();
        term.draw(|f| {
            draw_workspace(f, &snap, &UiMode::Terminal, &cfg);
        })
        .unwrap();
        let screen: String = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        for want in [
            "Cannot Connect",
            "connection refused",
            "ws://nowhere:1",
            "`q` to quit",
        ] {
            assert!(screen.contains(want), "missing {want}: {screen}");
        }
    }

    /// Status chips live in the bottom status bar; hovering Commands highlights it.
    #[test]
    fn status_chips_render_in_status_bar_and_commands_button_reacts_to_hover() {
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.status = ConnectionStatus::Stale;
        let cfg = |pointer| UiRenderConfig {
            chrome: ChromeLayoutConfig {
                sidebar_visible: false,
                sidebar_width: 20,
                sidebar_auto_collapse_cols: 0,
                pane_headers: PaneHeaderMode::Always,
                pane_scrollbars: true,
                agents_collapsed: false,
            },
            tab_numbers: true,
            truecolor: true,
            icons: IconSet::Unicode,
            pointer,
        };
        let mut term = Terminal::new(TestBackend::new(100, 10)).unwrap();
        let mut lay = ComputedLayout::default();
        term.draw(|f| {
            lay = draw_workspace(f, &snap, &UiMode::Terminal, &cfg(PointerUi::default())).0
        })
        .unwrap();
        let row = |term: &Terminal<TestBackend>, y: u16| -> String {
            (0..100)
                .map(|x| term.backend().buffer()[(x, y)].symbol().to_owned())
                .collect()
        };
        assert!(row(&term, 9).contains("STALE"), "{}", row(&term, 9));
        assert!(!row(&term, 0).contains("STALE"));

        let settings = lay.settings_btn.unwrap();
        let label: String = row(&term, 9)
            .chars()
            .skip(settings.x.into())
            .take(settings.width.into())
            .collect();
        assert_eq!(label, " ≡ Settings ");
        assert_eq!(
            settings.right() + 1,
            lay.palette_btns[0].x,
            "one cell apart"
        );

        let btn = lay.palette_btns[0];
        let hover = PointerUi {
            position: Some((btn.x, btn.y)),
            ..Default::default()
        };
        term.draw(|f| {
            draw_workspace(f, &snap, &UiMode::Terminal, &cfg(hover.clone()));
        })
        .unwrap();
        assert_eq!(
            term.backend().buffer()[(btn.x + 1, btn.y)].bg,
            theme().hover_bg
        );
    }

    #[test]
    fn status_bar_omits_breadcrumbs_and_shows_session_only_when_sidebar_hidden() {
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.status = ConnectionStatus::Connected;
        snap.active_session_label = Some("tui-rex".into());
        snap.target = Some(crate::rex::state::ActiveTarget {
            session_id: "s1".into(),
            session_label: "tui-rex".into(),
            window_id: "w1".into(),
            window_label: "editor".into(),
            block_id: "b1".into(),
            block_label: "pane-one".into(),
            creator_name: String::new(),
            owner: None,
            is_terminal: true,
        });
        snap.windows.push(crate::rex::state::WindowTab {
            window_id: "w1".into(),
            label: "editor".into(),
            named: true,
            active: true,
            zoomed: false,
            pane_count: 1,
            state: crate::rex::activity::ProgramState::Idle,
            blocked_kind: None,
            progress: None,
            unseen_bell: false,
            anchor_block_id: Some("b1".into()),
        });
        snap.panes.insert(
            "b1".into(),
            PaneInfo {
                block_id: "b1".into(),
                label: "pane-one".into(),
                creator_name: String::new(),
                flavor: String::new(),
                owner: None,
                owned_by_self: true,
                is_terminal: true,
                description: None,
                stream_error: None,
                state: crate::rex::activity::ProgramState::Blocked,
                blocked_kind: None,
                app_name: None,
                status_msg: Some("waiting for permission".into()),
                process_name: None,
                title: None,
                cwd: None,
                progress: None,
                unseen_bell: false,
                shell_idle: false,
                exited: false,
                floating_layer_id: None,
            },
        );
        let cfg = |sidebar_visible, pointer| UiRenderConfig {
            chrome: ChromeLayoutConfig {
                sidebar_visible,
                sidebar_width: 20,
                sidebar_auto_collapse_cols: 0,
                pane_headers: PaneHeaderMode::Always,
                pane_scrollbars: false,
                agents_collapsed: false,
            },
            tab_numbers: true,
            truecolor: true,
            icons: IconSet::Unicode,
            pointer,
        };
        let render_bar = |snap: &HostSnapshot, sidebar_visible, pointer| -> String {
            let mut term = Terminal::new(TestBackend::new(100, 10)).unwrap();
            term.draw(|f| {
                draw_workspace(f, snap, &UiMode::Terminal, &cfg(sidebar_visible, pointer));
            })
            .unwrap();
            (0..100)
                .map(|x| term.backend().buffer()[(x, 9)].symbol().to_owned())
                .collect()
        };

        // Sidebar visible: no breadcrumbs, shows focused agent message.
        let bar = render_bar(&snap, true, PointerUi::default());
        assert!(bar.contains("waiting for permission"), "{bar}");
        assert!(!bar.contains("tui-rex"), "{bar}");
        assert!(!bar.contains("editor"), "{bar}");
        assert!(!bar.contains("pane-one"), "{bar}");

        // Notice outranks focused agent message.
        snap.notice = Some("Copied 3 lines".into());
        let bar = render_bar(&snap, true, PointerUi::default());
        assert!(bar.contains("Copied 3 lines"), "{bar}");
        assert!(!bar.contains("waiting for permission"), "{bar}");

        // Sidebar hidden (local): shows session name only, no host/tab/pane.
        snap.notice = None;
        snap.panes.get_mut("b1").unwrap().status_msg = None;
        let bar = render_bar(&snap, false, PointerUi::default());
        assert!(bar.contains(" tui-rex "), "{bar}");
        assert!(!bar.contains("local /"), "{bar}");
        assert!(!bar.contains("editor"), "{bar}");

        // Sidebar hidden (remote): shows host / session.
        snap.host_id = "devbox".into();
        snap.host_label = "devbox".into();
        snap.endpoint = "tcp://devbox:7000".into();
        let bar = render_bar(&snap, false, PointerUi::default());
        assert!(bar.contains(" devbox / tui-rex "), "{bar}");
    }

    #[test]
    fn restoring_notice_is_suppressed_during_grace_period() {
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.status = ConnectionStatus::Connected;
        snap.layout_root = Some(ViewLayoutNode {
            block_id: Some("b1".into()),
            ..Default::default()
        });
        let cfg = UiRenderConfig {
            chrome: ChromeLayoutConfig {
                sidebar_visible: false,
                sidebar_width: 20,
                sidebar_auto_collapse_cols: 0,
                pane_headers: PaneHeaderMode::Always,
                pane_scrollbars: false,
                agents_collapsed: false,
            },
            tab_numbers: true,
            truecolor: true,
            icons: IconSet::Unicode,
            pointer: PointerUi::default(),
        };
        let render = |snap: &HostSnapshot| -> String {
            let mut term = Terminal::new(TestBackend::new(80, 12)).unwrap();
            term.draw(|f| {
                draw_workspace(f, snap, &UiMode::Terminal, &cfg);
            })
            .unwrap();
            term.backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect()
        };

        // Freshly started stream: no "Restoring" flash.
        snap.restoring_since
            .insert("b1".into(), std::time::Instant::now());
        let text = render(&snap);
        assert!(!text.contains("Restoring terminal snapshot"), "{text}");

        // Past the grace period: shows "Restoring terminal snapshot...".
        snap.restoring_since.insert(
            "b1".into(),
            std::time::Instant::now() - RESTORE_NOTICE_DELAY - std::time::Duration::from_millis(20),
        );
        let text = render(&snap);
        assert!(text.contains("Restoring terminal snapshot"), "{text}");
    }

    /// Peeking draws the other tab's layout (and its hit-test slots); previews and hover never
    /// panic at any size.
    #[test]
    fn peek_and_drop_preview_render_at_all_sizes() {
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.status = ConnectionStatus::Connected;
        snap.layout_root = Some(ViewLayoutNode {
            block_id: Some("a1".into()),
            ..Default::default()
        });
        snap.window_layouts.insert(
            "w2".into(),
            ViewLayoutNode {
                split: Some(Split {
                    split_id: None,
                    direction: rexrs::api::Direction::Horizontal,
                    ratio: 0.5,
                    before: leaf("b1"),
                    after: leaf("b2"),
                }),
                ..Default::default()
            },
        );
        let cfg = |pointer| UiRenderConfig {
            chrome: ChromeLayoutConfig {
                sidebar_visible: true,
                sidebar_width: 20,
                sidebar_auto_collapse_cols: 0,
                pane_headers: PaneHeaderMode::Always,
                pane_scrollbars: false,
                agents_collapsed: false,
            },
            tab_numbers: true,
            truecolor: true,
            icons: IconSet::Nerd,
            pointer,
        };
        let peek = PointerUi {
            drop: Some(DropPreview {
                rect: Rect::new(60, 3, 30, 10),
                marker: false,
                valid: true,
                label: "insert right of b2".into(),
            }),
            peek_window: Some("w2".into()),
            hovered_scrollbar: None,
            position: Some((70, 5)),
        };
        for (w, h) in [(100, 30), (40, 10), (12, 4), (1, 1)] {
            let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
            let mut lay = None;
            term.draw(|f| {
                lay = Some(draw_workspace(f, &snap, &UiMode::Terminal, &cfg(peek.clone())).0)
            })
            .unwrap();
            if w == 100 {
                let ids: Vec<_> = lay.unwrap().panes.into_iter().map(|p| p.block_id).collect();
                assert_eq!(ids, ["b1", "b2"], "peeked layout drives hit-testing");
                let text: String = term
                    .backend()
                    .buffer()
                    .content()
                    .iter()
                    .map(|c| c.symbol())
                    .collect();
                assert!(text.contains("insert right of b2"));
            }
        }
    }
}
