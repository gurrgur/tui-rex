use crate::{
    input::keys::{InputAction, InputRouter, UiMode, key_event_to_rex_payload},
    rex::host::{HostCommand, HostSnapshot},
    ui::layout::{
        ComputedLayout, DividerSlot, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH, pane_cell_at,
        ratio_from_drag, rect_contains,
    },
};
use crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use serde_json::json;

const WHEEL_SCROLL_LINES: isize = 3;

#[derive(Clone, Debug)]
enum ActiveDrag {
    Sidebar,
    Divider(DividerSlot),
    PaneMouse { block_id: String, button: &'static str },
}

#[derive(Clone, Debug)]
pub enum MouseOutcome {
    None,
    /// Resize the local sidebar width (in columns).
    ResizeSidebar(u16),
    /// Request one or more `InputAction`s (host command / key / mode change).
    Actions(Vec<InputAction>),
}

#[derive(Default)]
pub struct MouseController {
    drag: Option<ActiveDrag>,
}

impl MouseController {
    pub fn cancel_drag(&mut self) {
        self.drag = None;
    }

    pub fn handle_mouse(
        &mut self,
        event: MouseEvent,
        layout: &ComputedLayout,
        snap: &HostSnapshot,
        router: &mut InputRouter,
    ) -> MouseOutcome {
        let col = event.column;
        let row = event.row;

        // Modal overlay capture: never leak clicks or wheels to panes while an overlay is open.
        if router.mode().is_overlay() {
            self.drag = None;
            if matches!(router.mode(), UiMode::Help { .. }) {
                match event.kind {
                    MouseEventKind::ScrollUp if router.scroll_help(-3) => {
                        return MouseOutcome::Actions(vec![InputAction::ModeChanged]);
                    }
                    MouseEventKind::ScrollDown if router.scroll_help(3) => {
                        return MouseOutcome::Actions(vec![InputAction::ModeChanged]);
                    }
                    _ => {}
                }
            }
            return MouseOutcome::None;
        }

        match event.kind {
            MouseEventKind::Down(button) => {
                self.handle_press(button, event.modifiers, col, row, layout, snap, router)
            }
            MouseEventKind::Drag(button) => {
                self.handle_drag(button, event.modifiers, col, row, layout, snap)
            }
            MouseEventKind::Up(button) => {
                self.handle_release(button, event.modifiers, col, row, layout, snap)
            }
            MouseEventKind::Moved => {
                // Only forward motion when hovering a mouse-tracking pane (never claims focus).
                self.handle_motion(event.modifiers, col, row, layout, snap)
            }
            MouseEventKind::ScrollUp => self.handle_wheel(true, event.modifiers, col, row, layout, snap),
            MouseEventKind::ScrollDown => self.handle_wheel(false, event.modifiers, col, row, layout, snap),
            MouseEventKind::ScrollLeft | MouseEventKind::ScrollRight => MouseOutcome::None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_press(
        &mut self,
        button: MouseButton,
        mods: KeyModifiers,
        col: u16,
        row: u16,
        layout: &ComputedLayout,
        snap: &HostSnapshot,
        router: &mut InputRouter,
    ) -> MouseOutcome {
        self.drag = None;

        if button == MouseButton::Left {
            // 1. Sidebar border drag.
            if layout.sidebar_border_x == Some(col)
                && layout
                    .sidebar_rect
                    .is_some_and(|r| row >= r.y && row < r.y + r.height)
            {
                self.drag = Some(ActiveDrag::Sidebar);
                return MouseOutcome::None;
            }

            // 2. Sidebar session row click.
            if let Some(hit) = layout
                .sidebar_rows
                .iter()
                .find(|r| rect_contains(r.rect, col, row))
            {
                return MouseOutcome::Actions(vec![InputAction::Host(HostCommand::SelectSession(
                    hit.session_id.clone(),
                ))]);
            }

            // 3. Top tab bar `+` button or tab pill click.
            if layout
                .new_tab_btn
                .is_some_and(|r| rect_contains(r, col, row))
            {
                return MouseOutcome::Actions(vec![InputAction::Host(HostCommand::NewWindow)]);
            }
            if let Some(tab) = layout.tabs.iter().find(|t| rect_contains(t.rect, col, row)) {
                return MouseOutcome::Actions(vec![InputAction::Host(HostCommand::SelectWindow(
                    tab.window_id.clone(),
                ))]);
            }

            // 4. Split divider drag.
            if let Some(div) = layout.divider_at(col, row) {
                self.drag = Some(ActiveDrag::Divider(div.clone()));
                return MouseOutcome::None;
            }
        }

        // 5. Pane header or pane content hit.
        let Some(pane) = layout.pane_at(col, row) else {
            return MouseOutcome::None;
        };

        if button == MouseButton::Left {
            if pane.zoom_btn.is_some_and(|r| rect_contains(r, col, row)) {
                return MouseOutcome::Actions(vec![InputAction::Host(HostCommand::ToggleZoom {
                    block_id: Some(pane.block_id.clone()),
                })]);
            }
            if pane.close_btn.is_some_and(|r| rect_contains(r, col, row)) {
                let label = snap
                    .panes
                    .get(&pane.block_id)
                    .map(|p| p.label.as_str())
                    .unwrap_or("pane");
                let act = router.request_close_block(Some(pane.block_id.clone()), label);
                return MouseOutcome::Actions(vec![act]);
            }
        }

        let shift_override = mods.contains(KeyModifiers::SHIFT);
        let btn_name = mouse_button_name(button);

        // If inside pane content and app tracks mouse (and user is not holding Shift), forward
        // `block.event(type="mouse")` with Shift stripped and press-only focus claim.
        if rect_contains(pane.content_rect, col, row)
            && !shift_override
            && let Some(frame) = snap.frames.get(&pane.block_id)
            && frame.mouse_tracking
        {
            let Some((x, y)) = pane_cell_at(pane.content_rect, frame, col, row, false) else {
                // Out-of-crop click: still allow left-click to focus/claim the pane, drop mouse wire event.
                if button == MouseButton::Left {
                    return MouseOutcome::Actions(vec![InputAction::Host(
                        HostCommand::FocusBlock {
                            block_id: pane.block_id.clone(),
                            take_ownership: true,
                        },
                    )]);
                }
                return MouseOutcome::None;
            };
            self.drag = Some(ActiveDrag::PaneMouse {
                block_id: pane.block_id.clone(),
                button: btn_name,
            });
            return MouseOutcome::Actions(vec![InputAction::Host(HostCommand::MouseEvent {
                block_id: pane.block_id.clone(),
                event_type: "mouse",
                payload: mouse_wire_payload("press", Some(btn_name), x, y, mods),
                claim_focus: button == MouseButton::Left,
            })]);
        }

        // Plain left-click on pane header or non-mouse-tracking pane claims focus + ownership.
        if button == MouseButton::Left {
            return MouseOutcome::Actions(vec![InputAction::Host(HostCommand::FocusBlock {
                block_id: pane.block_id.clone(),
                take_ownership: true,
            })]);
        }

        MouseOutcome::None
    }

    fn handle_drag(
        &mut self,
        button: MouseButton,
        mods: KeyModifiers,
        col: u16,
        row: u16,
        layout: &ComputedLayout,
        snap: &HostSnapshot,
    ) -> MouseOutcome {
        match self.drag.clone() {
            Some(ActiveDrag::Sidebar) => {
                let max_w = MAX_SIDEBAR_WIDTH.min(layout.total.width.saturating_sub(20));
                let new_w = col
                    .saturating_sub(layout.total.x)
                    .clamp(MIN_SIDEBAR_WIDTH, max_w.max(MIN_SIDEBAR_WIDTH));
                MouseOutcome::ResizeSidebar(new_w)
            }
            Some(ActiveDrag::Divider(div)) => {
                let ratio = ratio_from_drag(&div, col, row);
                MouseOutcome::Actions(vec![InputAction::Host(HostCommand::ResizePane {
                    direction: div.direction,
                    before_block_id: div.before_block_id,
                    after_block_id: div.after_block_id,
                    ratio,
                })])
            }
            Some(ActiveDrag::PaneMouse { block_id, .. }) => {
                if mods.contains(KeyModifiers::SHIFT) {
                    return MouseOutcome::None;
                }
                let (Some(pane), Some(frame)) =
                    (layout.pane_for_block(&block_id), snap.frames.get(&block_id))
                else {
                    return MouseOutcome::None;
                };
                if !frame.mouse_tracking {
                    return MouseOutcome::None;
                }
                // Active drags clamp to pane edges rather than dropping.
                let Some((x, y)) = pane_cell_at(pane.content_rect, frame, col, row, true) else {
                    return MouseOutcome::None;
                };
                MouseOutcome::Actions(vec![InputAction::Host(HostCommand::MouseEvent {
                    block_id,
                    event_type: "mouse",
                    payload: mouse_wire_payload("move", Some(mouse_button_name(button)), x, y, mods),
                    claim_focus: false,
                })])
            }
            None => MouseOutcome::None,
        }
    }

    fn handle_release(
        &mut self,
        button: MouseButton,
        mods: KeyModifiers,
        col: u16,
        row: u16,
        layout: &ComputedLayout,
        snap: &HostSnapshot,
    ) -> MouseOutcome {
        match self.drag.take() {
            Some(ActiveDrag::Sidebar) | Some(ActiveDrag::Divider(_)) => MouseOutcome::None,
            Some(ActiveDrag::PaneMouse {
                block_id,
                button: pressed_btn,
            }) => {
                let (Some(pane), Some(frame)) =
                    (layout.pane_for_block(&block_id), snap.frames.get(&block_id))
                else {
                    return MouseOutcome::None;
                };
                if !frame.mouse_tracking {
                    return MouseOutcome::None;
                }
                let Some((x, y)) = pane_cell_at(pane.content_rect, frame, col, row, true) else {
                    return MouseOutcome::None;
                };
                let btn = if matches!(button, MouseButton::Left | MouseButton::Right | MouseButton::Middle) {
                    mouse_button_name(button)
                } else {
                    pressed_btn
                };
                MouseOutcome::Actions(vec![InputAction::Host(HostCommand::MouseEvent {
                    block_id,
                    event_type: "mouse",
                    payload: mouse_wire_payload("release", Some(btn), x, y, mods),
                    claim_focus: false,
                })])
            }
            None => MouseOutcome::None,
        }
    }

    fn handle_motion(
        &self,
        mods: KeyModifiers,
        col: u16,
        row: u16,
        layout: &ComputedLayout,
        snap: &HostSnapshot,
    ) -> MouseOutcome {
        if mods.contains(KeyModifiers::SHIFT) {
            return MouseOutcome::None;
        }
        let Some(pane) = layout.pane_at(col, row) else {
            return MouseOutcome::None;
        };
        let Some(frame) = snap.frames.get(&pane.block_id) else {
            return MouseOutcome::None;
        };
        if !frame.mouse_tracking {
            return MouseOutcome::None;
        }
        let Some((x, y)) = pane_cell_at(pane.content_rect, frame, col, row, false) else {
            return MouseOutcome::None;
        };
        MouseOutcome::Actions(vec![InputAction::Host(HostCommand::MouseEvent {
            block_id: pane.block_id.clone(),
            event_type: "mouse",
            payload: mouse_wire_payload("move", None, x, y, mods),
            claim_focus: false,
        })])
    }

    /// Three-route wheel handling matching `rex-rune`:
    /// 1. App enabled mouse tracking (and Shift not held) → `block.event(type="wheel", ±1)`.
    /// 2. Alternate screen + DECSET 1007 (`alternate_scroll`) → synthesize Up/Down keys.
    /// 3. Otherwise → scroll local `ghostty_vt` viewport scrollback.
    fn handle_wheel(
        &self,
        up: bool,
        mods: KeyModifiers,
        col: u16,
        row: u16,
        layout: &ComputedLayout,
        snap: &HostSnapshot,
    ) -> MouseOutcome {
        let Some(pane) = layout.pane_at(col, row) else {
            return MouseOutcome::None;
        };
        if !rect_contains(pane.content_rect, col, row) {
            return MouseOutcome::None;
        }
        let Some(frame) = snap.frames.get(&pane.block_id) else {
            return MouseOutcome::None;
        };

        if frame.mouse_tracking && !mods.contains(KeyModifiers::SHIFT) {
            let Some((x, y)) = pane_cell_at(pane.content_rect, frame, col, row, false) else {
                return MouseOutcome::None;
            };
            let delta_y: i32 = if up { -1 } else { 1 };
            return MouseOutcome::Actions(vec![InputAction::Host(HostCommand::MouseEvent {
                block_id: pane.block_id.clone(),
                event_type: "wheel",
                payload: json!({
                    "x": x,
                    "y": y,
                    "delta_x": 0,
                    "delta_y": delta_y,
                }),
                claim_focus: false,
            })]);
        }

        if frame.alt_screen && frame.alternate_scroll {
            let code = if up { KeyCode::Up } else { KeyCode::Down };
            let ev = KeyEvent::new(code, KeyModifiers::NONE);
            if let Some(payload) = key_event_to_rex_payload(&ev, false) {
                let mut actions = Vec::with_capacity(WHEEL_SCROLL_LINES as usize);
                for _ in 0..WHEEL_SCROLL_LINES {
                    actions.push(InputAction::SendKey(payload.clone()));
                }
                return MouseOutcome::Actions(actions);
            }
            return MouseOutcome::None;
        }

        let delta = if up {
            -WHEEL_SCROLL_LINES
        } else {
            WHEEL_SCROLL_LINES
        };
        MouseOutcome::Actions(vec![InputAction::Host(HostCommand::ScrollBlock {
            block_id: pane.block_id.clone(),
            delta_lines: delta,
        })])
    }
}

fn mouse_button_name(button: MouseButton) -> &'static str {
    match button {
        MouseButton::Left => "left",
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
    }
}

/// Format wire `mods` string for `block.event` `mouse`, ALWAYS stripping `shift` (Shift is the
/// local selection override and forwarding it leaves server button reporting stuck).
fn format_mouse_mods_without_shift(mods: KeyModifiers) -> String {
    let mut parts = Vec::new();
    if mods.contains(KeyModifiers::CONTROL) {
        parts.push("ctrl");
    }
    if mods.contains(KeyModifiers::ALT) {
        parts.push("alt");
    }
    if mods.contains(KeyModifiers::SUPER) {
        parts.push("super");
    }
    parts.join("+")
}

fn mouse_wire_payload(
    action: &str,
    button: Option<&str>,
    x: u16,
    y: u16,
    mods: KeyModifiers,
) -> serde_json::Value {
    let mut obj = json!({
        "action": action,
        "x": x,
        "y": y,
    });
    let map = obj.as_object_mut().expect("json object");
    if let Some(b) = button {
        map.insert("button".into(), json!(b));
    }
    let m = format_mouse_mods_without_shift(mods);
    if !m.is_empty() {
        map.insert("mods".into(), json!(m));
    }
    obj
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::PrefixKey,
        rex::terminal::{Cell, CellWidthKind, Frame},
        ui::layout::PaneSlot,
    };
    use ratatui::layout::Rect;
    use std::sync::Arc;

    fn test_frame(mouse_tracking: bool, alt_screen: bool, alternate_scroll: bool) -> Arc<Frame> {
        let cell = Cell {
            text: " ".into(),
            wide: CellWidthKind::Narrow,
            explicit_fg: false,
            explicit_bg: false,
            fg: 0,
            bg: 0,
            underline_color: None,
            bold: false,
            italic: false,
            faint: false,
            strikethrough: false,
            underline: false,
            overline: false,
        };
        Arc::new(Frame {
            cols: 10,
            rows: 5,
            cell_width_px: 0,
            cell_height_px: 0,
            cells: vec![vec![cell; 10]; 5],
            fg: 0,
            bg: 0,
            bg_from_program: false,
            reverse_colors: false,
            cursor: None,
            mouse_tracking,
            alt_screen,
            alternate_scroll,
            exit_code: None,
        })
    }

    #[test]
    fn wheel_follows_three_routes_and_strips_shift_from_mouse_mods() {
        assert_eq!(
            format_mouse_mods_without_shift(KeyModifiers::SHIFT | KeyModifiers::CONTROL),
            "ctrl"
        );

        let mut layout = ComputedLayout::default();
        layout.panes.push(PaneSlot {
            block_id: "b1".into(),
            outer_rect: Rect::new(0, 0, 10, 5),
            header_rect: None,
            content_rect: Rect::new(0, 0, 10, 5),
            zoom_btn: None,
            close_btn: None,
        });

        let mut router = InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), "never".into(), false);
        let mut mouse = MouseController::default();

        // Route 1: mouse_tracking -> block.event wheel
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.frames.insert("b1".into(), test_frame(true, false, false));
        let ev = MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 2,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        match mouse.handle_mouse(ev, &layout, &snap, &mut router) {
            MouseOutcome::Actions(acts) => {
                assert!(matches!(
                    &acts[0],
                    InputAction::Host(HostCommand::MouseEvent {
                        event_type: "wheel",
                        claim_focus: false,
                        ..
                    })
                ));
            }
            other => panic!("expected wheel forward, got {other:?}"),
        }

        // Route 2: alt_screen + alternate_scroll -> synthesized arrow_up keys
        snap.frames.insert("b1".into(), test_frame(false, true, true));
        match mouse.handle_mouse(ev, &layout, &snap, &mut router) {
            MouseOutcome::Actions(acts) => {
                assert_eq!(acts.len(), WHEEL_SCROLL_LINES as usize);
                assert!(matches!(&acts[0], InputAction::SendKey(v) if v["key"] == "arrow_up"));
            }
            other => panic!("expected alt-scroll keys, got {other:?}"),
        }

        // Route 3: normal screen -> local ScrollBlock
        snap.frames.insert("b1".into(), test_frame(false, false, false));
        match mouse.handle_mouse(ev, &layout, &snap, &mut router) {
            MouseOutcome::Actions(acts) => {
                assert!(matches!(
                    &acts[0],
                    InputAction::Host(HostCommand::ScrollBlock {
                        delta_lines: -3,
                        ..
                    })
                ));
            }
            other => panic!("expected ScrollBlock, got {other:?}"),
        }
    }
}
