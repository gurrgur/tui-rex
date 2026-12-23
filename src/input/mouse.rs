use crate::{
    commands::{Command, Target, chord_label},
    input::drag::{self, DRAG_THRESHOLD, DragSource},
    input::keys::{ContextMenuItem, InputAction, InputRouter, UiMode, key_event_to_rex_payload},
    input::settings::Part,
    rex::activity::ProgramState,
    rex::host::{HostCommand, HostSnapshot, ScrollAction, YankScope},
    ui::layout::{
        ComputedLayout, DividerSlot, HeaderButton, MAX_SIDEBAR_WIDTH, MIN_SIDEBAR_WIDTH, PointerUi,
        find_neighbor_block, list_scrollbar_thumb, list_scrollbar_top_at, pane_cell_at,
        ratio_from_drag, rect_contains, scrollbar_offset_at, scrollbar_thumb,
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
    /// Press on a draggable tab / session / pane title, not yet moved past the threshold;
    /// releasing here is a click.
    Pending {
        source: DragSource,
        origin: (u16, u16),
    },
    /// Dragging `source`; `dwell` = tab under a pane drag and since when, `peek` = tab shown.
    Dragging {
        source: DragSource,
        dwell: Option<(String, Instant)>,
        peek: Option<String>,
    },
    Sidebar,
    /// Dragging a pane scrollbar: `grab` = row within the thumb that was grabbed, `target` = the
    /// offset already requested (frames lag, so deltas are computed against it).
    Scrollbar {
        block_id: String,
        track: Rect,
        grab: u16,
        target: u64,
    },
    /// Dragging the command palette scrollbar thumb.
    ListScrollbar {
        track: Rect,
        total_rows: usize,
        visible_rows: usize,
        grab: u16,
    },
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
    /// Last click `(when, target key)`, for double-click detection.
    last_click: Option<(Instant, String)>,
    /// What the pointer was on after its last move.
    last_hover: Option<(Rect, String)>,
    /// Position the renderer knows.
    sent_position: Option<(u16, u16)>,
    /// `(host, view revision)` the hover was computed against.
    last_view: Option<(String, u64)>,
}

const DOUBLE_CLICK: Duration = Duration::from_millis(400);
/// Hovering a tab this long during a pane drag peeks at it.
const PEEK_DWELL: Duration = Duration::from_millis(400);

impl MouseController {
    pub fn cancel_drag(&mut self) {
        self.drag = None;
        self.last_hover_cell = None;
        self.set_pointer(PointerUi::default());
    }

    /// A tab/session/pane drag (or the press that may start one) is in progress.
    pub fn is_dragging(&self) -> bool {
        matches!(
            self.drag,
            Some(ActiveDrag::Pending { .. } | ActiveDrag::Dragging { .. })
        )
    }

    /// When a pending peek should open (drive `tick` from the event loop).
    pub fn deadline(&self) -> Option<Instant> {
        match &self.drag {
            Some(ActiveDrag::Dragging {
                dwell: Some((w, since)),
                peek,
                ..
            }) if peek.as_deref() != Some(w.as_str()) => Some(*since + PEEK_DWELL),
            _ => None,
        }
    }

    /// Open the peek once the dwell elapsed (client-local: never sends `session.focus_window`).
    pub fn tick(&mut self, now: Instant) {
        if let Some(ActiveDrag::Dragging {
            dwell: Some((w, since)),
            peek,
            ..
        }) = &mut self.drag
            && now >= *since + PEEK_DWELL
            && peek.as_deref() != Some(w.as_str())
        {
            *peek = Some(w.clone());
            let mut p = self.pointer.clone();
            p.peek_window = peek.clone();
            p.drop = None;
            self.set_pointer(p);
        }
    }

    /// Pointer feedback changed since the last call (send it to the render thread).
    pub fn take_pointer(&mut self) -> Option<PointerUi> {
        std::mem::take(&mut self.pointer_dirty).then(|| {
            self.sent_position = self.pointer.position;
            self.pointer.clone()
        })
    }

    /// The overlay that hid the hover is gone: show what the pointer is on now.
    pub fn overlay_closed(&mut self) {
        self.pointer_dirty = true;
    }

    fn set_pointer(&mut self, pointer: PointerUi) {
        // So that coming back to the same thing counts as a change.
        self.last_hover = None;
        if self.pointer != pointer {
            self.pointer = pointer;
            self.pointer_dirty = true;
        }
    }

    /// Redraw when the pointer moved onto something else.
    fn set_hover(&mut self, hover: Option<(Rect, String)>) {
        if self.last_hover != hover {
            self.last_hover = hover;
            self.pointer_dirty = true;
        }
    }

    /// Track the pointer, redrawing only when it enters another pane.
    fn set_position(&mut self, col: u16, row: u16, layout: &ComputedLayout) {
        let pane = |(c, r)| layout.pane_at(c, r).map(|p| p.block_id.as_str());
        if self.pointer.position.and_then(pane) != pane((col, row)) {
            self.pointer_dirty = true;
        }
        self.pointer.position = Some((col, row));
    }

    fn set_scrollbar_hover(&mut self, track: Option<Rect>) {
        if self.pointer.hovered_scrollbar != track {
            self.pointer.hovered_scrollbar = track;
            self.pointer_dirty = true;
        }
    }

    /// A press on a draggable item released without dragging: the item's click action.
    fn click(&mut self, source: DragSource) -> Vec<InputAction> {
        match source {
            DragSource::Tab { window_id, .. } => {
                vec![InputAction::Host(HostCommand::SelectWindow(window_id))]
            }
            DragSource::Session {
                host_id,
                session_id,
            } => vec![InputAction::SelectHostSession {
                host_id,
                session_id,
            }],
            DragSource::Pane { block_id, .. } => {
                let mut acts = vec![InputAction::Host(HostCommand::FocusBlock {
                    block_id: block_id.clone(),
                    take_ownership: true,
                })];
                if self.is_double_click(&format!("title:{block_id}")) {
                    acts.push(InputAction::Host(HostCommand::ToggleZoom {
                        block_id: Some(block_id),
                    }));
                }
                acts
            }
        }
    }

    /// Second click on the same `target` (e.g. `title:<block>`) within the window.
    fn is_double_click(&mut self, target: &str) -> bool {
        let now = Instant::now();
        let double = self
            .last_click
            .as_ref()
            .is_some_and(|(at, t)| t == target && now.duration_since(*at) < DOUBLE_CLICK);
        // A double click consumes the pair, so a third click starts over.
        self.last_click = (!double).then(|| (now, target.to_owned()));
        double
    }

    /// Drop hover and any drag whose source vanished or moved host/session (call per snapshot).
    /// Hover rects belong to the old layout, so they go whenever the view changes.
    pub fn on_snapshot(&mut self, snap: &HostSnapshot) {
        let view = (snap.host_id.clone(), snap.view_revision);
        if self.last_view.as_ref() != Some(&view) {
            self.last_view = Some(view);
            self.set_scrollbar_hover(None);
            // Which pane is under the pointer may have changed.
            self.pointer_dirty |= self.pointer.position.is_some();
        }
        let stale = match &self.drag {
            Some(ActiveDrag::Pending { source, .. } | ActiveDrag::Dragging { source, .. }) => {
                !source.is_current(snap)
            }
            _ => false,
        };
        if stale {
            self.cancel_drag();
        }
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

        // The last frame still shows a peeked tab (drag just ended): its panes aren't real.
        if layout.peeked && !self.is_dragging() && matches!(event.kind, MouseEventKind::Down(_)) {
            return MouseOutcome::None;
        }
        // Moves within a button or row aren't worth a frame, but a click may change what is there.
        if matches!(event.kind, MouseEventKind::Down(_) | MouseEventKind::Up(_))
            && !self.is_dragging()
            && self.sent_position != Some((col, row))
        {
            self.pointer.position = Some((col, row));
            self.pointer_dirty = true;
        }
        if router.mode().is_overlay() {
            if matches!(event.kind, MouseEventKind::Moved) {
                // For when the overlay closes; nothing shows it until then.
                self.pointer.position = Some((col, row));
            }
            let track = if router.mode().has_scroll_list() {
                let dragging_sb = matches!(self.drag, Some(ActiveDrag::ListScrollbar { .. }));
                layout
                    .list_scrollbar
                    .as_ref()
                    .map(|s| s.track)
                    .filter(|r| dragging_sb || rect_contains(*r, col, row))
            } else {
                None
            };
            self.set_scrollbar_hover(track);
        } else if matches!(
            event.kind,
            MouseEventKind::Moved | MouseEventKind::Down(_) | MouseEventKind::Up(_)
        ) {
            if matches!(event.kind, MouseEventKind::Moved) {
                self.set_hover(hover_target(layout, snap, col, row));
                self.set_position(col, row, layout);
            }
            let track = layout
                .pane_at(col, row)
                .and_then(|pane| pane.scrollbar_rect)
                .filter(|r| rect_contains(*r, col, row));
            self.set_scrollbar_hover(track);
        }

        // Modal overlay capture: emit a synthetic release if a PaneMouse drag was active so the
        // server never gets stuck with a pressed button, then suppress all pane forwarding.
        if router.mode().is_overlay() {
            let mut actions = Vec::new();
            let keep_list_sb = router.mode().has_scroll_list()
                && matches!(self.drag, Some(ActiveDrag::ListScrollbar { .. }));
            if !keep_list_sb {
                if let Some(ActiveDrag::PaneMouse {
                    block_id,
                    button,
                    last_cell: (x, y),
                }) = self.drag.take()
                {
                    actions.push(InputAction::Host(HostCommand::MouseEvent {
                        block_id,
                        event_type: "mouse",
                        payload: mouse_wire_payload(
                            "release",
                            Some(button),
                            x,
                            y,
                            KeyModifiers::NONE,
                        ),
                        claim_focus: false,
                    }));
                } else if self.drag.take().is_some() {
                    self.set_pointer(PointerUi::default());
                }
            }
            if let Some((id, accept, cancel)) = &layout.dialog_buttons
                && crate::ui::layout::DialogId::from_mode(router.mode()).as_ref() == Some(id)
            {
                if event.kind == MouseEventKind::Down(MouseButton::Left) {
                    let code = if rect_contains(*accept, col, row) {
                        Some(KeyCode::Enter)
                    } else if rect_contains(*cancel, col, row) {
                        Some(KeyCode::Esc)
                    } else {
                        None
                    };
                    if let Some(code) = code {
                        actions.push(router.handle_key(
                            KeyEvent::new(code, KeyModifiers::NONE),
                            false,
                            snap,
                        ));
                    }
                }
            } else if router.mode().has_scroll_list() {
                let hit = layout
                    .palette_rows
                    .iter()
                    .find(|r| rect_contains(r.rect, col, row))
                    .map(|r| r.key.clone());
                match event.kind {
                    MouseEventKind::Drag(MouseButton::Left) => {
                        if let Some(ActiveDrag::ListScrollbar {
                            track,
                            total_rows,
                            visible_rows,
                            grab,
                        }) = self.drag
                        {
                            let top =
                                list_scrollbar_top_at(total_rows, visible_rows, track, row, grab);
                            let max_scroll = total_rows.saturating_sub(visible_rows);
                            if router.set_list_scroll(top, max_scroll) {
                                actions.push(InputAction::ModeChanged);
                            }
                        }
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        if matches!(self.drag, Some(ActiveDrag::ListScrollbar { .. })) {
                            self.drag = None;
                            let track = layout
                                .list_scrollbar
                                .as_ref()
                                .map(|s| s.track)
                                .filter(|r| rect_contains(*r, col, row));
                            self.set_scrollbar_hover(track);
                        }
                    }
                    MouseEventKind::ScrollUp => {
                        if let Some(sb) = &layout.list_scrollbar
                            && router.scroll_list(
                                -WHEEL_SCROLL_LINES,
                                sb.total_rows.saturating_sub(sb.visible_rows),
                            )
                        {
                            actions.push(InputAction::ModeChanged);
                        }
                    }
                    MouseEventKind::ScrollDown => {
                        if let Some(sb) = &layout.list_scrollbar
                            && router.scroll_list(
                                WHEEL_SCROLL_LINES,
                                sb.total_rows.saturating_sub(sb.visible_rows),
                            )
                        {
                            actions.push(InputAction::ModeChanged);
                        }
                    }
                    MouseEventKind::Moved => {
                        if !matches!(self.drag, Some(ActiveDrag::ListScrollbar { .. }))
                            && let Some(key) = hit
                            && router.hover_palette_key(&key)
                        {
                            actions.push(InputAction::ModeChanged);
                        }
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if let Some(sb) = &layout.list_scrollbar
                            && rect_contains(sb.track, col, row)
                        {
                            let thumb = list_scrollbar_thumb(
                                sb.total_rows,
                                layout.overlay_scroll,
                                sb.visible_rows,
                                sb.track,
                            );
                            let grab = match thumb {
                                Some((top, len)) if (top..top + len).contains(&row) => row - top,
                                Some((_, len)) => len / 2,
                                None => 0,
                            };
                            let top = list_scrollbar_top_at(
                                sb.total_rows,
                                sb.visible_rows,
                                sb.track,
                                row,
                                grab,
                            );
                            self.drag = Some(ActiveDrag::ListScrollbar {
                                track: sb.track,
                                total_rows: sb.total_rows,
                                visible_rows: sb.visible_rows,
                                grab,
                            });
                            if router
                                .set_list_scroll(top, sb.total_rows.saturating_sub(sb.visible_rows))
                            {
                                actions.push(InputAction::ModeChanged);
                            }
                        } else if let UiMode::Settings(_) = router.mode() {
                            let at = |r: &Rect| rect_contains(*r, col, row);
                            if let Some(slot) = layout.settings_rows.iter().find(|s| at(&s.rect)) {
                                let control = slot.controls.iter().find(|(_, r)| at(r));
                                let part = control.map_or(Part::Label, |(part, _)| *part);
                                router.click_setting(slot.setting, part);
                                actions.push(InputAction::ModeChanged);
                            } else if !layout.settings_rect.is_some_and(|r| at(&r)) {
                                router.close_overlay();
                                actions.push(InputAction::ModeChanged);
                            }
                        } else {
                            match hit {
                                Some(key) => actions.push(router.execute_palette_key(&key, snap)),
                                None => {
                                    router.close_overlay();
                                    actions.push(InputAction::ModeChanged);
                                }
                            }
                        }
                    }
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
            MouseEventKind::Moved => self.handle_motion(event.modifiers, col, row, layout, snap),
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
        // Any other button during a tab/session/pane drag cancels it.
        if self.is_dragging() {
            self.cancel_drag();
            return MouseOutcome::None;
        }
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
            if layout
                .palette_btns
                .iter()
                .any(|r| rect_contains(*r, col, row))
            {
                return MouseOutcome::Actions(vec![router.run_command(
                    Command::PaletteCommands,
                    &Target::Focused,
                    snap,
                )]);
            }

            if layout
                .settings_btn
                .is_some_and(|r| rect_contains(r, col, row))
            {
                let mut actions = router.copy_exit_actions();
                actions.push(router.open_settings());
                return MouseOutcome::Actions(actions);
            }
            if layout
                .attention_btn
                .is_some_and(|r| rect_contains(r, col, row))
            {
                return MouseOutcome::Actions(vec![router.run_command(
                    Command::PaneNextAttention,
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
                self.drag = Some(ActiveDrag::Pending {
                    source: DragSource::Session {
                        host_id: hit.host_id.clone(),
                        session_id: hit.session_id.clone(),
                    },
                    origin: (col, row),
                });
                return MouseOutcome::None;
            }

            // 2c. Agents list: heading, rows, and `+N more`.
            if layout
                .agents_header
                .is_some_and(|r| rect_contains(r, col, row))
            {
                return MouseOutcome::Actions(vec![InputAction::ToggleAgents]);
            }
            if let Some(a) = layout
                .sidebar_agents
                .iter()
                .find(|a| rect_contains(a.rect, col, row))
            {
                return MouseOutcome::Actions(vec![InputAction::JumpToHost {
                    host_id: a.host_id.clone(),
                    session_id: a.session_id.clone(),
                    window_id: a.window_id.clone(),
                    block_id: a.block_id.clone(),
                }]);
            }
            if layout
                .sidebar_more
                .iter()
                .any(|r| rect_contains(*r, col, row))
            {
                return MouseOutcome::Actions(vec![router.run_command(
                    Command::PaletteGoto,
                    &Target::Focused,
                    snap,
                )]);
            }

            // 3. Top tab bar `+` button or tab pill click.
            if layout
                .new_tab_btn
                .is_some_and(|r| rect_contains(r, col, row))
            {
                return MouseOutcome::Actions(vec![InputAction::Host(HostCommand::NewWindow)]);
            }
            if let Some(tab) = layout
                .tabs
                .iter()
                .find(|t| t.close_btn.is_some_and(|r| rect_contains(r, col, row)))
            {
                return MouseOutcome::Actions(vec![router.run_command(
                    Command::TabClose,
                    &window_target(snap, &tab.window_id),
                    snap,
                )]);
            }
            if let Some(tab) = layout.tabs.iter().find(|t| rect_contains(t.rect, col, row)) {
                let Some(source) = DragSource::tab(snap, &tab.window_id) else {
                    return MouseOutcome::Actions(vec![InputAction::Host(
                        HostCommand::SelectWindow(tab.window_id.clone()),
                    )]);
                };
                self.drag = Some(ActiveDrag::Pending {
                    source,
                    origin: (col, row),
                });
                return MouseOutcome::None;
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
                let key = format!("divider:{}:{}", div.before_block_id, div.after_block_id);
                if self.is_double_click(&key) {
                    return MouseOutcome::Actions(vec![InputAction::Host(
                        HostCommand::ResizePane {
                            direction: div.direction,
                            before_block_id: div.before_block_id.clone(),
                            after_block_id: div.after_block_id.clone(),
                            ratio: 0.5,
                        },
                    )]);
                }
                self.drag = Some(ActiveDrag::Divider(div.clone()));
                return MouseOutcome::None;
            }
        }

        // Middle-click a tab pill closes it (browser convention).
        if button == MouseButton::Middle
            && let Some(tab) = layout.tabs.iter().find(|t| rect_contains(t.rect, col, row))
        {
            return MouseOutcome::Actions(vec![router.run_command(
                Command::TabClose,
                &window_target(snap, &tab.window_id),
                snap,
            )]);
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
                    .or_else(|| {
                        snap.sessions
                            .iter()
                            .find(|s| s.session_id == hit.session_id)
                    })
                    .map(|s| s.label.clone())
                    .unwrap_or_else(|| hit.session_id.clone());
                let target = Target::Session {
                    host_id: hit.host_id.clone(),
                    session_id: hit.session_id.clone(),
                    label,
                };
                let items = menu_items(
                    &[
                        Command::TabNew,
                        Command::SessionRename,
                        Command::SessionDestroy,
                    ],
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
            if let Some(&(hb, _)) = pane
                .buttons
                .iter()
                .find(|(_, r)| rect_contains(*r, col, row))
            {
                let target = block_target(snap, &pane.block_id);
                return MouseOutcome::Actions(vec![router.run_command(
                    header_button_command(hb),
                    &target,
                    snap,
                )]);
            }
            // Only tiled panes drag; floating (or zoomed-floating) panes just focus.
            let floating_lid = snap
                .panes
                .get(&pane.block_id)
                .and_then(|p| p.floating_layer_id.clone());
            let tiled = layout.floating_layer_at(col, row).is_none()
                && floating_lid.is_none()
                && snap.floating_zoomed_block_id.as_deref() != Some(pane.block_id.as_str());
            if pane.title_rect.is_some_and(|r| rect_contains(r, col, row))
                && tiled
                && let Some(source) = DragSource::pane(snap, &pane.block_id)
            {
                self.drag = Some(ActiveDrag::Pending {
                    source,
                    origin: (col, row),
                });
                return MouseOutcome::None;
            }
            if pane.title_rect.is_some_and(|r| rect_contains(r, col, row)) {
                let double = self.is_double_click(&format!("title:{}", pane.block_id));
                let mut acts = Vec::new();
                if let Some(layer_id) = floating_lid {
                    acts.push(InputAction::Host(HostCommand::RaiseLayer { layer_id }));
                }
                acts.push(InputAction::Host(HostCommand::FocusBlock {
                    block_id: pane.block_id.clone(),
                    take_ownership: true,
                }));
                if double {
                    acts.push(InputAction::Host(HostCommand::ToggleZoom {
                        block_id: Some(pane.block_id.clone()),
                    }));
                }
                return MouseOutcome::Actions(acts);
            }
        }

        // Scrollbar lane: click jumps (thumb centred on the pointer), dragging the thumb scrolls.
        if button == MouseButton::Left
            && let Some(track) = pane.scrollbar_rect.filter(|r| rect_contains(*r, col, row))
        {
            let Some(fr) = snap.frames.get(&pane.block_id) else {
                return MouseOutcome::None;
            };
            let Some((top, len)) =
                scrollbar_thumb(fr.scrollback_total, fr.scrollback_offset, fr.rows, track)
            else {
                return MouseOutcome::None;
            };
            let grab = if (top..top + len).contains(&row) {
                row - top
            } else {
                len / 2
            };
            let target = scrollbar_offset_at(fr.scrollback_total, fr.rows, track, row, grab);
            self.drag = Some(ActiveDrag::Scrollbar {
                block_id: pane.block_id.clone(),
                track,
                grab,
                target,
            });
            return MouseOutcome::Actions(scroll_by(&pane.block_id, fr.scrollback_offset, target));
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
        if let Some(ActiveDrag::Pending { source, origin }) = &self.drag {
            let moved = col.abs_diff(origin.0).max(row.abs_diff(origin.1));
            if moved < DRAG_THRESHOLD {
                return MouseOutcome::None;
            }
            self.drag = Some(ActiveDrag::Dragging {
                source: source.clone(),
                dwell: None,
                peek: None,
            });
        }
        if let Some(ActiveDrag::Dragging {
            source,
            dwell,
            peek,
        }) = &mut self.drag
        {
            let target = drag::resolve(source, layout, snap, col, row, peek.as_deref());
            match target.as_ref().and_then(|t| t.dwell_window.clone()) {
                Some(w) if dwell.as_ref().is_none_or(|(d, _)| *d != w) => {
                    *dwell = Some((w, Instant::now()));
                }
                Some(_) => {}
                None => *dwell = None,
            }
            // Back over the own tab: stop peeking.
            let own_tab = layout.tabs.iter().any(|t| {
                rect_contains(t.rect, col, row)
                    && snap
                        .windows
                        .iter()
                        .any(|w| w.active && w.window_id == t.window_id)
            });
            if own_tab {
                *peek = None;
            }
            let pointer = PointerUi {
                drop: target.map(|t| t.preview),
                peek_window: peek.clone(),
                ..Default::default()
            };
            self.set_pointer(pointer);
            return MouseOutcome::None;
        }
        match &mut self.drag {
            Some(
                ActiveDrag::Pending { .. }
                | ActiveDrag::Dragging { .. }
                | ActiveDrag::ListScrollbar { .. },
            ) => MouseOutcome::None,
            Some(ActiveDrag::Scrollbar {
                block_id,
                track,
                grab,
                target,
            }) => {
                let Some(fr) = snap.frames.get(block_id.as_str()) else {
                    return MouseOutcome::None;
                };
                let desired = scrollbar_offset_at(fr.scrollback_total, fr.rows, *track, row, *grab);
                let acts = scroll_by(block_id, *target, desired);
                *target = desired;
                MouseOutcome::Actions(acts)
            }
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
            Some(ActiveDrag::Pending { source, .. }) => MouseOutcome::Actions(self.click(source)),
            Some(ActiveDrag::Dragging { source, peek, .. }) => {
                self.set_pointer(PointerUi::default());
                // Revalidate against the current layout and snapshot; a vanished source or
                // target resolves to nothing.
                let action = drag::resolve(&source, layout, snap, col, row, peek.as_deref())
                    .and_then(|t| t.action);
                MouseOutcome::Actions(action.into_iter().collect())
            }
            Some(ActiveDrag::Sidebar)
            | Some(ActiveDrag::Scrollbar { .. })
            | Some(ActiveDrag::ListScrollbar { .. })
            | Some(ActiveDrag::Divider(_))
            | Some(ActiveDrag::FloatingMove { .. })
            | Some(ActiveDrag::FloatingResize { .. }) => MouseOutcome::None,
            Some(ActiveDrag::PaneMouse {
                block_id,
                button: pressed_btn,
                last_cell: (fallback_x, fallback_y),
            }) => {
                let (x, y) = match (layout.pane_for_block(&block_id), snap.frames.get(&block_id)) {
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
/// The pane menu (right-click and the header's menu button).
fn pane_menu_items(
    layout: &ComputedLayout,
    snap: &HostSnapshot,
    block_id: &str,
) -> Vec<ContextMenuItem> {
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

/// Scroll `block_id` from offset `from` to `to` (lines above the live bottom).
fn scroll_by(block_id: &str, from: u64, to: u64) -> Vec<InputAction> {
    let delta = from as i64 - to as i64;
    if delta == 0 {
        return Vec::new();
    }
    vec![InputAction::Host(HostCommand::ScrollBlock {
        block_id: block_id.to_owned(),
        action: ScrollAction::Delta(delta as isize),
    })]
}

/// Window target with its current label, for tab buttons.
fn window_target(snap: &HostSnapshot, window_id: &str) -> Target {
    Target::Window {
        window_id: window_id.to_owned(),
        label: snap
            .windows
            .iter()
            .find(|w| w.window_id == window_id)
            .map_or_else(|| "tab".to_owned(), |w| w.label.clone()),
    }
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

fn header_button_command(b: HeaderButton) -> Command {
    match b {
        HeaderButton::SplitRight => Command::PaneSplitRight,
        HeaderButton::SplitDown => Command::PaneSplitDown,
        HeaderButton::Zoom => Command::PaneToggleZoom,
        HeaderButton::Close => Command::PaneClose,
    }
}

/// The button or row under the pointer and its status-bar hint.
pub(crate) fn hover_target(
    layout: &ComputedLayout,
    snap: &HostSnapshot,
    col: u16,
    row: u16,
) -> Option<(Rect, String)> {
    let hit = |r: &Rect| rect_contains(*r, col, row);
    if let Some(r) = layout.palette_btns.iter().find(|r| hit(r)) {
        return Some((
            *r,
            command_hint(Command::PaletteCommands, &Target::Focused, snap),
        ));
    }
    if let Some((r, _)) = layout.new_session_btns.iter().find(|(r, _)| hit(r)) {
        return Some((
            *r,
            command_hint(Command::SessionNew, &Target::Focused, snap),
        ));
    }
    if let Some(h) = layout.sidebar_hosts.iter().find(|h| hit(&h.rect)) {
        let group = snap.host_groups.iter().find(|g| g.host_id == h.host_id)?;
        let verb = if group.collapsed {
            "Expand"
        } else {
            "Collapse"
        };
        return Some((h.rect, format!("{verb} {}", group.label)));
    }
    if let Some(row) = layout.sidebar_rows.iter().find(|r| hit(&r.rect)) {
        return Some((row.rect, session_hint(snap, &row.host_id, &row.session_id)?));
    }
    if let Some(a) = layout.sidebar_agents.iter().find(|a| hit(&a.rect)) {
        return Some((a.rect, a.description.clone()));
    }
    let focused = |cmd| command_hint(cmd, &Target::Focused, snap);
    if let Some(r) = layout.agents_header.filter(|r| hit(r)) {
        return Some((r, focused(Command::ViewToggleAgents)));
    }
    if let Some(r) = layout.sidebar_more.iter().find(|r| hit(r)) {
        return Some((*r, focused(Command::PaletteGoto)));
    }
    if let Some(r) = layout.settings_btn.filter(|r| hit(r)) {
        return Some((r, focused(Command::ViewSettings)));
    }
    if let Some(r) = layout.attention_btn.filter(|r| hit(r)) {
        return Some((r, focused(Command::PaneNextAttention)));
    }
    if let Some(r) = layout.new_tab_btn.filter(|r| hit(r)) {
        return Some((r, command_hint(Command::TabNew, &Target::Focused, snap)));
    }
    if let Some(t) = layout
        .tabs
        .iter()
        .find(|t| t.close_btn.is_some_and(|r| hit(&r)))
    {
        let target = window_target(snap, &t.window_id);
        let Target::Window { label, .. } = &target else {
            unreachable!()
        };
        let hint = format!(
            "{} · {label}",
            command_hint(Command::TabClose, &target, snap)
        );
        return Some((t.close_btn?, hint));
    }
    if let Some(tab) = layout.tabs.iter().find(|t| hit(&t.rect)) {
        let w = snap.windows.iter().find(|w| w.window_id == tab.window_id)?;
        return Some((tab.rect, with_state(&w.label, w.state)));
    }
    let pane = layout.pane_at(col, row)?;
    // Hovering is what makes the hidden ones appear.
    let mut buttons = pane.buttons.iter().chain(&pane.hidden_buttons);
    let Some(&(b, r)) = buttons.find(|(_, r)| hit(r)) else {
        let title = pane.title_rect.filter(|r| hit(r))?;
        let target = block_target(snap, &pane.block_id);
        let zoom = Command::PaneToggleZoom.menu_title(&target, snap);
        // As in `handle_press`: panes of floating layers don't drag.
        let floating = layout.floating_layer_at(col, row).is_some()
            || snap.floating_zoomed_block_id.as_deref() == Some(pane.block_id.as_str());
        let click = if floating {
            "Click: focus"
        } else {
            "Drag: move"
        };
        return Some((title, format!("{click} · Double-click: {zoom}")));
    };
    let target = block_target(snap, &pane.block_id);
    Some((r, command_hint(header_button_command(b), &target, snap)))
}

/// Untruncated session name, and its state if it has one.
fn session_hint(snap: &HostSnapshot, host_id: &str, session_id: &str) -> Option<String> {
    let sessions = snap
        .host_groups
        .iter()
        .find(|g| g.host_id == host_id)
        .map_or(&snap.sessions, |g| &g.sessions);
    let s = sessions.iter().find(|s| s.session_id == session_id)?;
    Some(with_state(&s.label, s.state))
}

fn with_state(label: &str, state: ProgramState) -> String {
    match state.short_word() {
        "" => label.to_owned(),
        state => format!("{label} · {state}"),
    }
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
    use rexrs::api::Side;
    use std::sync::Arc;

    fn header_layout() -> (ComputedLayout, HostSnapshot) {
        let chrome = crate::ui::layout::ChromeLayoutConfig {
            sidebar_visible: false,
            sidebar_width: 20,
            sidebar_auto_collapse_cols: 0,
            pane_headers: crate::ui::layout::PaneHeaderMode::Always,
            pane_scrollbars: false,
            agents_collapsed: false,
        };
        let layout = crate::ui::layout::compute_layout(
            Rect::new(0, 0, 60, 20),
            chrome,
            None,
            None,
            Some("b1"),
        );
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
        snap.sessions = vec![crate::rex::state::SessionItem {
            session_id: "s1".into(),
            label: "s1".into(),
            active: true,
            state: crate::rex::activity::ProgramState::Idle,
            attention_state: None,
            blocked_kind: None,
            progress: None,
            unseen_bell: false,
            attention_count: 0,
        }];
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

        mouse.handle_mouse(
            left(MouseEventKind::Moved, r.x, r.y),
            &layout,
            &snap,
            &mut router,
        );
        let pointer = mouse.take_pointer().expect("hover changed");
        assert_eq!(pointer.position, Some((r.x, r.y)));
        let (_, hint) = hover_target(&layout, &snap, r.x, r.y).unwrap();
        assert_eq!(hint, "Split Pane Right");
        assert!(
            mouse.take_pointer().is_none(),
            "unchanged hover is not resent"
        );

        match mouse.handle_mouse(
            left(MouseEventKind::Down(MouseButton::Left), r.x, r.y),
            &layout,
            &snap,
            &mut router,
        ) {
            MouseOutcome::Actions(a) => assert!(matches!(
                &a[0],
                InputAction::Host(HostCommand::Split { anchor_block_id: Some(b), .. }) if b == "b1"
            )),
            other => panic!("{other:?}"),
        }

        // Title: click (press + release) focuses; a second click within the window zooms.
        let t = pane.title_rect.unwrap();
        let at = (t.x + 1, t.y);
        let MouseOutcome::Actions(first) = drag_to(&mut mouse, &mut router, &layout, &snap, at, at)
        else {
            panic!("title click");
        };
        assert_eq!(first.len(), 1, "single click only focuses");
        let MouseOutcome::Actions(second) =
            drag_to(&mut mouse, &mut router, &layout, &snap, at, at)
        else {
            panic!("title double click");
        };
        assert!(
            second
                .iter()
                .any(|a| matches!(a, InputAction::Host(HostCommand::ToggleZoom { .. })))
        );
    }

    #[test]
    fn settings_wheel_and_scrollbar_move_the_view_and_clicks_change_values() {
        use crate::{
            input::settings::{SettingsContext, SettingsRequest},
            settings::Setting,
        };
        use ratatui::{Terminal, backend::TestBackend};

        let snap = HostSnapshot::initial("unix:///tmp/r".into());
        let mut router = InputRouter::new("never".into(), true);
        router.set_settings(SettingsContext::default());
        router.open_settings();
        let mut mouse = MouseController::default();
        let draw = |router: &mut InputRouter| {
            let mut term = Terminal::new(TestBackend::new(80, 16)).unwrap();
            let mut layout = ComputedLayout::default();
            term.draw(|f| {
                let mode = router.mode().clone();
                crate::ui::overlays::draw_overlay(
                    f,
                    f.area(),
                    &mode,
                    &snap,
                    None,
                    true,
                    &mut layout,
                );
            })
            .unwrap();
            router.sync_overlay_scroll(layout.overlay_scroll);
            layout
        };
        let view = |router: &mut InputRouter| {
            let d = router.settings_dialog().unwrap();
            (d.scroll, d.selected)
        };
        let layout = draw(&mut router);
        let row = layout.settings_rows[0].rect;
        let bar = layout.list_scrollbar.clone().expect("16 rows are too few");
        let max = bar.total_rows - bar.visible_rows;

        // The wheel moves the view by a few rows and stops at both ends; the selection stays.
        let mut wheel = |router: &mut InputRouter, kind| {
            let layout = draw(router);
            mouse.handle_mouse(left(kind, row.x + 5, row.y), &layout, &snap, router);
            draw(router);
        };
        wheel(&mut router, MouseEventKind::ScrollDown);
        let step = WHEEL_SCROLL_LINES as usize;
        assert_eq!(view(&mut router), (step, Setting::Theme));
        for _ in 0..20 {
            wheel(&mut router, MouseEventKind::ScrollDown);
        }
        assert_eq!(view(&mut router), (max, Setting::Theme));
        for _ in 0..20 {
            wheel(&mut router, MouseEventKind::ScrollUp);
        }
        assert_eq!(view(&mut router), (0, Setting::Theme));

        // Dragging the scrollbar to the end does the same.
        let (x, top, end) = (bar.track.x, bar.track.y, bar.track.bottom() - 1);
        for (kind, y) in [
            (MouseEventKind::Down(MouseButton::Left), top),
            (MouseEventKind::Drag(MouseButton::Left), end),
            (MouseEventKind::Up(MouseButton::Left), end),
        ] {
            let layout = draw(&mut router);
            mouse.handle_mouse(left(kind, x, y), &layout, &snap, &mut router);
        }
        assert_eq!(view(&mut router), (max, Setting::Theme));

        // A switch flips and is selected, and the view stays put.
        let layout = draw(&mut router);
        let slot = layout
            .settings_rows
            .iter()
            .find(|s| s.setting == Setting::Autostart)
            .unwrap();
        let control = slot.controls[0].1;
        let down = MouseEventKind::Down(MouseButton::Left);
        mouse.handle_mouse(
            left(down, control.x, control.y),
            &layout,
            &snap,
            &mut router,
        );
        assert_eq!(
            router.take_settings_request(),
            Some(SettingsRequest::Change(
                Setting::Autostart,
                Some(toml::Value::Boolean(false))
            ))
        );
        assert_eq!(view(&mut router), (max, Setting::Autostart));

        // Inside the dialog but beside a row: nothing. Outside: closes.
        let area = layout.settings_rect.unwrap();
        mouse.handle_mouse(left(down, area.x, area.y), &layout, &snap, &mut router);
        assert!(router.settings_dialog().is_some());
        mouse.handle_mouse(left(down, 0, 0), &layout, &snap, &mut router);
        assert!(router.settings_dialog().is_none());
    }

    #[test]
    fn entering_an_unfocused_header_hints_its_button_and_follows_layout_changes() {
        let (mut layout, mut snap) = header_layout();
        let r = layout.panes[0].buttons[0].1;
        layout.panes[0].hide_buttons();
        let mut router = InputRouter::new("never".into(), false);
        let mut mouse = MouseController::default();
        let mut moved = |mouse: &mut MouseController, col, row| {
            let ev = left(MouseEventKind::Moved, col, row);
            mouse.handle_mouse(ev, &layout, &snap, &mut router);
        };
        moved(&mut mouse, r.x, r.y);
        let pointer = mouse.take_pointer().expect("entered a pane");
        assert_eq!(pointer.position, Some((r.x, r.y)));
        assert_eq!(mouse.last_hover.as_ref().map(|(rect, _)| *rect), Some(r));
        moved(&mut mouse, 5, 5);
        mouse.take_pointer();
        moved(&mut mouse, 6, 6);
        assert!(mouse.take_pointer().is_none(), "same pane: no redraw");

        // After a drag, coming back to where it started counts as entering it.
        moved(&mut mouse, r.x, r.y);
        mouse.cancel_drag();
        assert_eq!(mouse.take_pointer().unwrap().position, None);
        moved(&mut mouse, r.x, r.y);
        assert_eq!(mouse.take_pointer().unwrap().position, Some((r.x, r.y)));
        moved(&mut mouse, 6, 6);
        mouse.take_pointer();

        // Another pane may be under the resting pointer now.
        snap.view_revision += 1;
        mouse.on_snapshot(&snap);
        let pointer = mouse.take_pointer().expect("view changed");
        assert_eq!(pointer.position, Some((6, 6)));
    }

    #[test]
    fn agents_list_and_attention_count_are_clickable() {
        let mut layout = ComputedLayout {
            agents_header: Some(Rect::new(0, 3, 20, 1)),
            attention_btn: Some(Rect::new(40, 9, 11, 1)),
            sidebar_more: vec![Rect::new(0, 5, 20, 1)],
            ..Default::default()
        };
        layout
            .sidebar_agents
            .push(crate::ui::layout::SidebarAgentSlot {
                host_id: "studio".into(),
                session_id: "s1".into(),
                window_id: "w1".into(),
                block_id: "b9".into(),
                description: "pi · work · running tests".into(),
                rect: Rect::new(0, 4, 20, 1),
            });
        let snap = HostSnapshot::initial("unix:///tmp/r".into());
        let mut mouse = MouseController::default();
        let mut click = |col, row| {
            // A fresh router each time: `+N more` opens an overlay that captures the mouse.
            let mut router = InputRouter::new("never".into(), true);
            let ev = left(MouseEventKind::Down(MouseButton::Left), col, row);
            match mouse.handle_mouse(ev, &layout, &snap, &mut router) {
                MouseOutcome::Actions(mut a) => a.remove(0),
                other => panic!("{other:?}"),
            }
        };
        assert!(matches!(click(5, 3), InputAction::ToggleAgents));
        assert!(matches!(
            click(5, 4),
            InputAction::JumpToHost { host_id, block_id, .. }
                if host_id == "studio" && block_id == "b9"
        ));
        assert!(matches!(click(5, 5), InputAction::HydrateAllForGoto));
        assert!(matches!(click(45, 9), InputAction::JumpNextAttention));

        let (_, hint) = hover_target(&layout, &snap, 5, 4).unwrap();
        assert_eq!(hint, "pi · work · running tests");
    }

    /// Two side-by-side panes b1 | b2 in tab w1, plus tab w2 (anchor w2-b), with headers.
    fn two_pane_layout() -> (ComputedLayout, HostSnapshot) {
        use rexrs::api::session::{Split, ViewLayoutNode};
        let leaf = |b: &str| {
            Some(Box::new(ViewLayoutNode {
                block_id: Some(b.into()),
                ..Default::default()
            }))
        };
        let root = ViewLayoutNode {
            split: Some(Split {
                split_id: None,
                direction: rexrs::api::Direction::Horizontal,
                ratio: 0.5,
                before: leaf("b1"),
                after: leaf("b2"),
            }),
            ..Default::default()
        };
        let chrome = crate::ui::layout::ChromeLayoutConfig {
            sidebar_visible: false,
            sidebar_width: 20,
            sidebar_auto_collapse_cols: 0,
            pane_headers: crate::ui::layout::PaneHeaderMode::Always,
            pane_scrollbars: false,
            agents_collapsed: false,
        };
        let mut layout = crate::ui::layout::compute_layout(
            Rect::new(0, 0, 81, 24),
            chrome,
            Some(&root),
            None,
            None,
        );
        layout.tabs = vec![
            crate::ui::layout::TabSlot {
                window_id: "w1".into(),
                rect: Rect::new(0, 0, 6, 1),
                close_btn: None,
            },
            crate::ui::layout::TabSlot {
                window_id: "w2".into(),
                rect: Rect::new(7, 0, 6, 1),
                close_btn: None,
            },
        ];
        let (_, mut snap) = header_layout();
        let tab = |id: &str, active| crate::rex::state::WindowTab {
            window_id: id.into(),
            label: id.into(),
            named: true,
            active,
            zoomed: false,
            pane_count: 2,
            state: crate::rex::activity::ProgramState::Idle,
            blocked_kind: None,
            progress: None,
            unseen_bell: false,
            anchor_block_id: Some(format!("{id}-b")),
        };
        snap.windows = vec![tab("w1", true), tab("w2", false)];
        (layout, snap)
    }

    fn drag_to(
        mouse: &mut MouseController,
        router: &mut InputRouter,
        layout: &ComputedLayout,
        snap: &HostSnapshot,
        from: (u16, u16),
        to: (u16, u16),
    ) -> MouseOutcome {
        let ev = |kind, (c, r): (u16, u16)| left(kind, c, r);
        mouse.handle_mouse(
            ev(MouseEventKind::Down(MouseButton::Left), from),
            layout,
            snap,
            router,
        );
        mouse.handle_mouse(
            ev(MouseEventKind::Drag(MouseButton::Left), to),
            layout,
            snap,
            router,
        );
        mouse.handle_mouse(
            ev(MouseEventKind::Up(MouseButton::Left), to),
            layout,
            snap,
            router,
        )
    }

    #[test]
    fn tab_click_selects_on_release_and_drag_reorders() {
        let (layout, snap) = two_pane_layout();
        let mut router = InputRouter::new("never".into(), false);
        let mut mouse = MouseController::default();
        match drag_to(&mut mouse, &mut router, &layout, &snap, (8, 0), (8, 0)) {
            MouseOutcome::Actions(a) => {
                assert!(
                    matches!(&a[0], InputAction::Host(HostCommand::SelectWindow(w)) if w == "w2")
                )
            }
            other => panic!("{other:?}"),
        }
        // Drag w2 left of w1.
        match drag_to(&mut mouse, &mut router, &layout, &snap, (9, 0), (1, 0)) {
            MouseOutcome::Actions(a) => assert!(matches!(
                &a[0],
                InputAction::Host(HostCommand::MoveWindow { window_id, before_window_id: Some(b) })
                    if window_id == "w2" && b == "w1"
            )),
            other => panic!("{other:?}"),
        }
        assert_eq!(
            mouse.take_pointer(),
            Some(PointerUi::default()),
            "preview cleared on drop"
        );
    }

    #[test]
    fn tab_close_button_and_middle_click_close_tabs() {
        let (mut layout, snap) = two_pane_layout();
        layout.tabs[1].close_btn = Some(Rect::new(11, 0, 2, 1));
        let mut router = InputRouter::new("never".into(), false);
        let mut mouse = MouseController::default();
        let closes = |out: MouseOutcome| {
            matches!(out, MouseOutcome::Actions(ref a)
                if matches!(a.as_slice(), [InputAction::Host(HostCommand::CloseWindow { window_id: Some(w) })] if w == "w2"))
        };
        mouse.handle_mouse(
            left(MouseEventKind::Moved, 11, 0),
            &layout,
            &snap,
            &mut router,
        );
        let p = mouse.take_pointer().unwrap();
        let (x, y) = p.position.unwrap();
        let (_, hint) = hover_target(&layout, &snap, x, y).unwrap();
        assert_eq!(hint, "Close Tab · w2");
        assert!(closes(mouse.handle_mouse(
            left(MouseEventKind::Down(MouseButton::Left), 11, 0),
            &layout,
            &snap,
            &mut router
        )));
        assert!(
            !mouse.is_dragging(),
            "the close tile never starts a tab drag"
        );
        assert!(closes(mouse.handle_mouse(
            left(MouseEventKind::Down(MouseButton::Middle), 8, 0),
            &layout,
            &snap,
            &mut router
        )));
    }

    #[test]
    fn pane_drag_inserts_swaps_cancels_and_peeks() {
        let (layout, snap) = two_pane_layout();
        let mut router = InputRouter::new("never".into(), false);
        let mut mouse = MouseController::default();
        let title = layout.panes[0].title_rect.unwrap();
        let b2 = layout.panes[1].outer_rect;
        let from = (title.x + 1, title.y);

        // Right edge of b2 -> insert right of b2.
        match drag_to(
            &mut mouse,
            &mut router,
            &layout,
            &snap,
            from,
            (b2.x + b2.width - 1, b2.y + b2.height / 2),
        ) {
            MouseOutcome::Actions(a) => assert!(matches!(
                &a[0],
                InputAction::Host(HostCommand::MoveBlock { block_id, anchor_block_id, side: Side::After, .. })
                    if block_id == "b1" && anchor_block_id == "b2"
            )),
            other => panic!("{other:?}"),
        }
        // Centre of b2 -> swap.
        match drag_to(
            &mut mouse,
            &mut router,
            &layout,
            &snap,
            from,
            (b2.x + b2.width / 2, b2.y + b2.height / 2),
        ) {
            MouseOutcome::Actions(a) => assert!(matches!(
                &a[0],
                InputAction::Host(HostCommand::SwapBlocks { block_id, other_block_id }) if block_id == "b1" && other_block_id == "b2"
            )),
            other => panic!("{other:?}"),
        }
        // Right-click mid-drag cancels.
        let ev = |kind, c, r| left(kind, c, r);
        mouse.handle_mouse(
            ev(MouseEventKind::Down(MouseButton::Left), from.0, from.1),
            &layout,
            &snap,
            &mut router,
        );
        mouse.handle_mouse(
            ev(MouseEventKind::Drag(MouseButton::Left), b2.x + 2, b2.y + 2),
            &layout,
            &snap,
            &mut router,
        );
        assert!(mouse.take_pointer().is_some_and(|p| p.drop.is_some()));
        mouse.handle_mouse(
            ev(MouseEventKind::Down(MouseButton::Right), b2.x + 2, b2.y + 2),
            &layout,
            &snap,
            &mut router,
        );
        assert!(!mouse.is_dragging());
        assert_eq!(mouse.take_pointer(), Some(PointerUi::default()));

        // Dwelling on tab w2 peeks at it after the delay, client-locally.
        mouse.handle_mouse(
            ev(MouseEventKind::Down(MouseButton::Left), from.0, from.1),
            &layout,
            &snap,
            &mut router,
        );
        mouse.handle_mouse(
            ev(MouseEventKind::Drag(MouseButton::Left), 9, 0),
            &layout,
            &snap,
            &mut router,
        );
        let deadline = mouse.deadline().expect("dwell started");
        mouse.tick(deadline);
        assert_eq!(
            mouse.take_pointer().and_then(|p| p.peek_window),
            Some("w2".into())
        );
        assert!(mouse.deadline().is_none());
        // Releasing on the pill moves the pane beside the tab's anchor.
        match mouse.handle_mouse(
            ev(MouseEventKind::Up(MouseButton::Left), 9, 0),
            &layout,
            &snap,
            &mut router,
        ) {
            MouseOutcome::Actions(a) => assert!(matches!(
                &a[0],
                InputAction::Host(HostCommand::MoveBlock { anchor_block_id, .. }) if anchor_block_id == "w2-b"
            )),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn drags_cancel_when_source_vanishes_and_floating_or_peeked_panes_do_not_drag() {
        let (layout, snap) = two_pane_layout();
        let mut router = InputRouter::new("never".into(), false);
        let mut mouse = MouseController::default();
        let title = layout.panes[0].title_rect.unwrap();
        let press = left(
            MouseEventKind::Down(MouseButton::Left),
            title.x + 1,
            title.y,
        );
        mouse.handle_mouse(press, &layout, &snap, &mut router);
        mouse.handle_mouse(
            left(MouseEventKind::Drag(MouseButton::Left), 60, 10),
            &layout,
            &snap,
            &mut router,
        );
        assert!(mouse.is_dragging());
        // The source pane closes: the next snapshot cancels the drag and clears the preview.
        let mut gone = snap.clone();
        gone.target = None;
        mouse.on_snapshot(&gone);
        assert!(!mouse.is_dragging());
        assert_eq!(mouse.take_pointer(), Some(PointerUi::default()));

        // A zoomed floating pane focuses on title press instead of starting a drag.
        let mut floating = snap.clone();
        floating.floating_zoomed_block_id = Some("b1".into());
        assert!(matches!(
            mouse.handle_mouse(press, &layout, &floating, &mut router),
            MouseOutcome::Actions(_)
        ));
        assert!(!mouse.is_dragging());

        // A press on a frame still showing a peeked tab is ignored.
        let peeked = ComputedLayout {
            peeked: true,
            ..layout.clone()
        };
        assert!(matches!(
            mouse.handle_mouse(press, &peeked, &snap, &mut router),
            MouseOutcome::None
        ));
        assert!(!mouse.is_dragging());
    }

    #[test]
    fn scrollbar_click_jumps_and_drag_scrolls() {
        let chrome = crate::ui::layout::ChromeLayoutConfig {
            sidebar_visible: false,
            sidebar_width: 20,
            sidebar_auto_collapse_cols: 0,
            pane_headers: crate::ui::layout::PaneHeaderMode::Always,
            pane_scrollbars: true,
            agents_collapsed: false,
        };
        let layout = crate::ui::layout::compute_layout(
            Rect::new(0, 0, 60, 24),
            chrome,
            None,
            None,
            Some("b1"),
        );
        let (_, mut snap) = header_layout();
        let mut fr = (*test_frame(false, false, false)).clone();
        (fr.rows, fr.scrollback_total, fr.scrollback_offset) = (20, 80, 0);
        snap.frames.insert("b1".into(), Arc::new(fr));
        let track = layout.panes[0].scrollbar_rect.expect("lane reserved");
        let mut router = InputRouter::new("never".into(), false);
        let mut mouse = MouseController::default();
        let delta = |out: MouseOutcome| match out {
            MouseOutcome::Actions(a) => match a.as_slice() {
                [
                    InputAction::Host(HostCommand::ScrollBlock {
                        action: ScrollAction::Delta(d),
                        ..
                    }),
                ] => *d,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        };
        mouse.handle_mouse(
            left(MouseEventKind::Moved, track.x, track.y),
            &layout,
            &snap,
            &mut router,
        );
        assert_eq!(mouse.take_pointer().unwrap().hovered_scrollbar, Some(track));
        mouse.handle_mouse(
            left(MouseEventKind::Moved, track.x - 1, track.y),
            &layout,
            &snap,
            &mut router,
        );
        assert_eq!(mouse.take_pointer().unwrap().hovered_scrollbar, None);

        // Click at the top of the track: jump to the oldest history.
        let down = left(MouseEventKind::Down(MouseButton::Left), track.x, track.y);
        assert_eq!(
            delta(mouse.handle_mouse(down, &layout, &snap, &mut router)),
            -80
        );
        // Dragging to the bottom (frames haven't caught up yet) scrolls back by what was requested.
        let drag = left(
            MouseEventKind::Drag(MouseButton::Left),
            track.x,
            track.y + track.height - 1,
        );
        assert_eq!(
            delta(mouse.handle_mouse(drag, &layout, &snap, &mut router)),
            80
        );
        mouse.handle_mouse(
            left(MouseEventKind::Up(MouseButton::Left), track.x, 23),
            &layout,
            &snap,
            &mut router,
        );
        assert!(!mouse.is_dragging());
    }

    #[test]
    fn full_tabs_are_invalid_and_separator_double_click_resets() {
        let (layout, mut snap) = two_pane_layout();
        snap.block_limit = Some(2);
        let mut router = InputRouter::new("never".into(), false);
        let mut mouse = MouseController::default();
        let title = layout.panes[0].title_rect.unwrap();
        let out = drag_to(
            &mut mouse,
            &mut router,
            &layout,
            &snap,
            (title.x + 1, title.y),
            (9, 0),
        );
        assert!(
            matches!(out, MouseOutcome::Actions(ref a) if a.is_empty()),
            "{out:?}"
        );

        let div = layout.dividers[0].clone();
        let at = (div.line_pos, div.span_start + 3);
        let ev = |kind| left(kind, at.0, at.1);
        mouse.handle_mouse(
            ev(MouseEventKind::Down(MouseButton::Left)),
            &layout,
            &snap,
            &mut router,
        );
        mouse.handle_mouse(
            ev(MouseEventKind::Up(MouseButton::Left)),
            &layout,
            &snap,
            &mut router,
        );
        match mouse.handle_mouse(
            ev(MouseEventKind::Down(MouseButton::Left)),
            &layout,
            &snap,
            &mut router,
        ) {
            MouseOutcome::Actions(a) => assert!(matches!(
                &a[0],
                InputAction::Host(HostCommand::ResizePane { ratio, .. }) if (*ratio - 0.5).abs() < 1e-9
            )),
            other => panic!("{other:?}"),
        }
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
            placements: Vec::new(),
            images_loading: None,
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
            hidden_buttons: Vec::new(),
            scrollbar_rect: None,
        });

        let mut router = InputRouter::new("never".into(), false);
        let mut mouse = MouseController::default();

        // Route 1: mouse_tracking -> block.event wheel
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.frames
            .insert("b1".into(), test_frame(true, false, false));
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
        snap.frames
            .insert("b1".into(), test_frame(false, true, true));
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
        snap.frames
            .insert("b1".into(), test_frame(false, false, false));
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
