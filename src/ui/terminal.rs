use crate::{
    input::keys::InputMode,
    rex::{
        host::{ConnectionStatus, HostSnapshot},
        terminal::{CellWidthKind, CursorInfo, CursorShape, Frame},
    },
};
use ratatui::{
    Frame as RatatuiFrame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Paragraph, Wrap},
};

/// Result of rendering one frame, including the outer cursor placement/style to apply after draw.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OuterCursor {
    pub x: u16,
    pub y: u16,
    pub blinking: bool,
    pub shape: CursorShape,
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

/// Split the full terminal area into `(pane_area, status_bar_area)`.
pub fn layout_areas(total: Rect) -> (Rect, Rect) {
    if total.height <= 1 {
        return (total, Rect::default());
    }
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(1)])
        .split(total);
    (chunks[0], chunks[1])
}

/// Draw the full Milestone 1 vertical slice view and return the gated outer cursor, if visible.
pub fn draw_snapshot(
    f: &mut RatatuiFrame<'_>,
    snap: &HostSnapshot,
    mode: InputMode,
    prefix_label: &str,
    truecolor: bool,
) -> Option<OuterCursor> {
    let (pane_area, status_area) = layout_areas(f.area());
    let cursor = match &snap.status {
        ConnectionStatus::NoServer(err) => {
            draw_notice(
                f,
                pane_area,
                "No Rex Server Available",
                &format!(
                    "{}\n\nEndpoint: {}\n\nPress `r` to retry or `q` to quit.",
                    sanitize_label(err, 240),
                    sanitize_label(&snap.endpoint, 120)
                ),
            );
            None
        }
        ConnectionStatus::Connecting if snap.frame.is_none() => {
            draw_notice(
                f,
                pane_area,
                "Connecting",
                &format!(
                    "Connecting to Rex at {}...",
                    sanitize_label(&snap.endpoint, 120)
                ),
            );
            None
        }
        _ => {
            if let Some(err) = snap.stream_error.as_deref() {
                draw_notice(
                    f,
                    pane_area,
                    "Terminal Stream Error",
                    &format!(
                        "{}\n\nPress `{prefix_label} r` to retry or `{prefix_label} q` to detach.",
                        sanitize_label(err, 240)
                    ),
                );
                None
            } else if snap.session_empty {
                let label = snap
                    .active_session_label
                    .as_deref()
                    .map(|s| sanitize_label(s, 48))
                    .unwrap_or_else(|| "session".to_owned());
                draw_notice(
                    f,
                    pane_area,
                    "Empty Session",
                    &format!(
                        "Session `{label}` has no windows.\n\nCreate a window with `rex` or press `{prefix_label} q` to detach."
                    ),
                );
                None
            } else if let Some(target) = snap.target.as_ref()
                && !target.is_terminal
            {
                draw_notice(
                    f,
                    pane_area,
                    "Non-Terminal Block",
                    &format!(
                        "Block: {}\nCreator: {}\n\nPlaceholder pane (non-terminal blocks are preserved in layout).",
                        sanitize_label(&target.block_label, 80),
                        sanitize_label(&target.creator_name, 80),
                    ),
                );
                None
            } else if let Some(frame) = snap.frame.as_deref() {
                draw_terminal_frame(f, pane_area, frame, truecolor)
            } else {
                draw_notice(f, pane_area, "Restoring", "Restoring terminal snapshot...");
                None
            }
        }
    };

    if status_area.height > 0 {
        draw_status_bar(f, status_area, snap, mode, prefix_label);
    }

    if let Some(c) = cursor {
        f.set_cursor_position((c.x, c.y));
    }
    cursor
}

fn draw_notice(f: &mut RatatuiFrame<'_>, area: Rect, title: &str, body: &str) {
    let widget = Paragraph::new(body)
        .block(Block::default().borders(Borders::ALL).title(title))
        .wrap(Wrap { trim: false });
    f.render_widget(widget, area);
}

fn draw_terminal_frame(
    f: &mut RatatuiFrame<'_>,
    area: Rect,
    frame: &Frame,
    truecolor: bool,
) -> Option<OuterCursor> {
    let buf = f.buffer_mut();
    let vis_rows = usize::from(area.height);
    let vis_cols = usize::from(area.width);
    if vis_rows == 0 || vis_cols == 0 {
        return None;
    }

    // Blank the entire viewport first so cells outside a smaller/cropped frame or clipped wide
    // glyphs never retain stale characters from previous frames.
    let base_bg = if frame.bg_from_program || frame.reverse_colors {
        rgb_to_color(frame.bg, truecolor)
    } else {
        Color::Reset
    };
    let blank_style = Style::default().fg(Color::Reset).bg(base_bg);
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
        for rel_x in 0..vis_cols {
            let out_x = area.x + rel_x as u16;
            let Some(cell) = row.get(rel_x) else {
                break;
            };
            match cell.wide {
                CellWidthKind::SpacerTail => {
                    // Mark spacer tail as skipped so ratatui's Buffer::diff never overwrites the
                    // second cell of a wide glyph even when unicode-width disagrees with Ghostty.
                    if let Some(dst) = buf.cell_mut((out_x, out_y)) {
                        dst.set_skip(true);
                    }
                    continue;
                }
                CellWidthKind::SpacerHead => {
                    // Soft-wrap padding cell at EOL remains a blank cell.
                    continue;
                }
                CellWidthKind::Wide if rel_x + 1 >= vis_cols => {
                    // Clipped wide char at the right edge of a cropped viewport remains blank.
                    continue;
                }
                CellWidthKind::Narrow | CellWidthKind::Wide => {}
            }

            let use_default_theme =
                !cell.explicit_fg && !cell.explicit_bg && !frame.bg_from_program && !frame.reverse_colors;
            let fg_color = if use_default_theme || (!cell.explicit_fg && !frame.bg_from_program && !frame.reverse_colors) {
                Color::Reset
            } else {
                rgb_to_color(cell.fg, truecolor)
            };
            let bg_color = if cell.explicit_bg || frame.bg_from_program || frame.reverse_colors {
                rgb_to_color(cell.bg, truecolor)
            } else {
                Color::Reset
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

    gate_cursor(frame.cursor, area, row_start, vis_cols, vis_rows)
}

/// Choose the top row of a cropped pane viewport so the visible cursor stays inside the viewport
/// near the bottom rather than pinned to row 0.
pub fn crop_row_start(frame: &Frame, vis_rows: usize) -> usize {
    let vis = vis_rows.max(1);
    let bottom = usize::from(frame.rows).saturating_sub(vis);
    match frame.cursor {
        Some(c) if c.visible => usize::from(c.y)
            .saturating_sub(vis.saturating_sub(1))
            .min(bottom),
        _ => bottom,
    }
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

fn draw_status_bar(
    f: &mut RatatuiFrame<'_>,
    area: Rect,
    snap: &HostSnapshot,
    mode: InputMode,
    prefix_label: &str,
) {
    let mut spans = Vec::new();
    let title = match snap.target.as_ref() {
        Some(t) => format!(
            " {} · {} · {} ",
            sanitize_label(&t.session_label, 24),
            sanitize_label(&t.window_label, 24),
            sanitize_label(&t.block_label, 24),
        ),
        None => format!(
            " {} ",
            snap.active_session_label
                .as_deref()
                .map(|s| sanitize_label(s, 32))
                .unwrap_or_else(|| sanitize_label(&snap.endpoint, 40))
        ),
    };
    spans.push(Span::styled(
        title,
        Style::default().fg(Color::White).bg(Color::DarkGray),
    ));

    if mode == InputMode::Prefix {
        spans.push(Span::styled(
            " PREFIX ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if !snap.owned_by_self
        && let Some(frame) = snap.frame.as_deref()
    {
        spans.push(Span::styled(
            format!(" VIEW {}x{} ", frame.cols, frame.rows),
            Style::default().fg(Color::Black).bg(Color::Cyan),
        ));
    }

    if snap.input_stalled {
        spans.push(Span::styled(
            " INPUT STALLED ",
            Style::default()
                .fg(Color::White)
                .bg(Color::Red)
                .add_modifier(Modifier::BOLD),
        ));
    }

    match &snap.status {
        ConnectionStatus::Stale => spans.push(Span::styled(
            " STALE ",
            Style::default().fg(Color::Black).bg(Color::Yellow),
        )),
        ConnectionStatus::Reconnecting(_) => spans.push(Span::styled(
            " RECONNECTING ",
            Style::default().fg(Color::Black).bg(Color::Yellow),
        )),
        ConnectionStatus::NoServer(_) => spans.push(Span::styled(
            " OFFLINE ",
            Style::default().fg(Color::White).bg(Color::Red),
        )),
        ConnectionStatus::Connecting | ConnectionStatus::Connected => {}
    }

    spans.push(Span::styled(
        format!("  {prefix_label} q: detach"),
        Style::default().fg(Color::Gray),
    ));

    let bar = Paragraph::new(Line::from(spans)).style(Style::default().bg(Color::Black));
    f.render_widget(bar, area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rex::terminal::Cell;
    use ratatui::{Terminal, backend::TestBackend};
    use std::sync::Arc;

    #[test]
    fn sanitize_strips_controls_separators_and_truncates_by_display_width() {
        let dirty = "ok\x1b]9;evil\x07\u{2028}\u{202e}name\u{009c}!";
        assert_eq!(sanitize_label(dirty, 64), "ok]9;evilname!");
        // 3 wide CJK chars = 6 cols; truncating to 5 cols keeps 2 chars (4 cols).
        assert_eq!(sanitize_label("世界界", 5), "世界");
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
        let backend = TestBackend::new(6, 3);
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
        });
        let mut snap = HostSnapshot::initial("unix:///tmp/rex.sock".into());
        snap.status = ConnectionStatus::Connected;
        snap.frame = Some(frame);

        term.draw(|f| {
            draw_snapshot(f, &snap, InputMode::Terminal, "ctrl+b", true);
            assert!(f.buffer_mut()[(2, 0)].skip);
        })
        .unwrap();

        let buf = term.backend().buffer();
        assert_eq!(buf[(0, 0)].symbol(), "A");
        assert_eq!(buf[(0, 0)].fg, Color::Reset);
        assert_eq!(buf[(0, 0)].bg, Color::Reset);
        assert_eq!(buf[(1, 0)].symbol(), "界");
        assert_eq!(buf[(4, 1)].symbol(), " ");
    }

    #[test]
    fn rgb_quantization_produces_valid_256_indices() {
        assert_eq!(rgb_to_color(0xff0000, true), Color::Rgb(255, 0, 0));
        assert_eq!(rgb_to_color(0xff0000, false), Color::Indexed(196));
        assert_eq!(rgb_to_color(0x000000, false), Color::Indexed(16));
        assert_eq!(rgb_to_color(0xffffff, false), Color::Indexed(231));
    }
}
