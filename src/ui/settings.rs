//! Drawing of the settings dialog.

use crate::{
    input::settings::{Message, Part, Row, SettingsDialog},
    rex::terminal::CursorShape,
    settings::{Kind, Setting},
    ui::{
        layout::{ComputedLayout, ListScrollbarSlot, SettingsRowSlot, list_scrollbar_thumb},
        overlays::{centered_rect, keep_visible},
        tabs::display_width,
        terminal::{OuterCursor, draw_scrollbar_track, ellipsize, sanitize_label},
        theme::{clear_dialog, dialog_block, theme},
    },
};
use ratatui::{Frame as RatatuiFrame, layout::Rect, style::Modifier};

const WIDTH: u16 = 72;
/// Border, search, separator, help and key hints.
const FIXED_ROWS: u16 = 6;
/// Room for typing a server address.
const EDIT_WIDTH: u16 = 40;

pub fn draw_settings(
    f: &mut RatatuiFrame<'_>,
    total: Rect,
    dialog: &SettingsDialog,
    hovered_scrollbar: Option<Rect>,
    layout: &mut ComputedLayout,
) -> Option<OuterCursor> {
    let rows = dialog.rows();
    // Sized for all settings, so searching doesn't resize the dialog.
    let all = Setting::ALL.len() + 4;
    let area = centered_rect(total, WIDTH, all as u16 + FIXED_ROWS);
    clear_dialog(f, area);
    let block = dialog_block(" Settings ");
    let inner = block.inner(area);
    f.render_widget(block, area);
    layout.settings_rect = Some(area);
    if inner.width < 24 || inner.height < 5 {
        return None;
    }
    let buf = f.buffer_mut();
    let width = usize::from(inner.width);
    let text = theme().base();
    let dim = text.fg(theme().dim);

    let (search, search_style) = if dialog.query.is_empty() {
        ("Type to search", dim)
    } else {
        (dialog.query.as_str(), text)
    };
    let search = sanitize_label(search, width - 2);
    buf.set_string(inner.x + 1, inner.y, &search, search_style);
    let mut cursor = OuterCursor {
        x: inner.x + 1 + display_width(&sanitize_label(&dialog.query, width - 2)) as u16,
        y: inner.y,
        blinking: true,
        shape: CursorShape::Bar,
    };

    let list = Rect::new(inner.x, inner.y + 1, inner.width, inner.height - 4);
    let visible = usize::from(list.height);
    let max_scroll = rows.len().saturating_sub(visible);
    let selected = rows
        .iter()
        .position(|r| *r == Row::Setting(dialog.selected))
        .unwrap_or(0);
    let mut top = dialog.scroll.min(max_scroll);
    if dialog.follow_selection {
        // The heading above the first setting of a section comes into view with it.
        if selected > 0 && matches!(rows[selected - 1], Row::Heading(_)) {
            top = keep_visible(top, selected - 1, visible, rows.len());
        }
        top = keep_visible(top, selected, visible, rows.len());
    }
    layout.overlay_scroll = top;
    // The scrollbar's column is always free, so controls don't move when it appears.
    let row_width = list.width - 1;
    if max_scroll > 0 {
        let track = Rect::new(list.right() - 1, list.y, 1, list.height);
        let thumb = list_scrollbar_thumb(rows.len(), top, visible, track);
        let hovered = hovered_scrollbar == Some(track);
        draw_scrollbar_track(buf, track, thumb, hovered, true, theme().bg);
        layout.list_scrollbar = Some(ListScrollbarSlot {
            track,
            total_rows: rows.len(),
            visible_rows: visible,
        });
    }
    if rows.is_empty() {
        buf.set_string(list.x + 1, list.y, "No matching settings.", dim);
    }

    for (row, y) in rows.iter().skip(top).take(visible).zip(list.y..) {
        let setting = match row {
            Row::Heading(title) => {
                buf.set_string(list.x + 1, y, title, dim.add_modifier(Modifier::BOLD));
                continue;
            }
            Row::Setting(setting) => *setting,
        };
        let is_selected = setting == dialog.selected;
        let rect = Rect::new(list.x, y, row_width, 1);
        let style = if is_selected { theme().active() } else { text };
        buf.set_style(rect, style);
        if setting.get(&dialog.context.config) != setting.default_value() {
            buf.set_string(rect.x + 1, y, "•", style);
        }
        let title = sanitize_label(setting.spec().title, usize::from(row_width) - 3);
        buf.set_string(rect.x + 3, y, title, style);

        let mut slot = SettingsRowSlot {
            setting,
            rect,
            controls: Vec::new(),
        };
        let right = rect.right() - 1;
        if is_selected && let Some((input, at)) = &dialog.editing {
            let field_w = EDIT_WIDTH.min(row_width.saturating_sub(6));
            let field = Rect::new(right - field_w, y, field_w, 1);
            let (shown, col) = scrolled_input(input, *at, usize::from(field_w));
            let blank = " ".repeat(usize::from(field_w));
            buf.set_string(field.x, y, blank, theme().bar());
            buf.set_string(field.x, y, shown, theme().bar());
            cursor.x = field.x + col as u16;
            cursor.y = y;
            slot.controls.push((Part::Value, field));
        } else {
            let label = value_label(dialog, setting);
            let label = ellipsize(&label, usize::from(row_width / 2));
            let w = display_width(&label) as u16;
            match setting.spec().kind {
                Kind::Switch => {
                    let on = setting.get(&dialog.context.config).as_bool() == Some(true);
                    let control = Rect::new(right - 7, y, 7, 1);
                    let (knob, color) = if on {
                        ("━━●", theme().accent)
                    } else {
                        ("●━━", theme().dim)
                    };
                    buf.set_string(control.x, y, format!("{label:>3}"), style);
                    buf.set_string(control.x + 4, y, knob, style.fg(color));
                    slot.controls.push((Part::Value, control));
                }
                Kind::Choice(_) | Kind::Number(_) => {
                    let control = Rect::new(right - w - 6, y, w + 6, 1);
                    buf.set_string(control.x, y, format!(" ‹ {label} › "), style);
                    let previous = Rect::new(control.x, y, 3, 1);
                    slot.controls.push((Part::Previous, previous));
                    slot.controls.push((Part::Value, control));
                }
                Kind::Text => {
                    let control = Rect::new(right - w, y, w, 1);
                    buf.set_string(control.x, y, label, style);
                    slot.controls.push((Part::Value, control));
                }
            }
        }
        layout.settings_rows.push(slot);
    }

    let line_y = inner.bottom() - 3;
    buf.set_string(inner.x, line_y, "─".repeat(width), text.fg(theme().border));
    let (help, style) = match &dialog.message {
        Some(Message::Error(error)) => (error.clone(), text.fg(theme().error)),
        Some(Message::Info(info)) => (info.clone(), text),
        None if rows.is_empty() => (String::new(), text),
        None => (help(dialog), text),
    };
    buf.set_string(inner.x + 1, line_y + 1, ellipsize(&help, width - 2), style);
    let hint = if dialog.would_force() {
        "Enter use it anyway · Esc cancel".to_owned()
    } else if dialog.editing.is_some() {
        "Enter connect · Esc cancel".to_owned()
    } else {
        format!(
            "←→ change · Del reset · Esc close · {}",
            dialog.context.file
        )
    };
    buf.set_string(inner.x + 1, line_y + 2, ellipsize(&hint, width - 2), dim);
    Some(cursor)
}

/// The setting's value, with what `auto` currently means.
fn value_label(dialog: &SettingsDialog, setting: Setting) -> String {
    let context = &dialog.context;
    let label = setting.label(&context.config);
    let is_auto = setting.get(&context.config).as_str() == Some("auto");
    match setting {
        Setting::Theme if is_auto => format!("{label} ({})", context.auto_theme),
        Setting::Images if is_auto => format!("{label} ({})", context.auto_images),
        _ => label,
    }
}

fn help(dialog: &SettingsDialog) -> String {
    let context = &dialog.context;
    let setting = dialog.selected;
    let value = setting.get(&context.config);
    match (setting, value.as_str()) {
        (Setting::Images, Some("kitty")) if !context.kitty => {
            "Your terminal didn't report Kitty images, so they may not show.".to_owned()
        }
        (Setting::Images, Some("sixel")) if !context.sixel => {
            "Your terminal didn't report Sixel images, so they may not show.".to_owned()
        }
        (Setting::Server, _) if let Some(flag) = &context.server_flag => {
            format!("Started with -S {flag}, which wins again at the next start.")
        }
        _ => setting.spec().help.to_owned(),
    }
}

/// The part of `input` that fits `width` cells with the cursor in view, and the cursor's column.
fn scrolled_input(input: &str, cursor: usize, width: usize) -> (String, usize) {
    let mut start = 0;
    while display_width(&input[start..cursor]) >= width {
        start += input[start..].chars().next().map_or(1, char::len_utf8);
    }
    (
        sanitize_label(&input[start..], width),
        display_width(&input[start..cursor]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::settings::SettingsContext;
    use ratatui::{Terminal, backend::TestBackend};

    fn render(d: &SettingsDialog, w: u16, h: u16) -> (Vec<String>, ComputedLayout) {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        let mut layout = ComputedLayout::default();
        term.draw(|f| {
            draw_settings(f, f.area(), d, None, &mut layout);
        })
        .unwrap();
        let buf = term.backend().buffer();
        let rows = (0..h)
            .map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect())
            .collect();
        (rows, layout)
    }

    fn dialog() -> SettingsDialog {
        SettingsDialog::new(SettingsContext {
            auto_theme: "dark".into(),
            auto_images: "Kitty".into(),
            file: "~/.config/tui-rex/config.toml".into(),
            ..Default::default()
        })
    }

    #[test]
    fn shows_every_setting_with_its_value_when_there_is_room() {
        let mut d = dialog();
        d.context.config.ui.tab_numbers = true;
        d.context.config.ui.terminal_title = false;
        let (rows, layout) = render(&d, 100, 40);
        let text = rows.join("\n");
        for want in [
            "‹ Auto (dark) ›",
            "‹ Auto (Kitty) ›",
            "off ●━━",
            "on ━━●",
            "local",
            "config.toml",
        ] {
            assert!(text.contains(want), "{want}: {text}");
        }
        assert_eq!(layout.settings_rows.len(), Setting::ALL.len());
        assert!(layout.list_scrollbar.is_none());
        let changed: Vec<_> = rows.iter().filter(|r| r.contains('•')).collect();
        assert!(changed.len() == 2 && changed[0].contains("Tab numbers"));
        // Controls are where they are drawn.
        for slot in &layout.settings_rows {
            for (_, r) in &slot.controls {
                assert!(slot.rect.contains((r.x, r.y).into()));
                assert!(r.right() <= slot.rect.right());
            }
        }
    }

    #[test]
    fn small_terminals_scroll_and_keep_the_selection_in_view() {
        let mut d = dialog();
        let (_, layout) = render(&d, 80, 20);
        assert!(layout.list_scrollbar.is_some());
        d.selected = Setting::Autostart;
        let (_, layout) = render(&d, 80, 20);
        let shown = |l: &ComputedLayout, s| l.settings_rows.iter().any(|r| r.setting == s);
        assert!(shown(&layout, Setting::Autostart));
        // After the wheel the view stays where it was put, selection or not.
        d.follow_selection = false;
        d.scroll = 0;
        let (_, layout) = render(&d, 80, 20);
        assert_eq!(layout.overlay_scroll, 0);
        assert!(shown(&layout, Setting::Theme) && !shown(&layout, Setting::Autostart));

        let address = "wss://a-very-long-host-name.example.com:12345/".to_owned();
        let end = address.len();
        d.editing = Some((address, end));
        for (w, h) in [(80, 24), (40, 12), (26, 9), (12, 4), (1, 1)] {
            for follow in [true, false] {
                d.follow_selection = follow;
                d.selected = Setting::Server;
                render(&d, w, h);
            }
        }
    }

    #[test]
    fn long_input_scrolls_with_the_cursor() {
        assert_eq!(scrolled_input("abc", 3, 10), ("abc".into(), 3));
        assert_eq!(scrolled_input("abcdef", 6, 4), ("def".into(), 3));
        assert_eq!(scrolled_input("abcdef", 0, 4), ("abcd".into(), 0));
        assert_eq!(scrolled_input("世界界", 9, 4), ("界".into(), 2));
    }
}
