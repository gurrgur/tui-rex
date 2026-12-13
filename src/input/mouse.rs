use crate::{
    commands::{Command, Target, chord_label},
    input::keys::{
        ContextMenuItem, InputAction, InputRouter, UiMode,
        key_event_to_rex_payload,
    },
    rex::host::{HostCommand, HostSnapshot, ScrollAction, YankScope},
    ui::layout::{
        ComputedLayout, DividerSlot, HeaderButton, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH,
        PointerUi, find_neighbor_block,
        pane_cell_at,
        ratio_from_drag, rect_contains,
    },
};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::layout::Rect;
use serde_json::json;
use std::time::{Duration, Instant};

const WHEEL_SCROLL_LINES: isize = 3;

#[derive(Clone, Debug)]
enum ActiveDrag {
    Sidebar,
    Divider(DividerSlot),
    PaneMouse {
        block_id: String,
        button: &'static str,
        last_cell: (u16, u16),
    },
    PaneSelect {
        block_id: String,
        start_cell: (u16, u16),
        last_cell: (u16, u16),
        moved: bool,
    },
    FloatingMove {
        layer_id: String,
        start_bounds: [f64; 4],
        anchor_col: u16,
        anchor_row: u16,
    },
    FloatingResize {
        layer_id: String,
        start_bounds: [f64; 4],
        anchor_col: u16,
        anchor_row: u16,
    },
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
    /// Last forwarded hover `(block_id, x, y)` so unchanged cells don't emit duplicate motions.
    last_hover_cell: Option<(String, u16, u16)>,
    /// Hover/drag feedback for the render thread; `pointer_dirty` = not yet sent.
    pointer: PointerUi,
    pointer_dirty: bool,
    /// Last left press `(when, col, row)`, for double-click detection.
    last_click: Option<(Instant, u16, u16)>,
}

const DOUBLE_CLICK: Duration = Duration::from_millis(400);

impl MouseController {
    pub fn cancel_drag(&mut self) {
        self.drag = None;
        self.last_hover_cell = None;
        self.set_pointer(PointerUi::default());
    }

    /// Pointer feedback changed since the last call (send it to the render thread).
    pub fn take_pointer(&mut self) -> Option<PointerUi> {
        std::mem::take(&mut self.pointer_dirty).then(|| self.pointer.clone())
    }

    fn set_pointer(&mut self, pointer: PointerUi) {
        if self.pointer != pointer {
            self.pointer = pointer;
            self.pointer_dirty = true;
        }
    }

    fn set_hover(&mut self, hover: Option<(Rect, String)>) {
        if self.pointer.hover != hover {
            self.pointer.hover = hover;
            self.pointer_dirty = true;
        }
    }

    fn is_double_click(&mut self, col: u16, row: u16) -> bool {
        let now = Instant::now();
        let double = self
            .last_click
            .is_some_and(|(at, c, r)| (c, r) == (col, row) && now.duration_since(at) < DOUBLE_CLICK);
        // A double click consumes the pair, so a third click starts over.
        self.last_click = (!double).then_some((now, col, row));
        double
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

        if router.mode().is_overlay() {
            self.set_hover(None);
        } else if matches!(event.kind, MouseEventKind::Moved) {
            self.set_hover(hover_target(layout, snap, col, row));
        }

        // Modal overlay capture: emit a synthetic release if a PaneMouse drag was active so the
        // server never gets stuck with a pressed button, then suppress all pane forwarding.
        if router.mode().is_overlay() {
            let mut actions = Vec::new();
            if let Some(ActiveDrag::PaneMouse {
                block_id,
                button,
                last_cell: (x, y),
            }) = self.drag.take()
            {
                actions.push(InputAction::Host(HostCommand::MouseEvent {
                    block_id,
                    event_type: "mouse",
                    payload: mouse_wire_payload("release", Some(button), x, y, KeyModifiers::NONE),
                    claim_focus: false,
                }));
            } else {
                self.drag = None;
            }
            if matches!(router.mode(), UiMode::Palette { .. }) {
                let hit = layout
                    .palette_rows
                    .iter()
                    .find(|r| rect_contains(r.rect, col, row))
                    .map(|r| r.key.clone());
                match event.kind {
                    MouseEventKind::ScrollUp if router.scroll_palette(-1, snap) => {
                        actions.push(InputAction::ModeChanged);
                    }
                    MouseEventKind::ScrollDown if router.scroll_palette(1, snap) => {
                        actions.push(InputAction::ModeChanged);
                    }
                    MouseEventKind::Moved => {
                        if let Some(key) = hit
                            && router.hover_palette_key(&key)
                        {
                            actions.push(InputAction::ModeChanged);
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) => match hit {
                        Some(key) => actions.push(router.execute_palette_key(&key, snap)),
                        None => {
                            router.close_overlay();
                            actions.push(InputAction::ModeChanged);
                        }
                    },
                    _ => {}
                }
            } else if matches!(router.mode(), UiMode::ContextMenu { .. }) {
                match event.kind {
                    MouseEventKind::ScrollUp if router.scroll_context_menu(-1) => {
                        actions.push(InputAction::ModeChanged);
                    }
                    MouseEventKind::ScrollDown if router.scroll_context_menu(1) => {
                        actions.push(InputAction::ModeChanged);
                    }
                    MouseEventKind::Moved => {
                        if let Some(row_hit) = layout
                            .context_menu_rows
                            .iter()
                            .find(|r| rect_contains(r.rect, col, row))
                            && router.hover_context_menu(row_hit.index)
                        {
                            actions.push(InputAction::ModeChanged);
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let Some(row_hit) = layout
                            .context_menu_rows
                            .iter()
                            .find(|r| rect_contains(r.rect, col, row))
                        {
                            actions.push(router.execute_context_menu_index(row_hit.index, snap));
                        } else {
                            router.close_overlay();
                            actions.push(InputAction::ModeChanged);
                        }
                    }
                    MouseEventKind::Down(MouseButton::Right) => {
                        router.close_overlay();
                        actions.push(InputAction::ModeChanged);
                    }
                    _ => {}
                }
            }
            return if actions.is_empty() {
                MouseOutcome::None
            } else {
                MouseOutcome::Actions(actions)
            };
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
                self.handle_motion(event.modifiers, col, row, layout, snap)
            }
            MouseEventKind::ScrollUp => {
                self.handle_wheel(true, event.modifiers, col, row, layout, snap)
            }
            MouseEventKind::ScrollDown => {
                self.handle_wheel(false, event.modifiers, col, row, layout, snap)
            }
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
            // 0. Chrome buttons: `+` new session, `⌘` command palette.
            if let Some((_, host)) = layout
                .new_session_btns
                .iter()
                .find(|(r, _)| rect_contains(*r, col, row))
            {
                return MouseOutcome::Actions(vec![router.open_new_session(host.clone())]);
            }
            if layout.palette_btns.iter().any(|r| rect_contains(*r, col, row)) {
                return MouseOutcome::Actions(vec![router.run_command(
                    Command::PaletteCommands,
                    &Target::Focused,
                    snap,
                )]);
            }

            // 1. Sidebar border drag.
            if layout.sidebar_border_x == Some(col)
                && layout
                    .sidebar_rect
                    .is_some_and(|r| row >= r.y && row < r.y + r.height)
            {
                self.drag = Some(ActiveDrag::Sidebar);
                return MouseOutcome::None;
            }

            // 2a. Sidebar host group header click -> collapse/expand host.
            if let Some(host_hit) = layout
                .sidebar_hosts
                .iter()
                .find(|h| rect_contains(h.rect, col, row))
            {
                return MouseOutcome::Actions(vec![InputAction::ToggleHostCollapse(
                    host_hit.host_id.clone(),
                )]);
            }

            // 2b. Sidebar session row click (supports cross-host switching).
            if let Some(hit) = layout
                .sidebar_rows
                .iter()
                .find(|r| rect_contains(r.rect, col, row))
            {
                return MouseOutcome::Actions(vec![InputAction::SelectHostSession {
                    host_id: hit.host_id.clone(),
                    session_id: hit.session_id.clone(),
                }]);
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
            if let Some(chip) = layout
                .minimized_layer_chips
                .iter()
                .find(|c| rect_contains(c.rect, col, row))
            {
                return MouseOutcome::Actions(vec![InputAction::Host(
                    HostCommand::SetLayerState {
                        layer_id: chip.layer_id.clone(),
                        minimized: false,
                        focus: true,
                    },
                )]);
            }

            // 3b. Floating layer title bar / minimize / corner resize handle (top-to-bottom).
            if let Some(layer) = layout.floating_layer_at(col, row) {
                if layer
                    .minimize_btn
                    .is_some_and(|r| rect_contains(r, col, row))
                {
                    return MouseOutcome::Actions(vec![InputAction::Host(
                        HostCommand::SetLayerState {
                            layer_id: layer.layer_id.clone(),
                            minimized: true,
                            focus: false,
                        },
                    )]);
                }
                if layer
                    .resize_handle
                    .is_some_and(|r| rect_contains(r, col, row))
                {
                    self.drag = Some(ActiveDrag::FloatingResize {
                        layer_id: layer.layer_id.clone(),
                        start_bounds: layer.bounds,
                        anchor_col: col,
                        anchor_row: row,
                    });
                    return MouseOutcome::Actions(vec![InputAction::Host(
                        HostCommand::RaiseLayer {
                            layer_id: layer.layer_id.clone(),
                        },
                    )]);
                }
                if rect_contains(layer.title_bar_rect, col, row) {
                    self.drag = Some(ActiveDrag::FloatingMove {
                        layer_id: layer.layer_id.clone(),
                        start_bounds: layer.bounds,
                        anchor_col: col,
                        anchor_row: row,
                    });
                    return MouseOutcome::Actions(vec![InputAction::Host(
                        HostCommand::RaiseLayer {
                            layer_id: layer.layer_id.clone(),
                        },
                    )]);
                }
            }

            // 4. Split divider drag.
            if let Some(div) = layout.divider_at(col, row) {
                self.drag = Some(ActiveDrag::Divider(div.clone()));
                return MouseOutcome::None;
            }
        }

        if button == MouseButton::Right {
            let mut copy_cleanup = router.copy_exit_actions();
            // Right-click on sidebar session row -> Session context menu (carries `host_id`, H6).
            if let Some(hit) = layout
                .sidebar_rows
                .iter()
                .find(|r| rect_contains(r.rect, col, row))
            {
                let label = snap
                    .host_groups
                    .iter()
                    .find(|g| g.host_id == hit.host_id)
                    .and_then(|g| g.sessions.iter().find(|s| s.session_id == hit.session_id))
                    .or_else(|| snap.sessions.iter().find(|s| s.session_id == hit.session_id))
                    .map(|s| s.label.clone())
                    .unwrap_or_else(|| hit.session_id.clone());
                let target = Target::Session {
                    host_id: hit.host_id.clone(),
                    session_id: hit.session_id.clone(),
                    label,
                };
                let items = menu_items(
                    &[Command::TabNew, Command::SessionRename, Command::SessionDestroy],
                    &target,
                    snap,
                );
                router.open_context_menu("Session".into(), col, row, items);
                copy_cleanup.push(InputAction::ModeChanged);
                return MouseOutcome::Actions(copy_cleanup);
            }

            // Right-click on top tab pill -> Tab context menu.
            if let Some(tab_hit) = layout.tabs.iter().find(|t| rect_contains(t.rect, col, row)) {
                let win_pos = snap
                    .windows
                    .iter()
                    .position(|w| w.window_id == tab_hit.window_id);
                let label = win_pos
                    .and_then(|i| snap.windows.get(i))
                    .map(|w| w.label.clone())
                    .unwrap_or_else(|| tab_hit.window_id.clone());
                let target = Target::Window {
                    window_id: tab_hit.window_id.clone(),
                    label,
                };
                let items = menu_items(
                    &[
                        Command::TabRename,
                        Command::TabMoveLeft,
                        Command::TabMoveRight,
                        Command::TabMoveToSession,
                        Command::TabClose,
                    ],
                    &target,
                    snap,
                );
                router.open_context_menu("Tab".into(), col, row, items);
                copy_cleanup.push(InputAction::ModeChanged);
                return MouseOutcome::Actions(copy_cleanup);
            }
        }

        // 5. Pane header or pane content hit.
        let Some(pane) = layout.pane_at(col, row) else {
            return MouseOutcome::None;
        };

        if button == MouseButton::Left {
            if let Some(&(hb, r)) = pane.buttons.iter().find(|(_, r)| rect_contains(*r, col, row)) {
                let target = block_target(snap, &pane.block_id);
                return MouseOutcome::Actions(match header_button_command(hb) {
                    Some(cmd) => vec![router.run_command(cmd, &target, snap)],
                    None => {
                        let items = pane_menu_items(layout, snap, &pane.block_id);
                        router.open_context_menu("Pane".into(), r.x, r.y + 1, items);
                        vec![InputAction::ModeChanged]
                    }
                });
            }
            if pane.title_rect.is_some_and(|r| rect_contains(r, col, row)) {
                let double = self.is_double_click(col, row);
                let mut acts = vec![InputAction::Host(HostCommand::FocusBlock {
                    block_id: pane.block_id.clone(),
                    take_ownership: true,
                })];
                if double {
                    acts.push(InputAction::Host(HostCommand::ToggleZoom {
                        block_id: Some(pane.block_id.clone()),
                    }));
                }
                return MouseOutcome::Actions(acts);
            }
        }

        let shift_override = mods.contains(KeyModifiers::SHIFT);
        let btn_name = mouse_button_name(button);

        if rect_contains(pane.content_rect, col, row)
            && !shift_override
            && let Some(frame) = snap.frames.get(&pane.block_id)
            && frame.mouse_tracking
        {
            let Some((x, y)) = pane_cell_at(pane.content_rect, frame, col, row, false) else {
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
                last_cell: (x, y),
            });
            let mut acts = Vec::with_capacity(2);
            if button == MouseButton::Left
                && let Some(lid) = snap
                    .panes
                    .get(&pane.block_id)
                    .and_then(|p| p.floating_layer_id.clone())
            {
                acts.push(InputAction::Host(HostCommand::RaiseLayer { layer_id: lid }));
            }
            acts.push(InputAction::Host(HostCommand::MouseEvent {
                block_id: pane.block_id.clone(),
                event_type: "mouse",
                payload: mouse_wire_payload("press", Some(btn_name), x, y, mods),
                claim_focus: button == MouseButton::Left,
            }));
            return MouseOutcome::Actions(acts);
        }

        if button == MouseButton::Right {
            let mut acts = router.copy_exit_actions();
            let items = pane_menu_items(layout, snap, &pane.block_id);
            router.open_context_menu("Pane".into(), col, row, items);
            acts.push(InputAction::Host(HostCommand::FocusBlock {
                block_id: pane.block_id.clone(),
                take_ownership: false,
            }));
            acts.push(InputAction::ModeChanged);
            return MouseOutcome::Actions(acts);
        }

        if button == MouseButton::Left {
            if rect_contains(pane.content_rect, col, row)
                && let Some(frame) = snap.frames.get(&pane.block_id)
                && let Some((x, y)) = pane_cell_at(pane.content_rect, frame, col, row, false)
            {
                self.drag = Some(ActiveDrag::PaneSelect {
                    block_id: pane.block_id.clone(),
                    start_cell: (x, y),
                    last_cell: (x, y),
                    moved: false,
                });
            }
            let mut acts = vec![InputAction::Host(HostCommand::ClearSelection {
                block_id: pane.block_id.clone(),
            })];
            if let Some(lid) = snap
                .panes
                .get(&pane.block_id)
                .and_then(|p| p.floating_layer_id.clone())
            {
                acts.push(InputAction::Host(HostCommand::RaiseLayer { layer_id: lid }));
            }
            acts.push(InputAction::Host(HostCommand::FocusBlock {
                block_id: pane.block_id.clone(),
                take_ownership: true,
            }));
            return MouseOutcome::Actions(acts);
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
        match &mut self.drag {
            Some(ActiveDrag::Sidebar) => {
                let max_w = MAX_SIDEBAR_WIDTH.min(layout.total.width.saturating_sub(20));
                let new_w = col
                    .saturating_sub(layout.total.x)
                    .clamp(MIN_SIDEBAR_WIDTH, max_w.max(MIN_SIDEBAR_WIDTH));
                MouseOutcome::ResizeSidebar(new_w)
            }
            Some(ActiveDrag::Divider(div)) => {
                let ratio = ratio_from_drag(div, col, row);
                MouseOutcome::Actions(vec![InputAction::Host(HostCommand::ResizePane {
                    direction: div.direction,
                    before_block_id: div.before_block_id.clone(),
                    after_block_id: div.after_block_id.clone(),
                    ratio,
                })])
            }
            Some(ActiveDrag::PaneMouse {
                block_id,
                last_cell,
                ..
            }) => {
                if mods.contains(KeyModifiers::SHIFT) {
                    return MouseOutcome::None;
                }
                let (Some(pane), Some(frame)) = (
                    layout.pane_for_block(block_id),
                    snap.frames.get(block_id.as_str()),
                ) else {
                    return MouseOutcome::None;
                };
                if !frame.mouse_tracking {
                    return MouseOutcome::None;
                }
                // Active drags clamp to pane edges rather than dropping.
                let Some((x, y)) = pane_cell_at(pane.content_rect, frame, col, row, true) else {
                    return MouseOutcome::None;
                };
                if *last_cell == (x, y) {
                    return MouseOutcome::None;
                }
                *last_cell = (x, y);
                // Rex wire protocol uses `"motion"`, not `"move"`.
                MouseOutcome::Actions(vec![InputAction::Host(HostCommand::MouseEvent {
                    block_id: block_id.clone(),
                    event_type: "mouse",
                    payload: mouse_wire_payload(
                        "motion",
                        Some(mouse_button_name(button)),
                        x,
                        y,
                        mods,
                    ),
                    claim_focus: false,
                })])
            }
            Some(ActiveDrag::PaneSelect {
                block_id,
                start_cell,
                last_cell,
                moved,
            }) => {
                let (Some(pane), Some(frame)) = (
                    layout.pane_for_block(block_id),
                    snap.frames.get(block_id.as_str()),
                ) else {
                    return MouseOutcome::None;
                };
                // Active selection drags clamp to pane edges for smooth edge-of-pane selection.
                let Some((x, y)) = pane_cell_at(pane.content_rect, frame, col, row, true) else {
                    return MouseOutcome::None;
                };
                if *last_cell == (x, y) && *moved {
                    return MouseOutcome::None;
                }
                let was_moved = *moved;
                *last_cell = (x, y);
                *moved = true;
                let rectangular = mods.contains(KeyModifiers::ALT);
                if !was_moved {
                    MouseOutcome::Actions(vec![
                        InputAction::Host(HostCommand::StartSelection {
                            block_id: block_id.clone(),
                            start: *start_cell,
                            linewise: false,
                            rectangular,
                        }),
                        InputAction::Host(HostCommand::UpdateSelection {
                            block_id: block_id.clone(),
                            end: (x, y),
                            linewise: false,
                            rectangular,
                        }),
                    ])
                } else {
                    MouseOutcome::Actions(vec![InputAction::Host(HostCommand::UpdateSelection {
                        block_id: block_id.clone(),
                        end: (x, y),
                        linewise: false,
                        rectangular,
                    })])
                }
            }
            Some(ActiveDrag::FloatingMove {
                layer_id,
                start_bounds,
                anchor_col,
                anchor_row,
            }) => {
                let vp = layout.viewport_rect;
                if vp.width == 0 || vp.height == 0 {
                    return MouseOutcome::None;
                }
                let dx = (f64::from(col) - f64::from(*anchor_col)) / f64::from(vp.width);
                let dy = (f64::from(row) - f64::from(*anchor_row)) / f64::from(vp.height);
                let w = start_bounds[2];
                let h = start_bounds[3];
                let nx = (start_bounds[0] + dx).clamp(0.0, (1.0 - w).max(0.0));
                let ny = (start_bounds[1] + dy).clamp(0.0, (1.0 - h).max(0.0));
                MouseOutcome::Actions(vec![InputAction::Host(HostCommand::ResizeLayer {
                    layer_id: layer_id.clone(),
                    bounds: [nx, ny, w, h],
                })])
            }
            Some(ActiveDrag::FloatingResize {
                layer_id,
                start_bounds,
                anchor_col,
                anchor_row,
            }) => {
                let vp = layout.viewport_rect;
                if vp.width == 0 || vp.height == 0 {
                    return MouseOutcome::None;
                }
                let dx = (f64::from(col) - f64::from(*anchor_col)) / f64::from(vp.width);
                let dy = (f64::from(row) - f64::from(*anchor_row)) / f64::from(vp.height);
                let x = start_bounds[0];
                let y = start_bounds[1];
                let nw = (start_bounds[2] + dx).clamp(0.15, (1.0 - x).max(0.15));
                let nh = (start_bounds[3] + dy).clamp(0.15, (1.0 - y).max(0.15));
                MouseOutcome::Actions(vec![InputAction::Host(HostCommand::ResizeLayer {
                    layer_id: layer_id.clone(),
                    bounds: [x, y, nw, nh],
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
            Some(ActiveDrag::Sidebar)
            | Some(ActiveDrag::Divider(_))
            | Some(ActiveDrag::FloatingMove { .. })
            | Some(ActiveDrag::FloatingResize { .. }) => MouseOutcome::None,
            Some(ActiveDrag::PaneMouse {
                block_id,
                button: pressed_btn,
                last_cell: (fallback_x, fallback_y),
            }) => {
                let (x, y) = match (
                    layout.pane_for_block(&block_id),
                    snap.frames.get(&block_id),
                ) {
                    (Some(pane), Some(frame)) => {
                        pane_cell_at(pane.content_rect, frame, col, row, true)
                            .unwrap_or((fallback_x, fallback_y))
                    }
                    _ => (fallback_x, fallback_y),
                };
                let btn = if matches!(
                    button,
                    MouseButton::Left | MouseButton::Right | MouseButton::Middle
                ) {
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
            Some(ActiveDrag::PaneSelect {
                block_id, moved, ..
            }) => {
                if !moved {
                    return MouseOutcome::None;
                }
                MouseOutcome::Actions(vec![
                    InputAction::Host(HostCommand::Yank {
                        block_id: block_id.clone(),
                        scope: YankScope::Selection,
                    }),
                    InputAction::Host(HostCommand::ClearSelection { block_id }),
                ])
            }
            None => MouseOutcome::None,
        }
    }

    fn handle_motion(
        &mut self,
        mods: KeyModifiers,
        col: u16,
        row: u16,
        layout: &ComputedLayout,
        snap: &HostSnapshot,
    ) -> MouseOutcome {
        if mods.contains(KeyModifiers::SHIFT) {
            return MouseOutcome::None;
        }
        // Only forward hover motion to the focused pane and only when the hovered cell changes.
        let Some(focused_id) = snap.target.as_ref().map(|t| t.block_id.as_str()) else {
            return MouseOutcome::None;
        };
        let Some(pane) = layout.pane_at(col, row) else {
            return MouseOutcome::None;
        };
        if pane.block_id != focused_id {
            return MouseOutcome::None;
        }
        let Some(frame) = snap.frames.get(&pane.block_id) else {
            return MouseOutcome::None;
        };
        if !frame.mouse_tracking {
            return MouseOutcome::None;
        }
        let Some((x, y)) = pane_cell_at(pane.content_rect, frame, col, row, false) else {
            return MouseOutcome::None;
        };
        if self
            .last_hover_cell
            .as_ref()
            .is_some_and(|(bid, lx, ly)| bid == &pane.block_id && *lx == x && *ly == y)
        {
            return MouseOutcome::None;
        }
        self.last_hover_cell = Some((pane.block_id.clone(), x, y));
        MouseOutcome::Actions(vec![InputAction::Host(HostCommand::MouseEvent {
            block_id: pane.block_id.clone(),
            event_type: "mouse",
            payload: mouse_wire_payload("motion", None, x, y, mods),
            claim_focus: false,
        })])
    }

    /// Three-route wheel handling matching `rex-rune`:
    /// 1. App enabled mouse tracking (and Shift not held) → `block.event(type="wheel", ±1)`.
    /// 2. Alternate screen + DECSET 1007 (`alternate_scroll`) → synthesize press+release Up/Down
    ///    key pair directed to the hovered pane (`KeyTo`, never stealing focus).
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
            let press = KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Press);
            let release = KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Release);
            let mut actions = Vec::with_capacity(2);
            if let Some(p) = key_event_to_rex_payload(&press, true) {
                actions.push(InputAction::Host(HostCommand::KeyTo {
                    block_id: pane.block_id.clone(),
                    payload: p,
                }));
            }
            if let Some(r) = key_event_to_rex_payload(&release, true) {
                actions.push(InputAction::Host(HostCommand::KeyTo {
                    block_id: pane.block_id.clone(),
                    payload: r,
                }));
            }
            return if actions.is_empty() {
                MouseOutcome::None
            } else {
                MouseOutcome::Actions(actions)
            };
        }

        let delta = if up {
            -WHEEL_SCROLL_LINES
        } else {
            WHEEL_SCROLL_LINES
        };
        MouseOutcome::Actions(vec![InputAction::Host(HostCommand::ScrollBlock {
            block_id: pane.block_id.clone(),
            action: ScrollAction::Delta(delta),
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

/// Menu rows for the enabled `cmds` on `target`, titled for the target's current state.
/// The pane menu (right-click and the header's menu button), REDESIGN.md §5.2.
fn pane_menu_items(layout: &ComputedLayout, snap: &HostSnapshot, block_id: &str) -> Vec<ContextMenuItem> {
    let label = snap
        .panes
        .get(block_id)
        .map(|p| p.label.clone())
        .unwrap_or_else(|| "pane".into());
    let target = Target::Block {
        block_id: block_id.to_owned(),
        label,
    };
    use crate::ui::layout::NavDirection::{Down, Left, Right, Up};
    let mut cmds = vec![
        Command::PaneSplitRight,
        Command::PaneSplitDown,
        Command::PaneToggleZoom,
    ];
    cmds.extend(
        [Left, Right, Up, Down]
            .into_iter()
            .filter(|&d| find_neighbor_block(&layout.panes, block_id, d).is_some())
            .map(Command::PaneSwap),
    );
    cmds.extend([
        Command::PaneMoveTo,
        Command::PaneResize,
        Command::PaneFloat,
        Command::PaneCopyMode,
        Command::PaneYankScreen,
        Command::PaneDisown,
        Command::PaneUndoClose,
        Command::PaneClose,
        Command::PaletteCommands,
    ]);
    menu_items(&cmds, &target, snap)
}

/// Block target with its current label, for header buttons.
fn block_target(snap: &HostSnapshot, block_id: &str) -> Target {
    Target::Block {
        block_id: block_id.to_owned(),
        label: snap
            .panes
            .get(block_id)
            .map(|p| p.label.clone())
            .unwrap_or_else(|| "pane".into()),
    }
}

/// `None` = the menu button (opens the pane menu).
fn header_button_command(b: HeaderButton) -> Option<Command> {
    match b {
        HeaderButton::SplitRight => Some(Command::PaneSplitRight),
        HeaderButton::SplitDown => Some(Command::PaneSplitDown),
        HeaderButton::Zoom => Some(Command::PaneToggleZoom),
        HeaderButton::Close => Some(Command::PaneClose),
        HeaderButton::Menu => None,
    }
}

/// The button under the pointer and its status-bar hint (REDESIGN.md §5.1, §6).
fn hover_target(layout: &ComputedLayout, snap: &HostSnapshot, col: u16, row: u16) -> Option<(Rect, String)> {
    let hit = |r: &Rect| rect_contains(*r, col, row);
    if let Some(r) = layout.palette_btns.iter().find(|r| hit(r)) {
        return Some((*r, command_hint(Command::PaletteCommands, &Target::Focused, snap)));
    }
    if let Some((r, _)) = layout.new_session_btns.iter().find(|(r, _)| hit(r)) {
        return Some((*r, command_hint(Command::SessionNew, &Target::Focused, snap)));
    }
    if let Some(r) = layout.new_tab_btn.filter(|r| hit(r)) {
        return Some((r, command_hint(Command::TabNew, &Target::Focused, snap)));
    }
    let pane = layout.pane_at(col, row)?;
    let &(b, r) = pane.buttons.iter().find(|(_, r)| hit(r))?;
    let target = block_target(snap, &pane.block_id);
    let hint = match header_button_command(b) {
        Some(cmd) => command_hint(cmd, &target, snap),
        None => "Pane Menu".to_owned(),
    };
    Some((r, hint))
}

/// Status-bar hint for a command button: `Split Pane Right · ctrl+shift+d`.
fn command_hint(cmd: Command, target: &Target, snap: &HostSnapshot) -> String {
    let title = cmd.menu_title(target, snap);
    match chord_label(cmd) {
        Some(chord) => format!("{title} · {chord}"),
        None => title,
    }
}

fn menu_items(cmds: &[Command], target: &Target, snap: &HostSnapshot) -> Vec<ContextMenuItem> {
    cmds.iter()
        .filter(|c| c.enabled(target, snap))
        .map(|&c| ContextMenuItem {
            label: if c == Command::PaletteCommands {
                "More Commands…".into()
            } else {
                c.menu_title(target, snap)
            },
            cmd: c,
            target: target.clone(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        rex::terminal::{Cell, CellWidthKind, Frame},
        ui::layout::PaneSlot,
    };
    use ratatui::layout::Rect;
    use std::sync::Arc;

    fn header_layout() -> (ComputedLayout, HostSnapshot) {
        let chrome = crate::ui::layout::ChromeLayoutConfig {
            sidebar_visible: false,
            sidebar_width: 20,
            sidebar_auto_collapse_cols: 0,
            pane_headers: crate::ui::layout::PaneHeaderMode::Always,
        };
        let layout = crate::ui::layout::compute_layout(Rect::new(0, 0, 60, 20), chrome, None, None, Some("b1"));
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.target = Some(crate::rex::state::ActiveTarget {
            session_id: "s1".into(),
            session_label: "s1".into(),
            window_id: "w1".into(),
            window_label: "w1".into(),
            block_id: "b1".into(),
            block_label: "sh".into(),
            creator_name: "com.superlogical.terminal".into(),
            is_terminal: true,
            owner: None,
        });
        (layout, snap)
    }

    fn left(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn header_buttons_run_commands_hover_hints_and_title_double_click_zooms() {
        let (layout, snap) = header_layout();
        let mut router = InputRouter::new("never".into(), false);
        let mut mouse = MouseController::default();
        let pane = &layout.panes[0];
        let (b, r) = pane.buttons[0];
        assert_eq!(b, HeaderButton::SplitRight);

        mouse.handle_mouse(left(MouseEventKind::Moved, r.x, r.y), &layout, &snap, &mut router);
        let pointer = mouse.take_pointer().expect("hover changed");
        assert_eq!(pointer.hover.as_ref().map(|(_, h)| h.as_str()), Some("Split Pane Right"));
        assert!(mouse.take_pointer().is_none(), "unchanged hover is not resent");

        match mouse.handle_mouse(left(MouseEventKind::Down(MouseButton::Left), r.x, r.y), &layout, &snap, &mut router) {
            MouseOutcome::Actions(a) => assert!(matches!(
                &a[0],
                InputAction::Host(HostCommand::Split { anchor_block_id: Some(b), .. }) if b == "b1"
            )),
            other => panic!("{other:?}"),
        }

        let t = pane.title_rect.unwrap();
        let click = left(MouseEventKind::Down(MouseButton::Left), t.x + 1, t.y);
        let MouseOutcome::Actions(first) = mouse.handle_mouse(click, &layout, &snap, &mut router) else {
            panic!("title click");
        };
        assert_eq!(first.len(), 1, "single click only focuses");
        mouse.handle_mouse(left(MouseEventKind::Up(MouseButton::Left), t.x + 1, t.y), &layout, &snap, &mut router);
        let MouseOutcome::Actions(second) = mouse.handle_mouse(click, &layout, &snap, &mut router) else {
            panic!("title double click");
        };
        assert!(second.iter().any(|a| matches!(a, InputAction::Host(HostCommand::ToggleZoom { .. }))));

        // Menu button opens the pane menu.
        let (_, m) = *pane.buttons.iter().find(|(b, _)| *b == HeaderButton::Menu).unwrap();
        mouse.handle_mouse(left(MouseEventKind::Down(MouseButton::Left), m.x, m.y), &layout, &snap, &mut router);
        assert!(matches!(router.mode(), UiMode::ContextMenu { .. }));
    }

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
            scrollback_offset: 0,
            scrollback_total: 0,
            screen_epoch: 0,
            selection_rows: Vec::new(),
            search_total: 0,
            search_index: None,
            search_cursor: None,
        })
    }

    #[test]
    fn wheel_follows_three_routes_and_sends_motion_not_move() {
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
            title_rect: None,
            buttons: Vec::new(),
        });

        let mut router =
            InputRouter::new("never".into(), false);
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

        // Drag emits wire action `"motion"`, never `"move"`.
        let down = MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 1,
            row: 1,
            modifiers: KeyModifiers::NONE,
        };
        mouse.handle_mouse(down, &layout, &snap, &mut router);
        let drag = MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: 3,
            row: 2,
            modifiers: KeyModifiers::NONE,
        };
        match mouse.handle_mouse(drag, &layout, &snap, &mut router) {
            MouseOutcome::Actions(acts) => match &acts[0] {
                InputAction::Host(HostCommand::MouseEvent { payload, .. }) => {
                    assert_eq!(payload["action"], "motion");
                }
                other => panic!("expected MouseEvent motion, got {other:?}"),
            },
            other => panic!("expected drag motion, got {other:?}"),
        }

        // Route 2: alt_screen + alternate_scroll -> KeyTo hovered block with press+release
        snap.frames.insert("b1".into(), test_frame(false, true, true));
        match mouse.handle_mouse(ev, &layout, &snap, &mut router) {
            MouseOutcome::Actions(acts) => {
                assert_eq!(acts.len(), 2);
                assert!(matches!(
                    &acts[0],
                    InputAction::Host(HostCommand::KeyTo { block_id, payload })
                        if block_id == "b1" && payload["key"] == "arrow_up" && payload["action"] == "press"
                ));
                assert!(matches!(
                    &acts[1],
                    InputAction::Host(HostCommand::KeyTo { block_id, payload })
                        if block_id == "b1" && payload["key"] == "arrow_up" && payload["action"] == "release"
                ));
            }
            other => panic!("expected alt-scroll KeyTo pair, got {other:?}"),
        }

        // Route 3: normal screen -> local ScrollBlock
        snap.frames.insert("b1".into(), test_frame(false, false, false));
        match mouse.handle_mouse(ev, &layout, &snap, &mut router) {
            MouseOutcome::Actions(acts) => {
                assert!(matches!(
                    &acts[0],
                    InputAction::Host(HostCommand::ScrollBlock {
                        action: ScrollAction::Delta(-3),
                        ..
                    })
                ));
            }
            other => panic!("expected ScrollBlock, got {other:?}"),
        }
    }
}

