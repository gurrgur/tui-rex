use crate::{
    input::keys::UiMode,
    rex::{
        activity::ProgramState,
        host::{ConnectionStatus, HostSnapshot},
    },
    ui::{
        icons::IconSet,
        layout::{ComputedLayout, HEADER_BUTTON_W, HeaderButton, MinimizedLayerChipSlot, TabSlot},
        sidebar::{is_dot, state_badge},
        terminal::sanitize_label,
        theme::theme,
    },
};
use ratatui::{
    Frame as RatatuiFrame,
    layout::Rect,
    style::{Color, Modifier, Style},
};

/// Status indicators shown at the right of the status bar (mode, prompt, zoom, input stall,
/// connection health), left to right.
pub fn status_chips(snap: &HostSnapshot, mode: &UiMode) -> Vec<(String, Style)> {
    let mut chips: Vec<(String, Style)> = Vec::new();
    if let Some(chip) = mode.chip_label() {
        chips.push((
            format!(" {chip} "),
            Style::default()
                .fg(theme().badge_text)
                .bg(theme().warning)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if snap.active_prompt.is_some() {
        chips.push((
            " PROMPT ".to_owned(),
            Style::default()
                .fg(theme().alert_text)
                .bg(theme().prompt)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if snap.zoomed_block_id.is_some() || snap.floating_zoomed_block_id.is_some() {
        chips.push((
            " ZOOM ".to_owned(),
            Style::default()
                .fg(theme().badge_text)
                .bg(theme().accent)
                .add_modifier(Modifier::BOLD),
        ));
    }
    if snap.input_stalled {
        chips.push((
            " INPUT STALLED ".to_owned(),
            Style::default()
                .fg(theme().alert_text)
                .bg(theme().error)
                .add_modifier(Modifier::BOLD),
        ));
    }
    match &snap.status {
        ConnectionStatus::Stale => chips.push((
            " STALE ".to_owned(),
            Style::default().fg(theme().badge_text).bg(theme().warning),
        )),
        ConnectionStatus::Reconnecting(_) => chips.push((
            " RECONNECTING ".to_owned(),
            Style::default().fg(theme().badge_text).bg(theme().warning),
        )),
        ConnectionStatus::AccessDenied(_) => chips.push((
            " DENIED ".to_owned(),
            Style::default()
                .fg(theme().alert_text)
                .bg(theme().prompt)
                .add_modifier(Modifier::BOLD),
        )),
        ConnectionStatus::NoServer(_) => chips.push((
            " OFFLINE ".to_owned(),
            Style::default().fg(theme().alert_text).bg(theme().error),
        )),
        ConnectionStatus::Connecting => chips.push((
            " CONNECTING ".to_owned(),
            Style::default().fg(theme().bar_bg).bg(theme().bar_text),
        )),
        ConnectionStatus::Connected => {}
    }

    chips
}

/// Draw tabs in server order with their activity markers, close buttons, and the new-tab button.
pub fn draw_tab_bar(
    f: &mut RatatuiFrame<'_>,
    snap: &HostSnapshot,
    layout: &mut ComputedLayout,
    tab_numbers: bool,
    icons: IconSet,
) {
    let area = layout.tab_bar_rect;
    if area.width == 0 || area.height == 0 {
        return;
    }
    let buf = f.buffer_mut();
    let bar_bg = Style::default().fg(theme().bar_text).bg(theme().bar_bg);
    for x in area.x..area.x + area.width {
        if let Some(cell) = buf.cell_mut((x, area.y)) {
            cell.reset();
            cell.set_symbol(" ").set_style(bar_bg);
        }
    }

    let mut right_edge = area.x + area.width;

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
                .fg(theme().badge_text)
                .bg(theme().accent)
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
        let clean_name = sanitize_label(&win.label, 24);
        let base = format!(" {prefix}{clean_name}{state_suffix} ");
        let base_w = display_width(&base) as u16;
        let close_glyph = icons.button(HeaderButton::Close, false);
        let pill = format!("{base}{close_glyph} ");
        let pill_w = base_w + 2;
        let style = tab_style(win.active, win.state, win.unseen_bell);
        // Cell of the state dot inside the pill (coloured after the pill is drawn).
        let dot = (is_dot(win.state)).then(|| {
            let (_, color) = state_badge(win.state, win.unseen_bell);
            (
                x + display_width(&format!(" {prefix}{clean_name} ")) as u16,
                color,
            )
        });

        if x + pill_w > tab_limit {
            let avail = tab_limit.saturating_sub(x);
            if avail < 4 {
                break;
            }
            // Truncated pill: the close tile is the first thing to go.
            let truncated = sanitize_label(&base, usize::from(avail));
            buf.set_string(x, area.y, &truncated, style);
            color_dot(buf, dot, x + avail, area.y);
            layout.tabs.push(TabSlot {
                window_id: win.window_id.clone(),
                rect: Rect::new(x, area.y, avail, 1),
                close_btn: None,
            });
            x += avail + 1;
            break;
        }
        buf.set_string(x, area.y, &pill, style);
        color_dot(buf, dot, x + pill_w, area.y);
        layout.tabs.push(TabSlot {
            window_id: win.window_id.clone(),
            rect: Rect::new(x, area.y, pill_w, 1),
            // The space before the glyph belongs to the button, as in pane headers.
            close_btn: Some(Rect::new(x + base_w - 1, area.y, HEADER_BUTTON_W, 1)),
        });
        x += pill_w + 1;
    }

    if x + 3 <= right_edge {
        let btn_rect = Rect::new(x, area.y, 3, 1);
        buf.set_string(
            btn_rect.x,
            btn_rect.y,
            " + ",
            Style::default()
                .fg(theme().button_text)
                .bg(theme().button_bg),
        );
        layout.new_tab_btn = Some(btn_rect);
    }
}

/// Recolour the state dot at `dot.0` (if it was drawn left of `end`), keeping the pill's bg.
fn color_dot(buf: &mut ratatui::buffer::Buffer, dot: Option<(u16, Color)>, end: u16, y: u16) {
    if let Some((dx, color)) = dot
        && dx < end
        && let Some(cell) = buf.cell_mut((dx, y))
        && cell.symbol() == "●"
    {
        cell.set_fg(color);
    }
}

fn tab_style(active: bool, state: ProgramState, unseen_bell: bool) -> Style {
    if active {
        return theme().active();
    }
    match state {
        ProgramState::Blocked => Style::default()
            .fg(theme().badge_text)
            .bg(theme().warning)
            .add_modifier(Modifier::BOLD),
        ProgramState::Error => Style::default()
            .fg(theme().alert_text)
            .bg(theme().error)
            .add_modifier(Modifier::BOLD),
        ProgramState::Done | ProgramState::Working => {
            Style::default().fg(theme().bar_text).bg(theme().button_bg)
        }
        ProgramState::Idle if unseen_bell => {
            Style::default().fg(theme().warning).bg(theme().button_bg)
        }
        ProgramState::Idle => Style::default().fg(theme().bar_text).bg(theme().button_bg),
    }
}

pub(crate) fn display_width(s: &str) -> usize {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rex::state::WindowTab;
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn working_and_done_tabs_show_green_and_yellow_dots() {
        let tab = |id: &str, state| WindowTab {
            window_id: id.into(),
            label: id.into(),
            named: true,
            active: id == "a",
            zoomed: false,
            pane_count: 1,
            state,
            blocked_kind: None,
            progress: None,
            unseen_bell: false,
            anchor_block_id: None,
        };
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.status = ConnectionStatus::Connected;
        snap.windows = vec![
            tab("a", ProgramState::Working),
            tab("b", ProgramState::Done),
        ];
        let mut term = Terminal::new(TestBackend::new(60, 1)).unwrap();
        term.draw(|f| {
            let mut layout = ComputedLayout {
                tab_bar_rect: Rect::new(0, 0, 60, 1),
                ..Default::default()
            };
            draw_tab_bar(f, &snap, &mut layout, false, IconSet::Unicode);
        })
        .unwrap();
        let dots: Vec<Color> = term
            .backend()
            .buffer()
            .content()
            .iter()
            .filter(|c| c.symbol() == "●")
            .map(|c| c.fg)
            .collect();
        assert_eq!(dots, [Color::Green, Color::Yellow]);
    }

    #[test]
    fn close_buttons_show_on_active_and_inactive_tabs() {
        let tab = |id: &str| WindowTab {
            window_id: id.into(),
            label: id.into(),
            named: true,
            active: id == "a",
            zoomed: false,
            pane_count: 1,
            state: ProgramState::Idle,
            blocked_kind: None,
            progress: None,
            unseen_bell: false,
            anchor_block_id: None,
        };
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.status = ConnectionStatus::Connected;
        snap.windows = vec![tab("a"), tab("b"), tab("c")];
        let render = || {
            let mut term = Terminal::new(TestBackend::new(60, 1)).unwrap();
            let mut layout = ComputedLayout {
                tab_bar_rect: Rect::new(0, 0, 60, 1),
                ..Default::default()
            };
            term.draw(|f| draw_tab_bar(f, &snap, &mut layout, false, IconSet::Unicode))
                .unwrap();
            let text: String = term
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect();
            (text, layout.tabs)
        };
        let (text, tabs) = render();
        assert!(text.starts_with(" a ×   b ×   c × "), "{text}");
        // Three cells with the glyph centred, ending the pill, like pane header buttons.
        for t in &tabs {
            let btn = t.close_btn.unwrap();
            assert_eq!(btn.width, 3);
            assert_eq!(btn.right(), t.rect.right());
            assert_eq!(text.chars().nth(usize::from(btn.x) + 1), Some('×'));
        }
    }
}
