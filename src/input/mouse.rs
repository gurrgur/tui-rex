use crate::{
    input::keys::{
        ContextMenuAction, ContextMenuItem, InputAction, InputRouter, UiMode,
        key_event_to_rex_payload,
    },
    rex::host::{HostCommand, HostSnapshot, ScrollAction, YankScope},
    ui::layout::{
        ComputedLayout, DividerSlot, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH, pane_cell_at,
        ratio_from_drag, rect_contains,
    },
};
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use serde_json::json;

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
}

impl MouseController {
    pub fn cancel_drag(&mut self) {
        self.drag = None;
        self.last_hover_cell = None;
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
            if matches!(router.mode(), UiMode::Help { .. }) {
                match event.kind {
                    MouseEventKind::ScrollUp if router.scroll_help(-3, snap) => {
                        actions.push(InputAction::ModeChanged);
                    }
                    MouseEventKind::ScrollDown if router.scroll_help(3, snap) => {
                        actions.push(InputAction::ModeChanged);
                    }
                    _ => {}
                }
            } else if matches!(router.mode(), UiMode::Goto { .. }) {
                match event.kind {
                    MouseEventKind::ScrollUp if router.scroll_goto(-1, snap) => {
                        actions.push(InputAction::ModeChanged);
                    }
                    MouseEventKind::ScrollDown if router.scroll_goto(1, snap) => {
                        actions.push(InputAction::ModeChanged);
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let Some(row_hit) = layout
                            .goto_rows
                            .iter()
                            .find(|r| rect_contains(r.rect, col, row))
                        {
                            router.close_overlay();
                            actions.push(InputAction::JumpToHost {
                                host_id: row_hit.host_id.clone(),
                                session_id: row_hit.session_id.clone(),
                                window_id: row_hit.window_id.clone(),
                                block_id: row_hit.block_id.clone(),
                            });
                        }
                    }
                    _ => {}
                }
            } else if matches!(router.mode(), UiMode::ContextMenu { .. }) {
                match event.kind {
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
                let items = vec![
                    ContextMenuItem {
                        label: "New tab".into(),
                        action: ContextMenuAction::NewWindowInSession {
                            host_id: hit.host_id.clone(),
                            session_id: hit.session_id.clone(),
                        },
                    },
                    ContextMenuItem {
                        label: "Rename session".into(),
                        action: ContextMenuAction::RenameSession {
                            host_id: hit.host_id.clone(),
                            session_id: hit.session_id.clone(),
                            label: label.clone(),
                        },
                    },
                    ContextMenuItem {
                        label: "Destroy session".into(),
                        action: ContextMenuAction::DestroySession {
                            host_id: hit.host_id.clone(),
                            session_id: hit.session_id.clone(),
                            label,
                        },
                    },
                ];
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
                let mut items = vec![ContextMenuItem {
                    label: "Rename tab".into(),
                    action: ContextMenuAction::RenameWindow {
                        window_id: tab_hit.window_id.clone(),
                        label: label.clone(),
                    },
                }];
                if let Some(pos) = win_pos {
                    if pos > 0 {
                        items.push(ContextMenuItem {
                            label: "Move left".into(),
                            action: ContextMenuAction::MoveWindow {
                                window_id: tab_hit.window_id.clone(),
                                before_window_id: Some(snap.windows[pos - 1].window_id.clone()),
                            },
                        });
                    }
                    if pos + 1 < snap.windows.len() {
                        let before_after = snap
                            .windows
                            .get(pos + 2)
                            .map(|w| w.window_id.clone());
                        items.push(ContextMenuItem {
                            label: "Move right".into(),
                            action: ContextMenuAction::MoveWindow {
                                window_id: tab_hit.window_id.clone(),
                                before_window_id: before_after,
                            },
                        });
                    }
                }
                for other in snap.sessions.iter().filter(|s| !s.active).take(4) {
                    items.push(ContextMenuItem {
                        label: format!("Transfer -> {}", other.label),
                        action: ContextMenuAction::TransferWindow {
                            window_id: tab_hit.window_id.clone(),
                            to_session_id: other.session_id.clone(),
                        },
                    });
                }
                items.push(ContextMenuItem {
                    label: "Close tab".into(),
                    action: ContextMenuAction::CloseWindow {
                        window_id: tab_hit.window_id.clone(),
                        label,
                    },
                });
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
                let act = router.request_close_block(pane.block_id.clone(), label, snap);
                return MouseOutcome::Actions(vec![act]);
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
            let pane_info = snap.panes.get(&pane.block_id);
            let label = pane_info
                .map(|p| p.label.clone())
                .unwrap_or_else(|| "pane".into());
            let is_terminal = pane_info.is_none_or(|p| p.is_terminal);
            let is_zoomed = snap.zoomed_block_id.as_deref() == Some(pane.block_id.as_str())
                || snap.floating_zoomed_block_id.as_deref() == Some(pane.block_id.as_str());
            let floating_lid = pane_info.and_then(|p| p.floating_layer_id.clone());
            let mut items = vec![
                ContextMenuItem {
                    label: "Split right".into(),
                    action: ContextMenuAction::SplitRight {
                        block_id: pane.block_id.clone(),
                    },
                },
                ContextMenuItem {
                    label: "Split below".into(),
                    action: ContextMenuAction::SplitDown {
                        block_id: pane.block_id.clone(),
                    },
                },
                ContextMenuItem {
                    label: if is_zoomed { "Unzoom pane" } else { "Zoom pane" }.into(),
                    action: ContextMenuAction::ToggleZoom {
                        block_id: pane.block_id.clone(),
                    },
                },
            ];
            if let Some(lid) = floating_lid {
                items.push(ContextMenuItem {
                    label: "Minimize layer".into(),
                    action: ContextMenuAction::MinimizeLayer { layer_id: lid },
                });
            } else {
                items.push(ContextMenuItem {
                    label: "Float pane".into(),
                    action: ContextMenuAction::FloatBlock {
                        block_id: pane.block_id.clone(),
                    },
                });
            }
            if is_terminal {
                items.extend([
                    ContextMenuItem {
                        label: "Copy / Yank mode".into(),
                        action: ContextMenuAction::EnterCopyMode {
                            block_id: pane.block_id.clone(),
                        },
                    },
                    ContextMenuItem {
                        label: "Yank visible screen".into(),
                        action: ContextMenuAction::YankScreen {
                            block_id: pane.block_id.clone(),
                        },
                    },
                    ContextMenuItem {
                        label: "Disown pane".into(),
                        action: ContextMenuAction::DisownBlock {
                            block_id: pane.block_id.clone(),
                        },
                    },
                ]);
            }
            items.extend([
                ContextMenuItem {
                    label: "Close pane".into(),
                    action: ContextMenuAction::CloseBlock {
                        block_id: pane.block_id.clone(),
                        label,
                    },
                },
                ContextMenuItem {
                    label: "Undo close".into(),
                    action: ContextMenuAction::UndoClose,
                },
            ]);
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
            zoom_btn: None,
            close_btn: None,
        });

        let mut router =
            InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), "never".into(), false);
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
