use crate::{
    config::{DirectAction, DirectChord, PrefixKey},
    rex::{
        activity::{GotoEntry, GotoFilter},
        host::{HostCommand, HostSnapshot, ScrollAction, YankScope},
        prompt::{RexPromptAnswer, RexPromptItem, RexPromptKind},
    },
    ui::{
        layout::{NavDirection, find_resize_border},
        overlays::help_line_count,
        terminal::sanitize_label,
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use rexrs::api::{Direction as SplitDirection, Side};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
    NewSession,
    RenameSession {
        host_id: String,
        session_id: String,
    },
    RenameWindow {
        window_id: String,
    },
}

impl PromptKind {
    pub fn title(&self) -> &'static str {
        match self {
            Self::NewSession => "New Session (optional label)",
            Self::RenameSession { .. } => "Rename Session",
            Self::RenameWindow { .. } => "Rename Tab",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    CloseBlock {
        block_id: String,
    },
    CloseWindow {
        window_id: String,
    },
    DestroySession {
        host_id: String,
        session_id: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyVisual {
    Char,
    Line,
    Block,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContextMenuAction {
    SplitRight { block_id: String },
    SplitDown { block_id: String },
    ToggleZoom { block_id: String },
    FloatBlock { block_id: String },
    MinimizeLayer { layer_id: String },
    EnterCopyMode { block_id: String },
    YankScreen { block_id: String },
    DisownBlock { block_id: String },
    CloseBlock { block_id: String, label: String },
    UndoClose,
    RenameWindow { window_id: String, label: String },
    MoveWindow {
        window_id: String,
        before_window_id: Option<String>,
    },
    TransferWindow {
        window_id: String,
        to_session_id: String,
    },
    CloseWindow { window_id: String, label: String },
    NewWindowInSession {
        host_id: String,
        session_id: String,
    },
    RenameSession {
        host_id: String,
        session_id: String,
        label: String,
    },
    DestroySession {
        host_id: String,
        session_id: String,
        label: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextMenuItem {
    pub label: String,
    pub action: ContextMenuAction,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiMode {
    Terminal,
    Prefix,
    /// Persistent sidebar navigation mode (`prefix+w`) across all hosts and sessions.
    Navigate {
        selected_host_id: Option<String>,
        selected_session_id: Option<String>,
    },
    /// Keyboard split-border resize mode (`prefix+r`).
    Resize,
    /// Copy / Yank / Scrollback mode (`prefix+[`).
    Copy {
        block_id: String,
        cursor_x: u16,
        cursor_y: u16,
        anchor: Option<(u16, u16)>,
        visual: Option<CopyVisual>,
        searching: bool,
        search_backward: bool,
        search_query: String,
        entry_screen_epoch: u64,
    },
    /// Right-click popup menu anchored at `(x, y)`.
    ContextMenu {
        title: String,
        x: u16,
        y: u16,
        items: Vec<ContextMenuItem>,
        selected: usize,
    },
    Help {
        filter: String,
        scroll: usize,
        searching: bool,
    },
    Goto {
        query: String,
        searching: bool,
        filter: GotoFilter,
        session_filter: Option<String>,
        selected_block_id: Option<String>,
    },
    Prompt {
        kind: PromptKind,
        input: String,
        /// Byte offset in `input`, always on a UTF-8 grapheme boundary.
        cursor: usize,
    },
    Confirm {
        action: ConfirmAction,
        message: String,
    },
    /// Interactive `rex.ui` server prompt dialog (`input` or `pick`, API >= 17).
    RexPrompt {
        host_id: String,
        call_id: String,
        input: String,
        cursor: usize,
        filter: String,
        selected_idx: usize,
        selected_ids: Vec<String>,
        /// True while awaiting server reply acceptance so rejections preserve user input.
        pending: bool,
    },
}

impl UiMode {
    pub fn is_overlay(&self) -> bool {
        matches!(
            self,
            Self::ContextMenu { .. }
                | Self::Help { .. }
                | Self::Goto { .. }
                | Self::Prompt { .. }
                | Self::Confirm { .. }
                | Self::RexPrompt { .. }
        )
    }

    pub fn chip_label(&self) -> Option<&'static str> {
        match self {
            Self::Prefix => Some("PREFIX"),
            Self::Navigate { .. } => Some("NAVIGATE"),
            Self::Resize => Some("RESIZE"),
            Self::Copy { .. } => Some("COPY"),
            Self::ContextMenu { .. } => Some("MENU"),
            Self::Help { .. } => Some("HELP"),
            Self::Goto { .. } => Some("GOTO"),
            Self::Prompt { .. } => Some("PROMPT"),
            Self::Confirm { .. } => Some("CONFIRM"),
            Self::RexPrompt { .. } => Some("REX PROMPT"),
            Self::Terminal => None,
        }
    }
}

/// Filter `pick` items of an interactive `rex.ui` prompt by `filter` (case-insensitive substring).
pub fn filtered_rex_prompt_items<'a>(
    items: &'a [RexPromptItem],
    filter: &str,
) -> Vec<(usize, &'a RexPromptItem)> {
    let q = filter.trim().to_lowercase();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            if q.is_empty() {
                return true;
            }
            item.title.to_lowercase().contains(&q)
                || item
                    .subtitle
                    .as_deref()
                    .is_some_and(|s| s.to_lowercase().contains(&q))
                || item
                    .detail
                    .as_deref()
                    .is_some_and(|d| d.to_lowercase().contains(&q))
        })
        .collect()
}

/// One selectable row in Navigate mode (`prefix+w`), supporting both multi-host headers and
/// sessions across every connected host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NavigateRow {
    HostHeader {
        host_id: String,
    },
    Session {
        host_id: String,
        session_id: String,
        label: String,
        active: bool,
    },
}

/// Build the flat list of visible sidebar rows for Navigate mode (`prefix+w`).
pub fn navigate_rows(snap: &HostSnapshot) -> Vec<NavigateRow> {
    let mut rows = Vec::new();
    if snap.host_groups.len() > 1 {
        for g in &snap.host_groups {
            rows.push(NavigateRow::HostHeader {
                host_id: g.host_id.clone(),
            });
            if !g.collapsed {
                for s in &g.sessions {
                    rows.push(NavigateRow::Session {
                        host_id: g.host_id.clone(),
                        session_id: s.session_id.clone(),
                        label: s.label.clone(),
                        active: s.active,
                    });
                }
            }
        }
    } else {
        for s in &snap.sessions {
            rows.push(NavigateRow::Session {
                host_id: snap.host_id.clone(),
                session_id: s.session_id.clone(),
                label: s.label.clone(),
                active: s.active,
            });
        }
    }
    rows
}

/// Resolve the highlighted row index in `navigate_rows(snap)` from `(selected_host_id, selected_session_id)`.
pub fn resolve_navigate_index(
    rows: &[NavigateRow],
    selected_host_id: Option<&str>,
    selected_session_id: Option<&str>,
) -> usize {
    if rows.is_empty() {
        return 0;
    }
    if let (Some(hid), Some(sid)) = (selected_host_id, selected_session_id)
        && let Some(pos) = rows.iter().position(|r| {
            matches!(r, NavigateRow::Session { host_id, session_id, .. } if host_id == hid && session_id == sid)
        })
    {
        return pos;
    }
    if let Some(hid) = selected_host_id
        && selected_session_id.is_none()
        && let Some(pos) = rows
            .iter()
            .position(|r| matches!(r, NavigateRow::HostHeader { host_id } if host_id == hid))
    {
        return pos;
    }
    rows.iter()
        .position(|r| matches!(r, NavigateRow::Session { active: true, .. }))
        .unwrap_or(0)
}

/// Filter `snap.goto_entries` using the Goto picker's current query, state filter, and optional
/// session filter (shared between keyboard navigation and overlay rendering). When `query` is
/// non-empty, substring matches rank ahead of fuzzy subsequence matches within the same priority.
pub fn filtered_goto_entries<'a>(
    snap: &'a HostSnapshot,
    query: &str,
    filter: GotoFilter,
    session_filter: Option<&str>,
) -> Vec<&'a GotoEntry> {
    let mut scored: Vec<(u8, usize, &'a GotoEntry)> = snap
        .goto_entries
        .iter()
        .enumerate()
        .filter(|(_, e)| filter.matches(e.state))
        .filter(|(_, e)| session_filter.is_none_or(|sid| e.session_id == sid))
        .filter_map(|(idx, e)| e.match_score(query).map(|score| (score, idx, e)))
        .collect();
    if !query.trim().is_empty() {
        scored.sort_by_key(|(score, idx, _)| (*score, *idx));
    }
    scored.into_iter().map(|(_, _, e)| e).collect()
}

/// Resolve the highlighted index in `entries` from a stable `selected_block_id`, falling back to 0
/// if the selected block disappeared or no block is selected yet.
pub fn resolve_goto_selection(entries: &[&GotoEntry], selected_block_id: Option<&str>) -> usize {
    if entries.is_empty() {
        return 0;
    }
    selected_block_id
        .and_then(|bid| entries.iter().position(|e| e.block_id == bid))
        .unwrap_or(0)
}

#[derive(Clone, Debug)]
pub enum InputAction {
    None,
    /// Send logical key JSON to the active terminal block via `client.key`.
    SendKey(Value),
    /// Mode or overlay state changed (requires redraw).
    ModeChanged,
    /// Toggle left workspace sidebar visibility.
    ToggleSidebar,
    /// Select a session on a specific host (switching active host if needed).
    SelectHostSession {
        host_id: String,
        session_id: String,
    },
    /// Collapse or expand a host group in the multi-host sidebar.
    ToggleHostCollapse(String),
    /// Jump across hosts to `(host_id, session_id, window_id, block_id)`.
    JumpToHost {
        host_id: String,
        session_id: String,
        window_id: String,
        block_id: String,
    },
    /// Jump to highest-priority pane needing attention across all connected hosts.
    JumpNextAttention,
    /// Trigger lazy full hydration across all hosts when Goto picker opens.
    HydrateAllForGoto,
    /// Execute a host control/layout command on the active host.
    Host(HostCommand),
    /// Execute a host control/layout command on a specific host (e.g. foreign session menu, remote prompt).
    HostTo {
        host_id: String,
        cmd: HostCommand,
    },
    /// Return to the primary host when Esc is pressed on an offline/unpaired remote host.
    ReturnToPrimaryHost,
    /// Execute multiple actions in order (e.g. yank + clear selection + return to live bottom).
    Batch(Vec<InputAction>),
    /// Move focus to nearest tiled pane in direction (resolved via ComputedLayout).
    FocusDirection(NavDirection),
    /// Swap focused pane with neighbor in direction (resolved via ComputedLayout).
    SwapDirection(NavDirection),
    /// Detach (`prefix+q`) and exit `rtui` cleanly.
    Detach,
    /// Retry connecting or restarting errored streams.
    Retry,
}

pub struct InputRouter {
    prefix: PrefixKey,
    direct_chords: Vec<(DirectAction, DirectChord)>,
    close_confirm: String,
    mode: UiMode,
    kitty_enhanced: bool,
    /// Normalized keys whose press was forwarded to the pane; prevents leaking Release events for
    /// keys consumed by Prefix mode or overlays.
    forwarded_presses: HashSet<KeyCode>,
}

impl InputRouter {
    pub fn new(prefix: PrefixKey, close_confirm: String, kitty_enhanced: bool) -> Self {
        Self {
            prefix,
            direct_chords: Vec::new(),
            close_confirm,
            mode: UiMode::Terminal,
            kitty_enhanced,
            forwarded_presses: HashSet::new(),
        }
    }

    pub fn with_direct_chords(mut self, chords: Vec<(DirectAction, DirectChord)>) -> Self {
        self.direct_chords = chords;
        self
    }

    pub fn mode(&self) -> &UiMode {
        &self.mode
    }

    pub fn scroll_help(&mut self, delta: isize, snap: &HostSnapshot) -> bool {
        if let UiMode::Help { filter, scroll, .. } = &mut self.mode {
            let max_lines = help_line_count(filter, snap);
            if delta < 0 {
                *scroll = scroll.saturating_sub(delta.unsigned_abs());
            } else {
                *scroll = scroll.saturating_add(delta as usize).min(max_lines);
            }
            return true;
        }
        false
    }

    pub fn scroll_goto(&mut self, delta: isize, snap: &HostSnapshot) -> bool {
        if let UiMode::Goto {
            query,
            filter,
            session_filter,
            selected_block_id,
            ..
        } = &mut self.mode
        {
            let entries = filtered_goto_entries(snap, query, *filter, session_filter.as_deref());
            if entries.is_empty() {
                return false;
            }
            let cur = resolve_goto_selection(&entries, selected_block_id.as_deref());
            let next = if delta < 0 {
                cur.saturating_sub(delta.unsigned_abs())
            } else {
                cur.saturating_add(delta as usize).min(entries.len() - 1)
            };
            *selected_block_id = Some(entries[next].block_id.clone());
            return true;
        }
        false
    }

    pub fn enter_copy_mode(&mut self, block_id: String, snap: &HostSnapshot) {
        let frame = snap.frames.get(&block_id);
        let (cx, cy, epoch) = match frame {
            Some(f) => {
                let (x, y) = f
                    .cursor
                    .map(|c| (c.x, c.y))
                    .unwrap_or((0, f.rows.saturating_sub(1)));
                (x, y, f.screen_epoch)
            }
            None => (0, 0, 0),
        };
        self.mode = UiMode::Copy {
            block_id,
            cursor_x: cx,
            cursor_y: cy,
            anchor: None,
            visual: None,
            searching: false,
            search_backward: false,
            search_query: String::new(),
            entry_screen_epoch: epoch,
        };
    }

    /// Auto-exit Copy mode if the pane switched between primary and alternate screens.
    pub fn check_copy_screen_epoch(&mut self, snap: &HostSnapshot) -> Option<Vec<HostCommand>> {
        let UiMode::Copy {
            block_id,
            entry_screen_epoch,
            ..
        } = &self.mode
        else {
            return None;
        };
        let changed = snap
            .frames
            .get(block_id)
            .is_some_and(|f| f.screen_epoch != *entry_screen_epoch);
        if changed {
            let bid = block_id.clone();
            self.mode = UiMode::Terminal;
            return Some(vec![
                HostCommand::ClearSelection {
                    block_id: bid.clone(),
                },
                HostCommand::SearchSet {
                    block_id: bid,
                    needle: None,
                    backward: false,
                },
            ]);
        }
        None
    }

    /// Return cleanup commands if currently in Copy mode (e.g., before a right-click replaces Copy
    /// mode with a context menu).
    pub fn copy_exit_actions(&self) -> Vec<InputAction> {
        let UiMode::Copy { block_id, .. } = &self.mode else {
            return Vec::new();
        };
        let bid = block_id.clone();
        vec![
            InputAction::Host(HostCommand::ClearSelection {
                block_id: bid.clone(),
            }),
            InputAction::Host(HostCommand::SearchSet {
                block_id: bid.clone(),
                needle: None,
                backward: false,
            }),
            InputAction::Host(HostCommand::ScrollBlock {
                block_id: bid,
                action: ScrollAction::Bottom,
            }),
        ]
    }

    /// Move Copy mode's cursor onto the latest `ghostty_vt::search::Search` match viewport cell
    /// so `y` immediately after `/` / `?` / `n` / `N` operates on the matched line (H8).
    pub fn sync_copy_search_cursor(&mut self, snap: &HostSnapshot) -> bool {
        let UiMode::Copy {
            block_id,
            cursor_x,
            cursor_y,
            ..
        } = &mut self.mode
        else {
            return false;
        };
        if let Some(frame) = snap.frames.get(block_id)
            && let Some((sx, sy)) = frame.search_cursor
            && (*cursor_x != sx || *cursor_y != sy)
        {
            *cursor_x = sx.min(frame.cols.saturating_sub(1));
            *cursor_y = sy.min(frame.rows.saturating_sub(1));
            return true;
        }
        false
    }

    /// Synchronize `UiMode::RexPrompt` with `snap.active_prompt`: opens automatically when a new
    /// `rex.ui` prompt arrives while in Terminal/Prefix mode (deferred during Copy or other modals
    /// so live selections/inputs are never clobbered), clears `pending` on rejection, and dismisses
    /// automatically when the server ends the prompt. Returns `true` if `self.mode` changed.
    pub fn sync_rex_prompt(&mut self, snap: &HostSnapshot) -> bool {
        match (&mut self.mode, snap.active_prompt.as_ref()) {
            (
                UiMode::RexPrompt {
                    call_id, pending, ..
                },
                Some(prompt),
            ) if call_id == &prompt.call_id => {
                if *pending && prompt.rejection.is_some() {
                    *pending = false;
                    return true;
                }
                false
            }
            (UiMode::Terminal | UiMode::Prefix, Some(prompt)) => {
                let init_input = prompt.value.clone().unwrap_or_default();
                let cursor = init_input.len();
                let selected_ids = match &prompt.kind {
                    RexPromptKind::Pick {
                        multiple: true,
                        items,
                        ..
                    } => items
                        .iter()
                        .filter(|i| i.selected)
                        .map(|i| i.id.clone())
                        .collect(),
                    _ => Vec::new(),
                };
                self.mode = UiMode::RexPrompt {
                    host_id: if prompt.host_id.is_empty() {
                        snap.host_id.clone()
                    } else {
                        prompt.host_id.clone()
                    },
                    call_id: prompt.call_id.clone(),
                    input: init_input,
                    cursor,
                    filter: String::new(),
                    selected_idx: 0,
                    selected_ids,
                    pending: false,
                };
                true
            }
            (UiMode::RexPrompt { .. }, None) => {
                self.mode = UiMode::Terminal;
                true
            }
            _ => false,
        }
    }

    pub fn close_overlay(&mut self) {
        if self.mode.is_overlay() {
            self.mode = UiMode::Terminal;
        }
    }

    pub fn open_context_menu(
        &mut self,
        title: String,
        x: u16,
        y: u16,
        items: Vec<ContextMenuItem>,
    ) {
        if items.is_empty() {
            return;
        }
        self.mode = UiMode::ContextMenu {
            title,
            x,
            y,
            items,
            selected: 0,
        };
    }

    pub fn hover_context_menu(&mut self, index: usize) -> bool {
        if let UiMode::ContextMenu {
            items, selected, ..
        } = &mut self.mode
            && index < items.len()
            && *selected != index
        {
            *selected = index;
            return true;
        }
        false
    }

    pub fn execute_context_menu_index(
        &mut self,
        index: usize,
        snap: &HostSnapshot,
    ) -> InputAction {
        let action = match &self.mode {
            UiMode::ContextMenu { items, .. } => items.get(index).map(|i| i.action.clone()),
            _ => None,
        };
        self.mode = UiMode::Terminal;
        let Some(action) = action else {
            return InputAction::ModeChanged;
        };
        self.run_context_menu_action(action, snap)
    }

    fn run_context_menu_action(
        &mut self,
        action: ContextMenuAction,
        snap: &HostSnapshot,
    ) -> InputAction {
        match action {
            ContextMenuAction::SplitRight { block_id } => InputAction::Host(HostCommand::Split {
                direction: SplitDirection::Horizontal,
                side: Side::After,
                anchor_block_id: Some(block_id),
            }),
            ContextMenuAction::SplitDown { block_id } => InputAction::Host(HostCommand::Split {
                direction: SplitDirection::Vertical,
                side: Side::After,
                anchor_block_id: Some(block_id),
            }),
            ContextMenuAction::ToggleZoom { block_id } => {
                InputAction::Host(HostCommand::ToggleZoom {
                    block_id: Some(block_id),
                })
            }
            ContextMenuAction::FloatBlock { block_id } => {
                InputAction::Host(HostCommand::FloatBlock { block_id })
            }
            ContextMenuAction::MinimizeLayer { layer_id } => {
                InputAction::Host(HostCommand::SetLayerState {
                    layer_id,
                    minimized: true,
                    focus: false,
                })
            }
            ContextMenuAction::EnterCopyMode { block_id } => {
                self.enter_copy_mode(block_id, snap);
                InputAction::ModeChanged
            }
            ContextMenuAction::YankScreen { block_id } => InputAction::Host(HostCommand::Yank {
                block_id,
                scope: YankScope::Screen,
            }),
            ContextMenuAction::DisownBlock { block_id } => {
                InputAction::Host(HostCommand::DisownBlock { block_id })
            }
            ContextMenuAction::CloseBlock { block_id, label } => {
                self.request_close_block(block_id, &label, snap)
            }
            ContextMenuAction::UndoClose => InputAction::Host(HostCommand::UndoClose),
            ContextMenuAction::RenameWindow { window_id, label } => {
                let cur = sanitize_label(&label, 128);
                let len = cur.len();
                self.mode = UiMode::Prompt {
                    kind: PromptKind::RenameWindow { window_id },
                    input: cur,
                    cursor: len,
                };
                InputAction::ModeChanged
            }
            ContextMenuAction::MoveWindow {
                window_id,
                before_window_id,
            } => InputAction::Host(HostCommand::MoveWindow {
                window_id,
                before_window_id,
            }),
            ContextMenuAction::TransferWindow {
                window_id,
                to_session_id,
            } => InputAction::Host(HostCommand::TransferWindow {
                window_id,
                to_session_id,
            }),
            ContextMenuAction::CloseWindow { window_id, label } => {
                self.request_close_window(window_id, &label, snap)
            }
            ContextMenuAction::NewWindowInSession {
                host_id,
                session_id,
            } => InputAction::HostTo {
                host_id,
                cmd: HostCommand::NewWindowInSession { session_id },
            },
            ContextMenuAction::RenameSession {
                host_id,
                session_id,
                label,
            } => {
                let cur = sanitize_label(&label, 128);
                let len = cur.len();
                self.mode = UiMode::Prompt {
                    kind: PromptKind::RenameSession {
                        host_id,
                        session_id,
                    },
                    input: cur,
                    cursor: len,
                };
                InputAction::ModeChanged
            }
            ContextMenuAction::DestroySession {
                host_id,
                session_id,
                label,
            } => self.request_destroy_session(host_id, session_id, &label),
        }
    }

    fn request_close_window(
        &mut self,
        window_id: String,
        label: &str,
        snap: &HostSnapshot,
    ) -> InputAction {
        let is_active_win = snap
            .windows
            .iter()
            .any(|w| w.window_id == window_id && w.active);
        let all_idle_or_exited = is_active_win
            && !snap.panes.is_empty()
            && snap.panes.iter().all(|(bid, pane)| {
                pane.shell_idle
                    || pane.exited
                    || snap
                        .frames
                        .get(bid)
                        .is_some_and(|f| f.exit_code.is_some())
            });
        if self.close_confirm == "never"
            || (self.close_confirm == "if_running" && all_idle_or_exited)
        {
            return InputAction::Host(HostCommand::CloseWindow {
                window_id: Some(window_id),
            });
        }
        let clean = sanitize_label(label, 48);
        self.mode = UiMode::Confirm {
            action: ConfirmAction::CloseWindow { window_id },
            message: format!(
                "Close tab `{clean}` and all its panes? (y/Enter to confirm, n/Esc to cancel)"
            ),
        };
        InputAction::ModeChanged
    }

    fn request_destroy_session(
        &mut self,
        host_id: String,
        session_id: String,
        label: &str,
    ) -> InputAction {
        if self.close_confirm == "never" {
            return InputAction::HostTo {
                host_id,
                cmd: HostCommand::DestroySession { session_id },
            };
        }
        let clean = sanitize_label(label, 48);
        self.mode = UiMode::Confirm {
            action: ConfirmAction::DestroySession {
                host_id,
                session_id,
            },
            message: format!(
                "Destroy session `{clean}` and all its tabs? (y/Enter to confirm, n/Esc to cancel)"
            ),
        };
        InputAction::ModeChanged
    }

    /// Handle pasted text according to active mode: Terminal forwards paste to Rex; Prompt inserts
    /// single-line sanitized text at cursor; Help/Goto search appends to query.
    pub fn handle_paste(&mut self, text: &str) -> InputAction {
        match &mut self.mode {
            UiMode::Terminal => InputAction::Host(HostCommand::Paste(text.to_owned())),
            UiMode::Prompt { input, cursor, .. } => {
                let clean = sanitize_label(text, 256);
                if clean.is_empty() {
                    return InputAction::None;
                }
                let at = (*cursor).min(input.len());
                input.insert_str(at, &clean);
                *cursor = at + clean.len();
                InputAction::ModeChanged
            }
            UiMode::Help {
                filter,
                scroll,
                searching: true,
            } => {
                let clean = sanitize_label(text, 64);
                if clean.is_empty() {
                    return InputAction::None;
                }
                filter.push_str(&clean);
                *scroll = 0;
                InputAction::ModeChanged
            }
            UiMode::Goto {
                query,
                selected_block_id,
                searching: true,
                ..
            } => {
                let clean = sanitize_label(text, 64);
                if clean.is_empty() {
                    return InputAction::None;
                }
                query.push_str(&clean);
                *selected_block_id = None;
                InputAction::ModeChanged
            }
            UiMode::Copy {
                search_query,
                searching: true,
                ..
            } => {
                let clean = sanitize_label(text, 64);
                if clean.is_empty() {
                    return InputAction::None;
                }
                search_query.push_str(&clean);
                InputAction::ModeChanged
            }
            UiMode::RexPrompt { input, cursor, .. } => {
                let clean = sanitize_label(text, 256);
                if clean.is_empty() {
                    return InputAction::None;
                }
                let at = (*cursor).min(input.len());
                input.insert_str(at, &clean);
                *cursor = at + clean.len();
                InputAction::ModeChanged
            }
            _ => InputAction::None,
        }
    }

    /// Initiate closing a specific captured block ID, honoring `close_confirm` (`never` /
    /// `if_running` skips prompt when the pane's shell is idle or has exited / `always`).
    pub fn request_close_block(
        &mut self,
        block_id: String,
        label: &str,
        snap: &HostSnapshot,
    ) -> InputAction {
        let idle_or_exited = snap
            .panes
            .get(&block_id)
            .is_some_and(|p| p.shell_idle || p.exited)
            || snap
                .frames
                .get(&block_id)
                .is_some_and(|f| f.exit_code.is_some());
        if self.close_confirm == "never"
            || (self.close_confirm == "if_running" && idle_or_exited)
        {
            return InputAction::Host(HostCommand::CloseBlock {
                block_id: Some(block_id),
            });
        }
        let clean = sanitize_label(label, 48);
        self.mode = UiMode::Confirm {
            action: ConfirmAction::CloseBlock { block_id },
            message: format!("Close pane `{clean}`? (y/Enter to confirm, n/Esc to cancel)"),
        };
        InputAction::ModeChanged
    }

    pub fn handle_key(
        &mut self,
        event: KeyEvent,
        in_no_server: bool,
        snap: &HostSnapshot,
    ) -> InputAction {
        let event = restore_shift(event);
        let norm_code = normalize_key_code(event.code);
        if event.kind == KeyEventKind::Release {
            if !self.kitty_enhanced || !self.forwarded_presses.remove(&norm_code) {
                return InputAction::None;
            }
            return match key_event_to_rex_payload(&event, self.kitty_enhanced) {
                Some(payload) => InputAction::SendKey(payload),
                None => InputAction::None,
            };
        }

        if in_no_server && !self.mode.is_overlay() {
            let on_remote = snap.host_groups.len() > 1 && snap.host_id != "local";
            match event.code {
                KeyCode::Char('r') | KeyCode::Char('R') => return InputAction::Retry,
                KeyCode::Esc if on_remote => return InputAction::ReturnToPrimaryHost,
                KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc if !on_remote => {
                    return InputAction::Detach;
                }
                _ => {}
            }
        }

        match self.mode.clone() {
            UiMode::Terminal => self.handle_terminal_key(event, norm_code, snap),
            UiMode::Prefix => self.handle_prefix_key(event, norm_code, snap),
            UiMode::Navigate { .. } => self.handle_navigate_key(event, snap),
            UiMode::Resize => self.handle_resize_key(event, snap),
            UiMode::Copy { .. } => self.handle_copy_key(event, snap),
            UiMode::ContextMenu { .. } => self.handle_context_menu_key(event, snap),
            UiMode::Help { .. } => self.handle_help_key(event, snap),
            UiMode::Goto { .. } => self.handle_goto_key(event, snap),
            UiMode::Prompt { .. } => self.handle_prompt_key(event),
            UiMode::Confirm { .. } => self.handle_confirm_key(event),
            UiMode::RexPrompt { .. } => self.handle_rex_prompt_key(event, snap),
        }
    }

    fn handle_terminal_key(
        &mut self,
        event: KeyEvent,
        norm_code: KeyCode,
        snap: &HostSnapshot,
    ) -> InputAction {
        if self.is_prefix(&event) {
            if event.kind == KeyEventKind::Repeat {
                return InputAction::None;
            }
            self.mode = UiMode::Prefix;
            return InputAction::ModeChanged;
        }
        if let Some(action) = self.match_direct_chord(&event) {
            // Consume Repeat events for matched direct chords so held chords never leak
            // unmatched `action:"repeat"` keystrokes into the active pane.
            if event.kind == KeyEventKind::Repeat {
                return InputAction::None;
            }
            return match action {
                DirectAction::FocusLeft => InputAction::FocusDirection(NavDirection::Left),
                DirectAction::FocusDown => InputAction::FocusDirection(NavDirection::Down),
                DirectAction::FocusUp => InputAction::FocusDirection(NavDirection::Up),
                DirectAction::FocusRight => InputAction::FocusDirection(NavDirection::Right),
                DirectAction::ToggleSidebar => InputAction::ToggleSidebar,
                DirectAction::Goto => {
                    let initial_bid = snap
                        .goto_entries
                        .iter()
                        .find(|e| e.is_active)
                        .or_else(|| snap.goto_entries.first())
                        .map(|e| e.block_id.clone());
                    self.mode = UiMode::Goto {
                        query: String::new(),
                        searching: false,
                        filter: GotoFilter::All,
                        session_filter: None,
                        selected_block_id: initial_bid,
                    };
                    InputAction::HydrateAllForGoto
                }
                DirectAction::NextAttention => InputAction::JumpNextAttention,
            };
        }
        match key_event_to_rex_payload(&event, self.kitty_enhanced) {
            Some(payload) => {
                if self.kitty_enhanced && event.kind == KeyEventKind::Press {
                    self.forwarded_presses.insert(norm_code);
                }
                InputAction::SendKey(payload)
            }
            None => InputAction::None,
        }
    }

    fn match_direct_chord(&self, event: &KeyEvent) -> Option<DirectAction> {
        self.direct_chords
            .iter()
            .find(|(_, ch)| chord_matches(ch, event))
            .map(|(act, _)| *act)
    }

    fn handle_prefix_key(
        &mut self,
        event: KeyEvent,
        norm_code: KeyCode,
        snap: &HostSnapshot,
    ) -> InputAction {
        // Holding down the prefix key emits Repeat events under Kitty protocol; ignore them so
        // holding ctrl+b doesn't immediately fire double-prefix literal.
        if event.kind == KeyEventKind::Repeat {
            return InputAction::None;
        }
        self.mode = UiMode::Terminal;
        if self.is_prefix(&event) {
            return match key_event_to_rex_payload(&event, self.kitty_enhanced) {
                Some(payload) => {
                    if self.kitty_enhanced && event.kind == KeyEventKind::Press {
                        self.forwarded_presses.insert(norm_code);
                    }
                    InputAction::SendKey(payload)
                }
                None => InputAction::ModeChanged,
            };
        }

        let no_ctrl_alt = !event
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match event.code {
            KeyCode::Char('q') if no_ctrl_alt => InputAction::Detach,
            KeyCode::Char('R') if no_ctrl_alt => InputAction::Retry,
            KeyCode::Char('b') if no_ctrl_alt => InputAction::ToggleSidebar,
            KeyCode::Char('c') if no_ctrl_alt => InputAction::Host(HostCommand::NewWindow),
            KeyCode::Char('v') if no_ctrl_alt => InputAction::Host(HostCommand::Split {
                direction: SplitDirection::Horizontal,
                side: Side::After,
                anchor_block_id: None,
            }),
            KeyCode::Char('-') if no_ctrl_alt => InputAction::Host(HostCommand::Split {
                direction: SplitDirection::Vertical,
                side: Side::After,
                anchor_block_id: None,
            }),
            KeyCode::Char('h') | KeyCode::Left if no_ctrl_alt => {
                InputAction::FocusDirection(NavDirection::Left)
            }
            KeyCode::Char('j') | KeyCode::Down if no_ctrl_alt => {
                InputAction::FocusDirection(NavDirection::Down)
            }
            KeyCode::Char('k') | KeyCode::Up if no_ctrl_alt => {
                InputAction::FocusDirection(NavDirection::Up)
            }
            KeyCode::Char('l') | KeyCode::Right if no_ctrl_alt => {
                InputAction::FocusDirection(NavDirection::Right)
            }
            KeyCode::Char('H') if no_ctrl_alt => InputAction::SwapDirection(NavDirection::Left),
            KeyCode::Char('J') if no_ctrl_alt => InputAction::SwapDirection(NavDirection::Down),
            KeyCode::Char('K') if no_ctrl_alt => InputAction::SwapDirection(NavDirection::Up),
            KeyCode::Char('L') if no_ctrl_alt => InputAction::SwapDirection(NavDirection::Right),
            KeyCode::Char('z') if no_ctrl_alt => {
                InputAction::Host(HostCommand::ToggleZoom { block_id: None })
            }
            KeyCode::Char('f') if no_ctrl_alt => {
                if let Some(target) = snap.target.as_ref() {
                    let floating_lid = snap
                        .panes
                        .get(&target.block_id)
                        .and_then(|p| p.floating_layer_id.clone());
                    if let Some(layer_id) = floating_lid {
                        InputAction::Host(HostCommand::SetLayerState {
                            layer_id,
                            minimized: true,
                            focus: false,
                        })
                    } else {
                        InputAction::Host(HostCommand::FloatBlock {
                            block_id: target.block_id.clone(),
                        })
                    }
                } else {
                    InputAction::ModeChanged
                }
            }
            KeyCode::Char('u') if no_ctrl_alt => InputAction::Host(HostCommand::UndoClose),
            KeyCode::Char('n') if no_ctrl_alt => InputAction::Host(HostCommand::NextWindow),
            KeyCode::Char('p') if no_ctrl_alt => InputAction::Host(HostCommand::PrevWindow),
            KeyCode::Tab if no_ctrl_alt => InputAction::Host(HostCommand::LastWindow),
            KeyCode::Char(d @ '1'..='9') if no_ctrl_alt => {
                let idx = (d as u8 - b'1') as usize;
                InputAction::Host(HostCommand::SelectWindowIndex(idx))
            }
            KeyCode::Char('g') if no_ctrl_alt => {
                let initial_bid = snap
                    .goto_entries
                    .iter()
                    .find(|e| e.is_active)
                    .or_else(|| snap.goto_entries.first())
                    .map(|e| e.block_id.clone());
                self.mode = UiMode::Goto {
                    query: String::new(),
                    searching: false,
                    filter: GotoFilter::All,
                    session_filter: None,
                    selected_block_id: initial_bid,
                };
                InputAction::HydrateAllForGoto
            }
            KeyCode::Char('a') if no_ctrl_alt => InputAction::JumpNextAttention,
            KeyCode::Char('x') if no_ctrl_alt => {
                if let Some(target) = snap.target.as_ref() {
                    self.request_close_block(target.block_id.clone(), &target.block_label, snap)
                } else {
                    InputAction::ModeChanged
                }
            }
            KeyCode::Char('X') if no_ctrl_alt => {
                if let Some(tab) = snap.windows.iter().find(|w| w.active) {
                    let wid = tab.window_id.clone();
                    let all_idle_or_exited = !snap.panes.is_empty()
                        && snap.panes.iter().all(|(bid, pane)| {
                            pane.shell_idle
                                || pane.exited
                                || snap
                                    .frames
                                    .get(bid)
                                    .is_some_and(|f| f.exit_code.is_some())
                        });
                    if self.close_confirm == "never"
                        || (self.close_confirm == "if_running" && all_idle_or_exited)
                    {
                        return InputAction::Host(HostCommand::CloseWindow {
                            window_id: Some(wid),
                        });
                    }
                    let clean = sanitize_label(&tab.label, 48);
                    self.mode = UiMode::Confirm {
                        action: ConfirmAction::CloseWindow { window_id: wid },
                        message: format!(
                            "Close tab `{clean}` and all its panes? (y/Enter to confirm, n/Esc to cancel)"
                        ),
                    };
                }
                InputAction::ModeChanged
            }
            KeyCode::Char('N') if no_ctrl_alt => {
                self.mode = UiMode::Prompt {
                    kind: PromptKind::NewSession,
                    input: String::new(),
                    cursor: 0,
                };
                InputAction::ModeChanged
            }
            KeyCode::Char('W') if no_ctrl_alt => {
                if let Some(sid) = snap
                    .sessions
                    .iter()
                    .find(|s| s.active)
                    .map(|s| s.session_id.clone())
                {
                    // Pre-fill only an actual server label (empty for unlabeled sessions, never a short ID).
                    let cur = sanitize_label(
                        snap.active_session_raw_label.as_deref().unwrap_or(""),
                        128,
                    );
                    let len = cur.len();
                    self.mode = UiMode::Prompt {
                        kind: PromptKind::RenameSession {
                            host_id: snap.host_id.clone(),
                            session_id: sid,
                        },
                        input: cur,
                        cursor: len,
                    };
                }
                InputAction::ModeChanged
            }
            KeyCode::Char('D') if no_ctrl_alt => {
                if let Some(active) = snap.sessions.iter().find(|s| s.active) {
                    return self.request_destroy_session(
                        snap.host_id.clone(),
                        active.session_id.clone(),
                        &active.label,
                    );
                }
                InputAction::ModeChanged
            }
            KeyCode::Char('T') if no_ctrl_alt => {
                if let Some(tab) = snap.windows.iter().find(|w| w.active) {
                    let cur = sanitize_label(&tab.label, 128);
                    let len = cur.len();
                    self.mode = UiMode::Prompt {
                        kind: PromptKind::RenameWindow {
                            window_id: tab.window_id.clone(),
                        },
                        input: cur,
                        cursor: len,
                    };
                }
                InputAction::ModeChanged
            }
            KeyCode::Char('w') if no_ctrl_alt => {
                let active_sid = snap
                    .sessions
                    .iter()
                    .find(|s| s.active)
                    .or_else(|| snap.sessions.first())
                    .map(|s| s.session_id.clone());
                self.mode = UiMode::Navigate {
                    selected_host_id: Some(snap.host_id.clone()),
                    selected_session_id: active_sid,
                };
                InputAction::ModeChanged
            }
            KeyCode::Char('r') if no_ctrl_alt => {
                self.mode = UiMode::Resize;
                InputAction::ModeChanged
            }
            KeyCode::Char('[') if no_ctrl_alt => {
                if let Some(target) = snap.target.as_ref().filter(|t| t.is_terminal) {
                    self.enter_copy_mode(target.block_id.clone(), snap);
                }
                InputAction::ModeChanged
            }
            KeyCode::Char('o') if no_ctrl_alt => {
                InputAction::Host(HostCommand::FocusHistoryReverse)
            }
            KeyCode::Char('?') if no_ctrl_alt => {
                self.mode = UiMode::Help {
                    filter: String::new(),
                    scroll: 0,
                    searching: false,
                };
                InputAction::ModeChanged
            }
            KeyCode::Esc => InputAction::ModeChanged,
            _ => InputAction::ModeChanged,
        }
    }

    fn handle_navigate_key(&mut self, event: KeyEvent, snap: &HostSnapshot) -> InputAction {
        let UiMode::Navigate {
            selected_host_id,
            selected_session_id,
        } = &mut self.mode
        else {
            return InputAction::None;
        };

        let rows = navigate_rows(snap);
        let count = rows.len();
        let cur_idx = resolve_navigate_index(
            &rows,
            selected_host_id.as_deref(),
            selected_session_id.as_deref(),
        );
        let no_ctrl_alt = !event
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

        match event.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.mode = UiMode::Terminal;
                InputAction::ModeChanged
            }
            KeyCode::Char('j') | KeyCode::Down if no_ctrl_alt => {
                if count > 0 {
                    let next = (cur_idx + 1).min(count - 1);
                    match &rows[next] {
                        NavigateRow::HostHeader { host_id } => {
                            *selected_host_id = Some(host_id.clone());
                            *selected_session_id = None;
                        }
                        NavigateRow::Session {
                            host_id,
                            session_id,
                            ..
                        } => {
                            *selected_host_id = Some(host_id.clone());
                            *selected_session_id = Some(session_id.clone());
                        }
                    }
                }
                InputAction::ModeChanged
            }
            KeyCode::Char('k') | KeyCode::Up if no_ctrl_alt => {
                if count > 0 {
                    let next = cur_idx.saturating_sub(1);
                    match &rows[next] {
                        NavigateRow::HostHeader { host_id } => {
                            *selected_host_id = Some(host_id.clone());
                            *selected_session_id = None;
                        }
                        NavigateRow::Session {
                            host_id,
                            session_id,
                            ..
                        } => {
                            *selected_host_id = Some(host_id.clone());
                            *selected_session_id = Some(session_id.clone());
                        }
                    }
                }
                InputAction::ModeChanged
            }
            KeyCode::Tab if no_ctrl_alt => {
                if snap.host_groups.len() > 1
                    && let Some(row) = rows.get(cur_idx)
                {
                    let hid = match row {
                        NavigateRow::HostHeader { host_id }
                        | NavigateRow::Session { host_id, .. } => host_id.clone(),
                    };
                    InputAction::ToggleHostCollapse(hid)
                } else {
                    InputAction::None
                }
            }
            KeyCode::Enter => {
                let chosen = rows.get(cur_idx).cloned();
                match chosen {
                    Some(NavigateRow::HostHeader { host_id }) => {
                        InputAction::ToggleHostCollapse(host_id)
                    }
                    Some(NavigateRow::Session {
                        host_id,
                        session_id,
                        ..
                    }) => {
                        self.mode = UiMode::Terminal;
                        InputAction::SelectHostSession {
                            host_id,
                            session_id,
                        }
                    }
                    None => {
                        self.mode = UiMode::Terminal;
                        InputAction::ModeChanged
                    }
                }
            }
            KeyCode::Char('N') if no_ctrl_alt => {
                self.mode = UiMode::Prompt {
                    kind: PromptKind::NewSession,
                    input: String::new(),
                    cursor: 0,
                };
                InputAction::ModeChanged
            }
            KeyCode::Char('R') if no_ctrl_alt => {
                if let Some(NavigateRow::Session {
                    host_id,
                    session_id,
                    label,
                    active,
                }) = rows.get(cur_idx).cloned()
                {
                    let raw = if active && host_id == snap.host_id {
                        snap.active_session_raw_label.as_deref().unwrap_or("")
                    } else {
                        &label
                    };
                    let cur = sanitize_label(raw, 128);
                    let len = cur.len();
                    self.mode = UiMode::Prompt {
                        kind: PromptKind::RenameSession {
                            host_id,
                            session_id,
                        },
                        input: cur,
                        cursor: len,
                    };
                }
                InputAction::ModeChanged
            }
            KeyCode::Char('D') if no_ctrl_alt => {
                if let Some(NavigateRow::Session {
                    host_id,
                    session_id,
                    label,
                    ..
                }) = rows.get(cur_idx).cloned()
                {
                    self.request_destroy_session(host_id, session_id, &label)
                } else {
                    InputAction::ModeChanged
                }
            }
            _ => InputAction::None,
        }
    }

    fn handle_resize_key(&mut self, event: KeyEvent, snap: &HostSnapshot) -> InputAction {
        let step = if event.modifiers.contains(KeyModifiers::SHIFT) {
            0.01
        } else {
            0.05
        };
        let dir = match event.code {
            KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => {
                self.mode = UiMode::Terminal;
                return InputAction::ModeChanged;
            }
            KeyCode::Char('h') | KeyCode::Char('H') | KeyCode::Left => NavDirection::Left,
            KeyCode::Char('l') | KeyCode::Char('L') | KeyCode::Right => NavDirection::Right,
            KeyCode::Char('k') | KeyCode::Char('K') | KeyCode::Up => NavDirection::Up,
            KeyCode::Char('j') | KeyCode::Char('J') | KeyCode::Down => NavDirection::Down,
            _ => return InputAction::None,
        };
        // Never mutate the hidden split tree while a tiled or floating pane is zoomed.
        if snap.zoomed_block_id.is_some() || snap.floating_zoomed_block_id.is_some() {
            return InputAction::None;
        }
        let (Some(root), Some(target)) = (snap.layout_root.as_ref(), snap.target.as_ref()) else {
            return InputAction::None;
        };
        if let Some(step_target) = find_resize_border(root, &target.block_id, dir, step) {
            InputAction::Host(HostCommand::ResizePane {
                direction: step_target.direction,
                before_block_id: step_target.before_block_id,
                after_block_id: step_target.after_block_id,
                ratio: step_target.next_ratio,
            })
        } else {
            InputAction::None
        }
    }

    fn handle_context_menu_key(&mut self, event: KeyEvent, snap: &HostSnapshot) -> InputAction {
        let UiMode::ContextMenu {
            items, selected, ..
        } = &mut self.mode
        else {
            return InputAction::None;
        };
        let count = items.len();
        match event.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.mode = UiMode::Terminal;
                InputAction::ModeChanged
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if count > 0 {
                    *selected = (*selected + 1) % count;
                }
                InputAction::ModeChanged
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if count > 0 {
                    *selected = (*selected + count - 1) % count;
                }
                InputAction::ModeChanged
            }
            KeyCode::Enter => {
                let idx = *selected;
                self.execute_context_menu_index(idx, snap)
            }
            _ => InputAction::None,
        }
    }

    fn handle_copy_key(&mut self, event: KeyEvent, snap: &HostSnapshot) -> InputAction {
        let UiMode::Copy {
            block_id,
            cursor_x,
            cursor_y,
            anchor,
            visual,
            searching,
            search_backward,
            search_query,
            ..
        } = &mut self.mode
        else {
            return InputAction::None;
        };

        let bid = block_id.clone();
        let frame = snap.frames.get(&bid);
        let cols = frame.map(|f| f.cols).unwrap_or(80).max(1);
        let rows = frame.map(|f| f.rows).unwrap_or(24).max(1);
        let max_x = cols - 1;
        let max_y = rows - 1;
        let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);

        if *searching {
            match event.code {
                KeyCode::Esc => {
                    *searching = false;
                    search_query.clear();
                    return InputAction::Host(HostCommand::SearchSet {
                        block_id: bid,
                        needle: None,
                        backward: false,
                    });
                }
                KeyCode::Enter => {
                    *searching = false;
                    let q = search_query.clone();
                    let back = *search_backward;
                    return InputAction::Host(HostCommand::SearchSet {
                        block_id: bid,
                        needle: (!q.is_empty()).then_some(q),
                        backward: back,
                    });
                }
                KeyCode::Backspace => {
                    search_query.pop();
                }
                KeyCode::Char('u') if ctrl => {
                    search_query.clear();
                }
                KeyCode::Char(c) if !ctrl => {
                    search_query.push(c);
                }
                _ => {}
            }
            return InputAction::ModeChanged;
        }

        let mut actions: Vec<InputAction> = Vec::new();
        let mut exit_copy = false;
        let mut selection_dirty = false;
        let mut selection_started = false;

        match event.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                if visual.is_some() && event.code == KeyCode::Esc {
                    *visual = None;
                    *anchor = None;
                    actions.push(InputAction::Host(HostCommand::ClearSelection {
                        block_id: bid.clone(),
                    }));
                } else {
                    exit_copy = true;
                    actions.push(InputAction::Host(HostCommand::ClearSelection {
                        block_id: bid.clone(),
                    }));
                    actions.push(InputAction::Host(HostCommand::SearchSet {
                        block_id: bid.clone(),
                        needle: None,
                        backward: false,
                    }));
                    actions.push(InputAction::Host(HostCommand::ScrollBlock {
                        block_id: bid.clone(),
                        action: ScrollAction::Bottom,
                    }));
                }
            }
            KeyCode::Char('h') | KeyCode::Left if !ctrl => {
                *cursor_x = cursor_x.saturating_sub(1);
                selection_dirty = true;
            }
            KeyCode::Char('l') | KeyCode::Right if !ctrl => {
                *cursor_x = (*cursor_x + 1).min(max_x);
                selection_dirty = true;
            }
            KeyCode::Char('k') | KeyCode::Up if !ctrl => {
                if *cursor_y > 0 {
                    *cursor_y -= 1;
                } else {
                    actions.push(InputAction::Host(HostCommand::ScrollBlock {
                        block_id: bid.clone(),
                        action: ScrollAction::Delta(-1),
                    }));
                }
                selection_dirty = true;
            }
            KeyCode::Char('j') | KeyCode::Down if !ctrl => {
                if *cursor_y < max_y {
                    *cursor_y += 1;
                } else {
                    actions.push(InputAction::Host(HostCommand::ScrollBlock {
                        block_id: bid.clone(),
                        action: ScrollAction::Delta(1),
                    }));
                }
                selection_dirty = true;
            }
            KeyCode::Char('0') if !ctrl => {
                *cursor_x = 0;
                selection_dirty = true;
            }
            KeyCode::Char('^') if !ctrl => {
                if let Some(f) = frame {
                    *cursor_x = first_non_blank_col(f, *cursor_y);
                } else {
                    *cursor_x = 0;
                }
                selection_dirty = true;
            }
            KeyCode::Char('$') if !ctrl => {
                if let Some(f) = frame {
                    *cursor_x = last_non_blank_col(f, *cursor_y);
                } else {
                    *cursor_x = max_x;
                }
                selection_dirty = true;
            }
            KeyCode::Char('w') if !ctrl => {
                if let Some(f) = frame {
                    *cursor_x = next_word_start(f, *cursor_y, *cursor_x);
                    selection_dirty = true;
                }
            }
            KeyCode::Char('b') if !ctrl => {
                if let Some(f) = frame {
                    *cursor_x = prev_word_start(f, *cursor_y, *cursor_x);
                    selection_dirty = true;
                }
            }
            KeyCode::Char('e') if !ctrl => {
                if let Some(f) = frame {
                    *cursor_x = next_word_end(f, *cursor_y, *cursor_x);
                    selection_dirty = true;
                }
            }
            KeyCode::PageUp => {
                actions.push(InputAction::Host(HostCommand::ScrollBlock {
                    block_id: bid.clone(),
                    action: ScrollAction::Delta(-(rows as isize)),
                }));
                selection_dirty = true;
            }
            KeyCode::PageDown => {
                actions.push(InputAction::Host(HostCommand::ScrollBlock {
                    block_id: bid.clone(),
                    action: ScrollAction::Delta(rows as isize),
                }));
                selection_dirty = true;
            }
            KeyCode::Char('u') if ctrl => {
                let half = (rows as isize / 2).max(1);
                actions.push(InputAction::Host(HostCommand::ScrollBlock {
                    block_id: bid.clone(),
                    action: ScrollAction::Delta(-half),
                }));
                selection_dirty = true;
            }
            KeyCode::Char('d') if ctrl => {
                let half = (rows as isize / 2).max(1);
                actions.push(InputAction::Host(HostCommand::ScrollBlock {
                    block_id: bid.clone(),
                    action: ScrollAction::Delta(half),
                }));
                selection_dirty = true;
            }
            KeyCode::Char('g') if !ctrl => {
                *cursor_y = 0;
                *cursor_x = 0;
                actions.push(InputAction::Host(HostCommand::ScrollBlock {
                    block_id: bid.clone(),
                    action: ScrollAction::Top,
                }));
                selection_dirty = true;
            }
            KeyCode::Char('G') if !ctrl => {
                *cursor_y = max_y;
                actions.push(InputAction::Host(HostCommand::ScrollBlock {
                    block_id: bid.clone(),
                    action: ScrollAction::Bottom,
                }));
                selection_dirty = true;
            }
            KeyCode::Char('[') if !ctrl => {
                *cursor_y = 0;
                actions.push(InputAction::Host(HostCommand::ScrollBlock {
                    block_id: bid.clone(),
                    action: ScrollAction::Prompt(-1),
                }));
                selection_dirty = true;
            }
            KeyCode::Char(']') if !ctrl => {
                *cursor_y = 0;
                actions.push(InputAction::Host(HostCommand::ScrollBlock {
                    block_id: bid.clone(),
                    action: ScrollAction::Prompt(1),
                }));
                selection_dirty = true;
            }
            KeyCode::Char('v') if ctrl => {
                if *visual == Some(CopyVisual::Block) {
                    *visual = None;
                    *anchor = None;
                    actions.push(InputAction::Host(HostCommand::ClearSelection {
                        block_id: bid.clone(),
                    }));
                } else {
                    let was_none = visual.is_none();
                    *visual = Some(CopyVisual::Block);
                    anchor.get_or_insert((*cursor_x, *cursor_y));
                    selection_started = was_none;
                    selection_dirty = true;
                }
            }
            KeyCode::Char('v') if !ctrl => {
                if *visual == Some(CopyVisual::Char) {
                    *visual = None;
                    *anchor = None;
                    actions.push(InputAction::Host(HostCommand::ClearSelection {
                        block_id: bid.clone(),
                    }));
                } else {
                    let was_none = visual.is_none();
                    *visual = Some(CopyVisual::Char);
                    anchor.get_or_insert((*cursor_x, *cursor_y));
                    selection_started = was_none;
                    selection_dirty = true;
                }
            }
            KeyCode::Char('V') if !ctrl => {
                if *visual == Some(CopyVisual::Line) {
                    *visual = None;
                    *anchor = None;
                    actions.push(InputAction::Host(HostCommand::ClearSelection {
                        block_id: bid.clone(),
                    }));
                } else {
                    let was_none = visual.is_none();
                    *visual = Some(CopyVisual::Line);
                    anchor.get_or_insert((*cursor_x, *cursor_y));
                    selection_started = was_none;
                    selection_dirty = true;
                }
            }
            KeyCode::Char('/') if !ctrl => {
                *searching = true;
                *search_backward = false;
                search_query.clear();
            }
            KeyCode::Char('?') if !ctrl => {
                *searching = true;
                *search_backward = true;
                search_query.clear();
            }
            KeyCode::Char('n') if !ctrl => {
                actions.push(InputAction::Host(HostCommand::SearchStep {
                    block_id: bid.clone(),
                    older: *search_backward,
                }));
            }
            KeyCode::Char('N') if !ctrl => {
                actions.push(InputAction::Host(HostCommand::SearchStep {
                    block_id: bid.clone(),
                    older: !*search_backward,
                }));
            }
            KeyCode::Char('y') | KeyCode::Enter if !ctrl => {
                let scope = if visual.is_some() {
                    YankScope::Selection
                } else {
                    YankScope::Line(*cursor_y)
                };
                actions.push(InputAction::Host(HostCommand::Yank {
                    block_id: bid.clone(),
                    scope,
                }));
                actions.push(InputAction::Host(HostCommand::ClearSelection {
                    block_id: bid.clone(),
                }));
                actions.push(InputAction::Host(HostCommand::SearchSet {
                    block_id: bid.clone(),
                    needle: None,
                    backward: false,
                }));
                actions.push(InputAction::Host(HostCommand::ScrollBlock {
                    block_id: bid.clone(),
                    action: ScrollAction::Bottom,
                }));
                exit_copy = true;
            }
            KeyCode::Char('Y') if !ctrl => {
                actions.push(InputAction::Host(HostCommand::Yank {
                    block_id: bid.clone(),
                    scope: YankScope::Screen,
                }));
                actions.push(InputAction::Host(HostCommand::ClearSelection {
                    block_id: bid.clone(),
                }));
                actions.push(InputAction::Host(HostCommand::SearchSet {
                    block_id: bid.clone(),
                    needle: None,
                    backward: false,
                }));
                actions.push(InputAction::Host(HostCommand::ScrollBlock {
                    block_id: bid.clone(),
                    action: ScrollAction::Bottom,
                }));
                exit_copy = true;
            }
            KeyCode::Char('A') if !ctrl => {
                actions.push(InputAction::Host(HostCommand::Yank {
                    block_id: bid.clone(),
                    scope: YankScope::Scrollback,
                }));
                actions.push(InputAction::Host(HostCommand::ClearSelection {
                    block_id: bid.clone(),
                }));
                actions.push(InputAction::Host(HostCommand::SearchSet {
                    block_id: bid.clone(),
                    needle: None,
                    backward: false,
                }));
                actions.push(InputAction::Host(HostCommand::ScrollBlock {
                    block_id: bid.clone(),
                    action: ScrollAction::Bottom,
                }));
                exit_copy = true;
            }
            _ => return InputAction::None,
        }

        if selection_dirty
            && !exit_copy
            && let Some(vis) = *visual
        {
            let linewise = vis == CopyVisual::Line;
            let rectangular = vis == CopyVisual::Block;
            if selection_started {
                actions.push(InputAction::Host(HostCommand::StartSelection {
                    block_id: bid,
                    start: (*cursor_x, *cursor_y),
                    linewise,
                    rectangular,
                }));
            } else {
                actions.push(InputAction::Host(HostCommand::UpdateSelection {
                    block_id: bid,
                    end: (*cursor_x, *cursor_y),
                    linewise,
                    rectangular,
                }));
            }
        }

        if exit_copy {
            self.mode = UiMode::Terminal;
        }
        match actions.len() {
            0 => InputAction::ModeChanged,
            1 => actions.pop().unwrap(),
            _ => InputAction::Batch(actions),
        }
    }

    fn handle_help_key(&mut self, event: KeyEvent, snap: &HostSnapshot) -> InputAction {
        let UiMode::Help {
            filter,
            scroll,
            searching,
        } = &mut self.mode
        else {
            return InputAction::None;
        };

        if *searching {
            match event.code {
                KeyCode::Esc => {
                    if !filter.is_empty() {
                        filter.clear();
                        *scroll = 0;
                    } else {
                        *searching = false;
                    }
                }
                KeyCode::Enter => *searching = false,
                KeyCode::Backspace => {
                    filter.pop();
                    *scroll = 0;
                }
                KeyCode::Char('u') if event.modifiers.contains(KeyModifiers::CONTROL) => {
                    filter.clear();
                    *scroll = 0;
                }
                KeyCode::Char(c) if !event.modifiers.contains(KeyModifiers::CONTROL) => {
                    filter.push(c);
                    *scroll = 0;
                }
                _ => {}
            }
            return InputAction::ModeChanged;
        }

        let max_lines = help_line_count(filter, snap);
        match event.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('?') => {
                if !filter.is_empty() && event.code == KeyCode::Esc {
                    filter.clear();
                    *scroll = 0;
                } else {
                    self.mode = UiMode::Terminal;
                }
            }
            KeyCode::Char('/') => {
                *searching = true;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                *scroll = scroll.saturating_add(1).min(max_lines);
            }
            KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
            KeyCode::PageDown => *scroll = scroll.saturating_add(8).min(max_lines),
            KeyCode::PageUp => *scroll = scroll.saturating_sub(8),
            _ => {}
        }
        InputAction::ModeChanged
    }

    fn handle_goto_key(&mut self, event: KeyEvent, snap: &HostSnapshot) -> InputAction {
        let UiMode::Goto {
            query,
            searching,
            filter,
            session_filter,
            selected_block_id,
        } = &mut self.mode
        else {
            return InputAction::None;
        };

        let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
        let entries = filtered_goto_entries(snap, query, *filter, session_filter.as_deref());
        let count = entries.len();
        let cur_idx = resolve_goto_selection(&entries, selected_block_id.as_deref());

        if *searching {
            match event.code {
                KeyCode::Esc => {
                    if !query.is_empty() {
                        query.clear();
                        *selected_block_id = None;
                    } else {
                        *searching = false;
                    }
                }
                KeyCode::Enter => {
                    if let Some(chosen) = entries.get(cur_idx) {
                        let act = InputAction::JumpToHost {
                            host_id: chosen.host_id.clone(),
                            session_id: chosen.session_id.clone(),
                            window_id: chosen.window_id.clone(),
                            block_id: chosen.block_id.clone(),
                        };
                        self.mode = UiMode::Terminal;
                        return act;
                    }
                    *searching = false;
                }
                KeyCode::Up => {
                    if count > 0 {
                        let next = cur_idx.saturating_sub(1);
                        *selected_block_id = Some(entries[next].block_id.clone());
                    }
                }
                KeyCode::Down => {
                    if count > 0 {
                        let next = (cur_idx + 1).min(count - 1);
                        *selected_block_id = Some(entries[next].block_id.clone());
                    }
                }
                KeyCode::Backspace => {
                    query.pop();
                    *selected_block_id = None;
                }
                KeyCode::Char('u') if ctrl => {
                    query.clear();
                    *selected_block_id = None;
                }
                KeyCode::Char(c) if !ctrl => {
                    query.push(c);
                    *selected_block_id = None;
                }
                _ => {}
            }
            return InputAction::ModeChanged;
        }

        match event.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                if !query.is_empty() && event.code == KeyCode::Esc {
                    query.clear();
                    *selected_block_id = None;
                } else {
                    self.mode = UiMode::Terminal;
                }
            }
            KeyCode::Char('/') => {
                *searching = true;
            }
            KeyCode::Enter => {
                if let Some(chosen) = entries.get(cur_idx) {
                    let act = InputAction::JumpToHost {
                        host_id: chosen.host_id.clone(),
                        session_id: chosen.session_id.clone(),
                        window_id: chosen.window_id.clone(),
                        block_id: chosen.block_id.clone(),
                    };
                    self.mode = UiMode::Terminal;
                    return act;
                }
            }
            KeyCode::Char('j') | KeyCode::Down => {
                if count > 0 {
                    let next = (cur_idx + 1).min(count - 1);
                    *selected_block_id = Some(entries[next].block_id.clone());
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                if count > 0 {
                    let next = cur_idx.saturating_sub(1);
                    *selected_block_id = Some(entries[next].block_id.clone());
                }
            }
            KeyCode::PageDown => {
                if count > 0 {
                    let next = (cur_idx + 8).min(count - 1);
                    *selected_block_id = Some(entries[next].block_id.clone());
                }
            }
            KeyCode::PageUp => {
                if count > 0 {
                    let next = cur_idx.saturating_sub(8);
                    *selected_block_id = Some(entries[next].block_id.clone());
                }
            }
            // Left/Right jump to the first row of the previous/next session section without wrapping.
            KeyCode::Left => {
                if let Some(cur) = entries.get(cur_idx) {
                    let cur_sid = &cur.session_id;
                    if let Some(prev_end) = entries[..cur_idx]
                        .iter()
                        .rposition(|e| &e.session_id != cur_sid)
                    {
                        let prev_sid = &entries[prev_end].session_id;
                        let section_start = entries[..=prev_end]
                            .iter()
                            .position(|e| &e.session_id == prev_sid)
                            .unwrap_or(prev_end);
                        *selected_block_id = Some(entries[section_start].block_id.clone());
                    }
                }
            }
            KeyCode::Right => {
                if let Some(cur) = entries.get(cur_idx) {
                    let cur_sid = &cur.session_id;
                    if let Some(rel) = entries[cur_idx + 1..]
                        .iter()
                        .position(|e| &e.session_id != cur_sid)
                    {
                        *selected_block_id = Some(entries[cur_idx + 1 + rel].block_id.clone());
                    }
                }
            }
            // State quick-filters: b/e/w/d/i/a
            KeyCode::Char('b') => {
                *filter = GotoFilter::Blocked;
                *selected_block_id = None;
            }
            KeyCode::Char('e') => {
                *filter = GotoFilter::Error;
                *selected_block_id = None;
            }
            KeyCode::Char('w') => {
                *filter = GotoFilter::Working;
                *selected_block_id = None;
            }
            KeyCode::Char('d') => {
                *filter = GotoFilter::Done;
                *selected_block_id = None;
            }
            KeyCode::Char('i') => {
                *filter = GotoFilter::Idle;
                *selected_block_id = None;
            }
            KeyCode::Char('a') => {
                *filter = GotoFilter::All;
                *selected_block_id = None;
            }
            // `s` cycles session filter (None -> s1 -> s2 -> ... -> None) for >10 sessions.
            KeyCode::Char('s') => {
                let sids: Vec<String> = snap
                    .sessions
                    .iter()
                    .map(|s| s.session_id.clone())
                    .collect();
                *session_filter = match session_filter.as_deref() {
                    None => sids.first().cloned(),
                    Some(cur) => sids
                        .iter()
                        .position(|s| s == cur)
                        .and_then(|pos| sids.get(pos + 1).cloned()),
                };
                *selected_block_id = None;
            }
            _ => {}
        }
        InputAction::ModeChanged
    }

    fn handle_prompt_key(&mut self, event: KeyEvent) -> InputAction {
        let UiMode::Prompt {
            kind,
            input,
            cursor,
        } = &mut self.mode
        else {
            return InputAction::None;
        };

        let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
        let alt = event.modifiers.contains(KeyModifiers::ALT);

        match event.code {
            KeyCode::Esc => {
                self.mode = UiMode::Terminal;
                return InputAction::ModeChanged;
            }
            KeyCode::Enter => {
                let kind = kind.clone();
                let value = input.trim().to_owned();
                self.mode = UiMode::Terminal;
                return match kind {
                    PromptKind::NewSession => InputAction::Host(HostCommand::CreateSession {
                        label: (!value.is_empty()).then_some(value),
                    }),
                    PromptKind::RenameSession {
                        host_id,
                        session_id,
                    } => InputAction::HostTo {
                        host_id,
                        cmd: HostCommand::RenameSession {
                            session_id,
                            label: value,
                        },
                    },
                    PromptKind::RenameWindow { window_id } => {
                        InputAction::Host(HostCommand::RenameWindow {
                            window_id: Some(window_id),
                            label: value,
                        })
                    }
                };
            }
            KeyCode::Left => *cursor = prev_grapheme_boundary(input, *cursor),
            KeyCode::Right => *cursor = next_grapheme_boundary(input, *cursor),
            KeyCode::Home => *cursor = 0,
            KeyCode::End => *cursor = input.len(),
            KeyCode::Backspace => {
                if *cursor > 0 {
                    let prev = prev_grapheme_boundary(input, *cursor);
                    input.drain(prev..*cursor);
                    *cursor = prev;
                }
            }
            KeyCode::Delete => {
                if *cursor < input.len() {
                    let next = next_grapheme_boundary(input, *cursor);
                    input.drain(*cursor..next);
                }
            }
            KeyCode::Char('a') if ctrl => *cursor = 0,
            KeyCode::Char('e') if ctrl => *cursor = input.len(),
            KeyCode::Char('b') if ctrl => *cursor = prev_grapheme_boundary(input, *cursor),
            KeyCode::Char('f') if ctrl => *cursor = next_grapheme_boundary(input, *cursor),
            KeyCode::Char('h') if ctrl => {
                if *cursor > 0 {
                    let prev = prev_grapheme_boundary(input, *cursor);
                    input.drain(prev..*cursor);
                    *cursor = prev;
                }
            }
            KeyCode::Char('d') if ctrl => {
                if *cursor < input.len() {
                    let next = next_grapheme_boundary(input, *cursor);
                    input.drain(*cursor..next);
                }
            }
            KeyCode::Char('u') if ctrl => {
                input.drain(..*cursor);
                *cursor = 0;
            }
            KeyCode::Char('k') if ctrl => {
                input.truncate(*cursor);
            }
            KeyCode::Char('w') if ctrl => {
                let start = prev_word_boundary(input, *cursor);
                input.drain(start..*cursor);
                *cursor = start;
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                let clean = sanitize_label(&c.to_string(), 4);
                if !clean.is_empty() {
                    input.insert_str(*cursor, &clean);
                    *cursor += clean.len();
                }
            }
            _ => {}
        }
        InputAction::ModeChanged
    }

    fn handle_confirm_key(&mut self, event: KeyEvent) -> InputAction {
        let UiMode::Confirm { action, .. } = self.mode.clone() else {
            return InputAction::None;
        };
        match event.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                self.mode = UiMode::Terminal;
                match action {
                    ConfirmAction::CloseBlock { block_id } => {
                        InputAction::Host(HostCommand::CloseBlock {
                            block_id: Some(block_id),
                        })
                    }
                    ConfirmAction::CloseWindow { window_id } => {
                        InputAction::Host(HostCommand::CloseWindow {
                            window_id: Some(window_id),
                        })
                    }
                    ConfirmAction::DestroySession {
                        host_id,
                        session_id,
                    } => InputAction::HostTo {
                        host_id,
                        cmd: HostCommand::DestroySession { session_id },
                    },
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.mode = UiMode::Terminal;
                InputAction::ModeChanged
            }
            _ => InputAction::None,
        }
    }

    fn handle_rex_prompt_key(&mut self, event: KeyEvent, snap: &HostSnapshot) -> InputAction {
        let Some(prompt) = snap.active_prompt.as_ref() else {
            self.mode = UiMode::Terminal;
            return InputAction::ModeChanged;
        };
        let UiMode::RexPrompt {
            host_id,
            call_id,
            input,
            cursor,
            filter,
            selected_idx,
            selected_ids,
            pending,
        } = &mut self.mode
        else {
            return InputAction::None;
        };
        let hid = host_id.clone();
        let cid = call_id.clone();
        let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
        let alt = event.modifiers.contains(KeyModifiers::ALT);

        if event.code == KeyCode::Esc {
            *pending = true;
            return InputAction::HostTo {
                host_id: hid,
                cmd: HostCommand::ReplyPrompt {
                    call_id: cid,
                    answer: RexPromptAnswer::Cancelled,
                },
            };
        }
        if *pending {
            return InputAction::None;
        }

        match &prompt.kind {
            RexPromptKind::Input => {
                match event.code {
                    KeyCode::Enter => {
                        let val = input.clone();
                        *pending = true;
                        return InputAction::HostTo {
                            host_id: hid,
                            cmd: HostCommand::ReplyPrompt {
                                call_id: cid,
                                answer: RexPromptAnswer::Text(val),
                            },
                        };
                    }
                    KeyCode::Left => *cursor = prev_grapheme_boundary(input, *cursor),
                    KeyCode::Right => *cursor = next_grapheme_boundary(input, *cursor),
                    KeyCode::Home => *cursor = 0,
                    KeyCode::End => *cursor = input.len(),
                    KeyCode::Char('a') if ctrl => *cursor = 0,
                    KeyCode::Char('e') if ctrl => *cursor = input.len(),
                    KeyCode::Char('u') if ctrl => {
                        input.drain(..*cursor);
                        *cursor = 0;
                    }
                    KeyCode::Char('w') if ctrl => {
                        let start = prev_word_boundary(input, *cursor);
                        input.drain(start..*cursor);
                        *cursor = start;
                    }
                    KeyCode::Backspace => {
                        if *cursor > 0 {
                            let prev = prev_grapheme_boundary(input, *cursor);
                            input.drain(prev..*cursor);
                            *cursor = prev;
                        }
                    }
                    KeyCode::Delete => {
                        if *cursor < input.len() {
                            let next = next_grapheme_boundary(input, *cursor);
                            input.drain(*cursor..next);
                        }
                    }
                    KeyCode::Char(c) if !ctrl && !alt => {
                        let clean = sanitize_label(&c.to_string(), 4);
                        if !clean.is_empty() {
                            input.insert_str(*cursor, &clean);
                            *cursor += clean.len();
                        }
                    }
                    _ => {}
                }
                InputAction::ModeChanged
            }
            RexPromptKind::Pick {
                multiple,
                allow_other,
                items,
            } => {
                let matches = filtered_rex_prompt_items(items, filter);
                let count = matches.len();
                if count > 0 && *selected_idx >= count {
                    *selected_idx = count - 1;
                }
                match event.code {
                    KeyCode::Enter => {
                        if *multiple {
                            // Preserve original offer order for multi-select IDs.
                            let ordered: Vec<String> = items
                                .iter()
                                .filter(|i| selected_ids.contains(&i.id))
                                .map(|i| i.id.clone())
                                .collect();
                            *pending = true;
                            return InputAction::HostTo {
                                host_id: hid,
                                cmd: HostCommand::ReplyPrompt {
                                    call_id: cid,
                                    answer: RexPromptAnswer::Ids(ordered),
                                },
                            };
                        } else if let Some((_, chosen)) = matches.get(*selected_idx) {
                            let id = chosen.id.clone();
                            *pending = true;
                            return InputAction::HostTo {
                                host_id: hid,
                                cmd: HostCommand::ReplyPrompt {
                                    call_id: cid,
                                    answer: RexPromptAnswer::Ids(vec![id]),
                                },
                            };
                        } else if *allow_other && !filter.trim().is_empty() {
                            let other = filter.trim().to_owned();
                            *pending = true;
                            return InputAction::HostTo {
                                host_id: hid,
                                cmd: HostCommand::ReplyPrompt {
                                    call_id: cid,
                                    answer: RexPromptAnswer::Text(other),
                                },
                            };
                        }
                    }
                    KeyCode::Down => {
                        if count > 0 {
                            *selected_idx = (*selected_idx + 1).min(count - 1);
                        }
                    }
                    KeyCode::Up => {
                        *selected_idx = selected_idx.saturating_sub(1);
                    }
                    KeyCode::Char(' ') if *multiple => {
                        if let Some((_, item)) = matches.get(*selected_idx) {
                            if let Some(pos) = selected_ids.iter().position(|id| id == &item.id) {
                                selected_ids.remove(pos);
                            } else {
                                selected_ids.push(item.id.clone());
                            }
                        }
                    }
                    KeyCode::Backspace => {
                        filter.pop();
                        *selected_idx = 0;
                    }
                    KeyCode::Char('u') if ctrl => {
                        filter.clear();
                        *selected_idx = 0;
                    }
                    KeyCode::Char(c) if !ctrl && !alt => {
                        let clean = sanitize_label(&c.to_string(), 4);
                        if !clean.is_empty() {
                            filter.push_str(&clean);
                            *selected_idx = 0;
                        }
                    }
                    _ => {}
                }
                InputAction::ModeChanged
            }
        }
    }

    fn is_prefix(&self, event: &KeyEvent) -> bool {
        let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
        let alt = event.modifiers.contains(KeyModifiers::ALT);
        let shift = event.modifiers.contains(KeyModifiers::SHIFT);
        let other = KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META;
        if ctrl != self.prefix.ctrl || alt != self.prefix.alt || shift || event.modifiers.intersects(other) {
            return false;
        }
        matches!(event.code, KeyCode::Char(c) if c.to_ascii_lowercase() == self.prefix.ch)
    }
}

/// With kitty `REPORT_ALTERNATE_KEYS`, crossterm replaces a shifted key with its shifted
/// character and clears SHIFT (`ctrl+shift+p` arrives as `Char('P') + CONTROL`). An uppercase
/// ASCII letter can only come from shift, so restore the flag; legacy input already has it.
pub fn restore_shift(mut event: KeyEvent) -> KeyEvent {
    if matches!(event.code, KeyCode::Char(c) if c.is_ascii_uppercase()) {
        event.modifiers |= KeyModifiers::SHIFT;
    }
    event
}

/// Whether `event` (after [`restore_shift`]) is exactly `chord`. All modifiers compare exactly,
/// so legacy `ctrl+letter` bytes (which carry no shift) never match a `ctrl+shift` chord.
pub fn chord_matches(chord: &DirectChord, event: &KeyEvent) -> bool {
    let KeyCode::Char(c) = event.code else {
        return false;
    };
    let m = event.modifiers;
    chord.ctrl == m.contains(KeyModifiers::CONTROL)
        && chord.alt == m.contains(KeyModifiers::ALT)
        && chord.shift == m.contains(KeyModifiers::SHIFT)
        && !m.intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
        && chord.ch == c.to_ascii_lowercase()
}

/// Physical-key identity for press/release pairing: shift may be released before the key, so
/// `!` and `1` (or `P` and `p`) must pair.
fn normalize_key_code(code: KeyCode) -> KeyCode {
    match code {
        KeyCode::Char(c) if c.is_ascii_graphic() => KeyCode::Char(char_to_w3c_code(c).1),
        KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
        other => other,
    }
}

/// Compute grapheme boundaries in `s` using Ghostty's `grapheme_width` (mode 2027).
fn grapheme_boundaries(s: &str) -> Vec<usize> {
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let only_chars: Vec<char> = chars.iter().map(|&(_, c)| c).collect();
    let mut bounds = vec![0usize];
    let mut i = 0;
    while i < only_chars.len() {
        let (consumed, _) = ghostty_vt::unicode::grapheme_width(&only_chars[i..]);
        i += consumed.max(1);
        let byte_pos = chars.get(i).map_or(s.len(), |&(b, _)| b);
        bounds.push(byte_pos);
    }
    bounds
}

fn prev_grapheme_boundary(s: &str, idx: usize) -> usize {
    let bounds = grapheme_boundaries(s);
    bounds
        .iter()
        .copied()
        .rfind(|&b| b < idx.min(s.len()))
        .unwrap_or(0)
}

fn next_grapheme_boundary(s: &str, idx: usize) -> usize {
    let bounds = grapheme_boundaries(s);
    bounds
        .iter()
        .copied()
        .find(|&b| b > idx.min(s.len()))
        .unwrap_or(s.len())
}

fn prev_word_boundary(s: &str, idx: usize) -> usize {
    let prefix = &s[..idx.min(s.len())];
    let trimmed = prefix.trim_end();
    match trimmed.rfind(char::is_whitespace) {
        Some(pos) => pos + trimmed[pos..].chars().next().map_or(1, char::len_utf8),
        None => 0,
    }
}

/// Convert a `crossterm` [`KeyEvent`] into Rex's logical `client.key` payload.
pub fn key_event_to_rex_payload(event: &KeyEvent, kitty_enhanced: bool) -> Option<Value> {
    let action = match event.kind {
        KeyEventKind::Press => "press",
        KeyEventKind::Repeat => "repeat",
        KeyEventKind::Release => {
            if !kitty_enhanced {
                return None;
            }
            "release"
        }
    };

    let mut mods = event.modifiers;
    let mut consumed_shift = false;
    let mut text: Option<String> = None;
    let mut unshifted_codepoint: Option<u32> = None;

    let key_name: String = match event.code {
        KeyCode::Backspace => "backspace".into(),
        KeyCode::Enter => "enter".into(),
        KeyCode::Left => "arrow_left".into(),
        KeyCode::Right => "arrow_right".into(),
        KeyCode::Up => "arrow_up".into(),
        KeyCode::Down => "arrow_down".into(),
        KeyCode::Home => "home".into(),
        KeyCode::End => "end".into(),
        KeyCode::PageUp => "page_up".into(),
        KeyCode::PageDown => "page_down".into(),
        KeyCode::Tab => "tab".into(),
        KeyCode::BackTab => {
            mods |= KeyModifiers::SHIFT;
            "tab".into()
        }
        KeyCode::Delete => "delete".into(),
        KeyCode::Insert => "insert".into(),
        KeyCode::Esc => "escape".into(),
        KeyCode::F(n) if (1..=35).contains(&n) => format!("f{n}"),
        KeyCode::Char(' ') => {
            if !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
                text = Some(" ".into());
            }
            unshifted_codepoint = Some(' ' as u32);
            "space".into()
        }
        KeyCode::Char(c) => {
            let (code, unshifted, shifted_symbol) = char_to_w3c_code(c);
            if shifted_symbol {
                mods |= KeyModifiers::SHIFT;
            }
            unshifted_codepoint = Some(unshifted as u32);
            if !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) {
                text = Some(c.to_string());
                if mods.contains(KeyModifiers::SHIFT) && (c.is_uppercase() || shifted_symbol) {
                    consumed_shift = true;
                }
            }
            code.into()
        }
        _ => return None,
    };

    let mut obj = json!({
        "key": key_name,
        "action": action,
        "composing": false,
    });
    let map = obj.as_object_mut().expect("json object");

    let mods_str = format_mods(mods);
    if !mods_str.is_empty() {
        map.insert("mods".into(), Value::String(mods_str));
    }
    if consumed_shift {
        map.insert("consumed_mods".into(), Value::String("shift".into()));
    }
    if let Some(t) = text {
        map.insert("text".into(), Value::String(t));
    }
    if let Some(cp) = unshifted_codepoint {
        map.insert("unshifted_codepoint".into(), Value::from(cp));
    }
    Some(obj)
}

fn format_mods(mods: KeyModifiers) -> String {
    let mut parts = Vec::new();
    if mods.contains(KeyModifiers::SHIFT) {
        parts.push("shift");
    }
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

fn char_to_w3c_code(c: char) -> (&'static str, char, bool) {
    if c.is_ascii_alphabetic() {
        let lower = c.to_ascii_lowercase();
        let code = match lower {
            'a' => "key_a",
            'b' => "key_b",
            'c' => "key_c",
            'd' => "key_d",
            'e' => "key_e",
            'f' => "key_f",
            'g' => "key_g",
            'h' => "key_h",
            'i' => "key_i",
            'j' => "key_j",
            'k' => "key_k",
            'l' => "key_l",
            'm' => "key_m",
            'n' => "key_n",
            'o' => "key_o",
            'p' => "key_p",
            'q' => "key_q",
            'r' => "key_r",
            's' => "key_s",
            't' => "key_t",
            'u' => "key_u",
            'v' => "key_v",
            'w' => "key_w",
            'x' => "key_x",
            'y' => "key_y",
            'z' => "key_z",
            _ => "unidentified",
        };
        return (code, lower, c.is_ascii_uppercase());
    }
    match c {
        '0' => ("digit_0", '0', false),
        '1' => ("digit_1", '1', false),
        '2' => ("digit_2", '2', false),
        '3' => ("digit_3", '3', false),
        '4' => ("digit_4", '4', false),
        '5' => ("digit_5", '5', false),
        '6' => ("digit_6", '6', false),
        '7' => ("digit_7", '7', false),
        '8' => ("digit_8", '8', false),
        '9' => ("digit_9", '9', false),
        ')' => ("digit_0", '0', true),
        '!' => ("digit_1", '1', true),
        '@' => ("digit_2", '2', true),
        '#' => ("digit_3", '3', true),
        '$' => ("digit_4", '4', true),
        '%' => ("digit_5", '5', true),
        '^' => ("digit_6", '6', true),
        '&' => ("digit_7", '7', true),
        '*' => ("digit_8", '8', true),
        '(' => ("digit_9", '9', true),
        '-' => ("minus", '-', false),
        '_' => ("minus", '-', true),
        '=' => ("equal", '=', false),
        '+' => ("equal", '=', true),
        '[' => ("bracket_left", '[', false),
        '{' => ("bracket_left", '[', true),
        ']' => ("bracket_right", ']', false),
        '}' => ("bracket_right", ']', true),
        '\\' => ("backslash", '\\', false),
        '|' => ("backslash", '\\', true),
        ';' => ("semicolon", ';', false),
        ':' => ("semicolon", ';', true),
        '\'' => ("quote", '\'', false),
        '"' => ("quote", '\'', true),
        '`' => ("backquote", '`', false),
        '~' => ("backquote", '`', true),
        ',' => ("comma", ',', false),
        '<' => ("comma", ',', true),
        '.' => ("period", '.', false),
        '>' => ("period", '.', true),
        '/' => ("slash", '/', false),
        '?' => ("slash", '/', true),
        other => ("unidentified", other, false),
    }
}

fn cell_is_blank(cell: &crate::rex::terminal::Cell) -> bool {
    cell.text.trim().is_empty()
}

fn cell_is_word(cell: &crate::rex::terminal::Cell) -> bool {
    cell.text
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric() || c == '_')
}

fn first_non_blank_col(frame: &crate::rex::terminal::Frame, y: u16) -> u16 {
    let Some(row) = frame.cells.get(usize::from(y)) else {
        return 0;
    };
    row.iter()
        .position(|c| !cell_is_blank(c))
        .unwrap_or(0) as u16
}

fn last_non_blank_col(frame: &crate::rex::terminal::Frame, y: u16) -> u16 {
    let Some(row) = frame.cells.get(usize::from(y)) else {
        return 0;
    };
    row.iter()
        .rposition(|c| !cell_is_blank(c))
        .unwrap_or(0) as u16
}

fn next_word_start(frame: &crate::rex::terminal::Frame, y: u16, x: u16) -> u16 {
    let Some(row) = frame.cells.get(usize::from(y)) else {
        return x;
    };
    if row.is_empty() {
        return 0;
    }
    let mut i = usize::from(x).min(row.len() - 1);
    let start_word = cell_is_word(&row[i]);
    let start_blank = cell_is_blank(&row[i]);
    if !start_blank {
        while i + 1 < row.len()
            && !cell_is_blank(&row[i])
            && cell_is_word(&row[i]) == start_word
        {
            i += 1;
        }
    }
    while i + 1 < row.len() && cell_is_blank(&row[i]) {
        i += 1;
    }
    i as u16
}

fn prev_word_start(frame: &crate::rex::terminal::Frame, y: u16, x: u16) -> u16 {
    let Some(row) = frame.cells.get(usize::from(y)) else {
        return x;
    };
    if row.is_empty() || x == 0 {
        return 0;
    }
    let mut i = usize::from(x).min(row.len() - 1).saturating_sub(1);
    while i > 0 && cell_is_blank(&row[i]) {
        i -= 1;
    }
    let kind = cell_is_word(&row[i]);
    while i > 0 && !cell_is_blank(&row[i - 1]) && cell_is_word(&row[i - 1]) == kind {
        i -= 1;
    }
    i as u16
}

fn next_word_end(frame: &crate::rex::terminal::Frame, y: u16, x: u16) -> u16 {
    let Some(row) = frame.cells.get(usize::from(y)) else {
        return x;
    };
    if row.is_empty() {
        return 0;
    }
    let mut i = (usize::from(x) + 1).min(row.len() - 1);
    while i + 1 < row.len() && cell_is_blank(&row[i]) {
        i += 1;
    }
    let kind = cell_is_word(&row[i]);
    while i + 1 < row.len() && !cell_is_blank(&row[i + 1]) && cell_is_word(&row[i + 1]) == kind {
        i += 1;
    }
    i as u16
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty_snap() -> HostSnapshot {
        HostSnapshot::initial("unix:///tmp/rex.sock".into())
    }

    #[test]
    fn encodes_shifted_letter_with_consumed_mods_and_unshifted_codepoint() {
        let ev = KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT);
        let payload = key_event_to_rex_payload(&ev, false).unwrap();
        assert_eq!(payload["key"], "key_a");
        assert_eq!(payload["mods"], "shift");
        assert_eq!(payload["consumed_mods"], "shift");
        assert_eq!(payload["text"], "A");
        assert_eq!(payload["unshifted_codepoint"], 'a' as u32);
        assert_eq!(payload["composing"], false);
        assert_eq!(payload["action"], "press");
    }

    #[test]
    fn encodes_ctrl_c_without_text() {
        let ev = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        let payload = key_event_to_rex_payload(&ev, false).unwrap();
        assert_eq!(payload["key"], "key_c");
        assert_eq!(payload["mods"], "ctrl");
        assert!(payload.get("text").is_none());
    }

    #[test]
    fn drops_release_when_kitty_not_enhanced() {
        let ev = KeyEvent::new_with_kind(
            KeyCode::Char('a'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert!(key_event_to_rex_payload(&ev, false).is_none());
        let p = key_event_to_rex_payload(&ev, true).unwrap();
        assert_eq!(p["action"], "release");
    }

    #[test]
    fn prefix_repeat_does_not_fire_literal_and_consumed_release_does_not_leak() {
        let snap = empty_snap();
        let mut router = InputRouter::new(
            PrefixKey::parse("ctrl+b").unwrap(),
            "if_running".into(),
            true,
        );
        router.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            false,
            &snap,
        );
        // Holding prefix sends Repeat -> must stay in Prefix mode, not emit SendKey!
        assert!(matches!(
            router.handle_key(
                KeyEvent::new_with_kind(
                    KeyCode::Char('b'),
                    KeyModifiers::CONTROL,
                    KeyEventKind::Repeat,
                ),
                false,
                &snap
            ),
            InputAction::None
        ));
        assert_eq!(*router.mode(), UiMode::Prefix);

        assert!(matches!(
            router.handle_key(
                KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE),
                false,
                &snap
            ),
            InputAction::Host(HostCommand::ToggleZoom { .. })
        ));
        assert!(matches!(
            router.handle_key(
                KeyEvent::new_with_kind(
                    KeyCode::Char('z'),
                    KeyModifiers::NONE,
                    KeyEventKind::Release,
                ),
                false,
                &snap
            ),
            InputAction::None
        ));
    }

    #[test]
    fn prompt_supports_readline_paste_and_grapheme_editing() {
        let snap = empty_snap();
        let mut router = InputRouter::new(
            PrefixKey::parse("ctrl+b").unwrap(),
            "never".into(),
            false,
        );
        router.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            false,
            &snap,
        );
        router.handle_key(
            KeyEvent::new(KeyCode::Char('N'), KeyModifiers::SHIFT),
            false,
            &snap,
        );
        assert!(matches!(
            router.handle_paste("foo\nbar"),
            InputAction::ModeChanged
        ));
        // Insert combining grapheme `e\u{0301}` then backspace should remove the whole grapheme.
        router.handle_paste(" e\u{0301}");
        router.handle_key(
            KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE),
            false,
            &snap,
        );
        match router.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false, &snap) {
            InputAction::Host(HostCommand::CreateSession { label }) => {
                assert_eq!(label.as_deref(), Some("foobar"));
            }
            other => panic!("expected CreateSession, got {other:?}"),
        }
    }

    #[test]
    fn goto_picker_filters_section_jumps_and_emits_jump_to() {
        let mut snap = empty_snap();
        snap.sessions = vec![
            crate::rex::state::SessionItem {
                session_id: "s1".into(),
                label: "work".into(),
                active: true,
                state: crate::rex::activity::ProgramState::Blocked,
                attention_state: Some(crate::rex::activity::ProgramState::Blocked),
                blocked_kind: Some(crate::rex::activity::BlockedKind::Permission),
                progress: None,
                unseen_bell: false,
                attention_count: 1,
            },
            crate::rex::state::SessionItem {
                session_id: "s2".into(),
                label: "side".into(),
                active: false,
                state: crate::rex::activity::ProgramState::Idle,
                attention_state: None,
                blocked_kind: None,
                progress: None,
                unseen_bell: false,
                attention_count: 0,
            },
        ];
        snap.goto_entries = vec![
            GotoEntry {
                host_id: "local".into(),
                host_label: "local".into(),
                session_id: "s1".into(),
                session_label: "work".into(),
                window_id: "w1".into(),
                window_label: "agents".into(),
                block_id: "b1".into(),
                block_label: "claude".into(),
                app_name: Some("claude".into()),
                process_name: None,
                title: None,
                cwd: Some("/repo/a".into()),
                state: crate::rex::activity::ProgramState::Blocked,
                blocked_kind: Some(crate::rex::activity::BlockedKind::Permission),
                status_msg: None,
                unseen_bell: false,
                is_active: true,
            },
            GotoEntry {
                host_id: "local".into(),
                host_label: "local".into(),
                session_id: "s2".into(),
                session_label: "side".into(),
                window_id: "w2".into(),
                window_label: "logs".into(),
                block_id: "b2".into(),
                block_label: "tail".into(),
                app_name: None,
                process_name: Some("tail".into()),
                title: None,
                cwd: Some("/repo/b".into()),
                state: crate::rex::activity::ProgramState::Idle,
                blocked_kind: None,
                status_msg: None,
                unseen_bell: false,
                is_active: false,
            },
        ];

        let mut router =
            InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), "never".into(), false);
        router.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            false,
            &snap,
        );
        router.handle_key(
            KeyEvent::new(KeyCode::Char('g'), KeyModifiers::NONE),
            false,
            &snap,
        );
        // Right jumps to next session section (`s2`, `b2`).
        router.handle_key(
            KeyEvent::new(KeyCode::Right, KeyModifiers::NONE),
            false,
            &snap,
        );
        match router.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false, &snap) {
            InputAction::JumpToHost {
                host_id,
                session_id,
                window_id,
                block_id,
            } => {
                assert_eq!(host_id, "local");
                assert_eq!(session_id, "s2");
                assert_eq!(window_id, "w2");
                assert_eq!(block_id, "b2");
            }
            other => panic!("expected JumpToHost, got {other:?}"),
        }
    }

    #[test]
    fn prefix_q_detaches_and_double_prefix_forwards_literal() {
        let snap = empty_snap();
        let mut router = InputRouter::new(
            PrefixKey::parse("ctrl+b").unwrap(),
            "never".into(),
            false,
        );
        router.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            false,
            &snap,
        );
        assert!(matches!(
            router.handle_key(
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                false,
                &snap
            ),
            InputAction::Detach
        ));

        let mut router = InputRouter::new(
            PrefixKey::parse("ctrl+b").unwrap(),
            "never".into(),
            false,
        );
        router.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            false,
            &snap,
        );
        match router.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            false,
            &snap,
        ) {
            InputAction::SendKey(v) => {
                assert_eq!(v["key"], "key_b");
                assert_eq!(v["mods"], "ctrl");
            }
            other => panic!("expected SendKey, got {other:?}"),
        }
        assert_eq!(*router.mode(), UiMode::Terminal);
    }

    #[test]
    fn navigate_mode_steps_sessions_and_switches_on_enter() {
        let mut snap = empty_snap();
        snap.sessions = vec![
            crate::rex::state::SessionItem {
                session_id: "s1".into(),
                label: "work".into(),
                active: true,
                state: crate::rex::activity::ProgramState::Idle,
                attention_state: None,
                blocked_kind: None,
                progress: None,
                unseen_bell: false,
                attention_count: 0,
            },
            crate::rex::state::SessionItem {
                session_id: "s2".into(),
                label: "side".into(),
                active: false,
                state: crate::rex::activity::ProgramState::Idle,
                attention_state: None,
                blocked_kind: None,
                progress: None,
                unseen_bell: false,
                attention_count: 0,
            },
        ];
        let mut router =
            InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), "never".into(), false);
        router.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL), false, &snap);
        router.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE), false, &snap);
        assert!(matches!(router.mode(), UiMode::Navigate { .. }));
        router.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE), false, &snap);
        match router.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false, &snap) {
            InputAction::SelectHostSession {
                host_id,
                session_id,
            } => {
                assert_eq!(host_id, "local");
                assert_eq!(session_id, "s2");
            }
            other => panic!("expected SelectHostSession(local, s2), got {other:?}"),
        }
        assert_eq!(*router.mode(), UiMode::Terminal);
    }

    #[test]
    fn resize_mode_steps_ratio_5pct_and_1pct_with_shift_and_prefix_o_reverses() {
        let mut snap = empty_snap();
        snap.target = Some(crate::rex::state::ActiveTarget {
            session_id: "s1".into(),
            session_label: "work".into(),
            window_id: "w1".into(),
            window_label: "main".into(),
            block_id: "b1".into(),
            block_label: "sh".into(),
            creator_name: "com.superlogical.terminal".into(),
            is_terminal: true,
            owner: None,
        });
        snap.layout_root = Some(rexrs::api::session::ViewLayoutNode {
            block_id: None,
            split: Some(rexrs::api::session::Split {
                split_id: None,
                direction: SplitDirection::Horizontal,
                ratio: 0.5,
                before: Some(Box::new(rexrs::api::session::ViewLayoutNode {
                    block_id: Some("b1".into()),
                    ..Default::default()
                })),
                after: Some(Box::new(rexrs::api::session::ViewLayoutNode {
                    block_id: Some("b2".into()),
                    ..Default::default()
                })),
            }),
            ..Default::default()
        });

        let mut router =
            InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), "never".into(), false);
        router.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL), false, &snap);
        assert!(matches!(
            router.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE), false, &snap),
            InputAction::Host(HostCommand::FocusHistoryReverse)
        ));

        router.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL), false, &snap);
        router.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE), false, &snap);
        assert_eq!(*router.mode(), UiMode::Resize);

        match router.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE), false, &snap) {
            InputAction::Host(HostCommand::ResizePane { ratio, .. }) => {
                assert!((ratio - 0.55).abs() < 1e-6);
            }
            other => panic!("expected ResizePane 0.55, got {other:?}"),
        }
        match router.handle_key(KeyEvent::new(KeyCode::Char('H'), KeyModifiers::SHIFT), false, &snap) {
            InputAction::Host(HostCommand::ResizePane { ratio, .. }) => {
                assert!((ratio - 0.49).abs() < 1e-6);
            }
            other => panic!("expected ResizePane 0.49, got {other:?}"),
        }
        router.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE), false, &snap);
        assert_eq!(*router.mode(), UiMode::Terminal);
    }

    #[test]
    fn copy_mode_uses_tracked_selection_cleans_up_on_yank_and_defers_prompts() {
        let mut snap = empty_snap();
        snap.target = Some(crate::rex::state::ActiveTarget {
            session_id: "s1".into(),
            session_label: "work".into(),
            window_id: "w1".into(),
            window_label: "main".into(),
            block_id: "b1".into(),
            block_label: "sh".into(),
            creator_name: "com.superlogical.terminal".into(),
            is_terminal: true,
            owner: None,
        });
        let mut router =
            InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), "never".into(), false);
        router.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL), false, &snap);
        router.handle_key(KeyEvent::new(KeyCode::Char('['), KeyModifiers::NONE), false, &snap);
        assert!(matches!(router.mode(), UiMode::Copy { .. }));

        // Prompt arriving during Copy mode must be deferred so live selection isn't clobbered.
        snap.active_prompt = Some(crate::rex::prompt::RexPrompt {
            host_id: "studio".into(),
            call_id: "c1".into(),
            action: None,
            title: "Branch".into(),
            placeholder: None,
            value: Some("feat".into()),
            confirm: None,
            kind: RexPromptKind::Input,
            timeout_ms: 10_000,
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(10),
            rejection: None,
        });
        assert!(!router.sync_rex_prompt(&snap));
        assert!(matches!(router.mode(), UiMode::Copy { .. }));

        // `v` starts a tracked selection; `l` extends it via UpdateSelection.
        assert!(matches!(
            router.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE), false, &snap),
            InputAction::Host(HostCommand::StartSelection { .. })
        ));
        assert!(matches!(
            router.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE), false, &snap),
            InputAction::Host(HostCommand::UpdateSelection { .. })
        ));

        // `Y` exits Copy mode with full cleanup batch (Yank + ClearSelection + SearchSet + ScrollBottom).
        match router.handle_key(KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT), false, &snap) {
            InputAction::Batch(acts) => assert_eq!(acts.len(), 4),
            other => panic!("expected cleanup Batch on Y, got {other:?}"),
        }
        assert_eq!(*router.mode(), UiMode::Terminal);

        // Once back in Terminal mode, deferred remote prompt opens and routes ReplyPrompt via HostTo.
        assert!(router.sync_rex_prompt(&snap));
        assert!(matches!(router.mode(), UiMode::RexPrompt { pending: false, .. }));
        match router.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false, &snap) {
            InputAction::HostTo {
                host_id,
                cmd: HostCommand::ReplyPrompt { call_id, answer },
            } => {
                assert_eq!(host_id, "studio");
                assert_eq!(call_id, "c1");
                assert_eq!(answer, RexPromptAnswer::Text("feat".into()));
            }
            other => panic!("expected HostTo ReplyPrompt, got {other:?}"),
        }
        // Prompt stays open in `pending: true` until server confirms or rejects!
        assert!(matches!(router.mode(), UiMode::RexPrompt { pending: true, .. }));
    }

    /// Kitty alternate-key events (`Char('P') + CONTROL`) must reach chords and panes with SHIFT.
    #[test]
    fn router_restores_shift_for_chords_prefix_and_forwarding() {
        let snap = empty_snap();
        let chord = DirectChord::parse_optional("ctrl+shift+g").unwrap().unwrap();
        let mut router = InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), "never".into(), true)
            .with_direct_chords(vec![(DirectAction::Goto, chord)]);
        let ev = |c, kind| KeyEvent::new_with_kind(KeyCode::Char(c), KeyModifiers::CONTROL, kind);

        assert!(matches!(
            router.handle_key(ev('G', KeyEventKind::Press), false, &snap),
            InputAction::HydrateAllForGoto
        ));
        router.mode = UiMode::Terminal;

        // ctrl+shift+b is not the ctrl+b prefix; it goes to the pane with shift.
        let InputAction::SendKey(p) = router.handle_key(ev('B', KeyEventKind::Press), false, &snap) else {
            panic!("ctrl+shift+b should be forwarded");
        };
        assert_eq!(p["mods"], "shift+ctrl");
        // Release arrives after shift-up as lowercase and still pairs with the forwarded press.
        assert!(matches!(
            router.handle_key(ev('b', KeyEventKind::Release), false, &snap),
            InputAction::SendKey(_)
        ));

        let sup = KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL | KeyModifiers::SUPER);
        assert!(matches!(router.handle_key(sup, false, &snap), InputAction::SendKey(_)));
        assert!(matches!(router.mode(), UiMode::Terminal));
    }

    #[test]
    fn shifted_symbol_release_pairs_with_press() {
        let snap = empty_snap();
        let mut router = InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), "never".into(), true);
        let press = KeyEvent::new_with_kind(KeyCode::Char('!'), KeyModifiers::SHIFT, KeyEventKind::Press);
        let release = KeyEvent::new_with_kind(KeyCode::Char('1'), KeyModifiers::NONE, KeyEventKind::Release);
        assert!(matches!(router.handle_key(press, false, &snap), InputAction::SendKey(_)));
        assert!(matches!(router.handle_key(release, false, &snap), InputAction::SendKey(_)));
    }

    #[test]
    fn direct_chord_consumes_repeat_and_foreign_session_menu_routes_host_to() {
        let snap = empty_snap();
        let chord = DirectChord::parse_optional("ctrl+alt+h").unwrap().unwrap();
        let mut router = InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), "never".into(), true)
            .with_direct_chords(vec![(DirectAction::FocusLeft, chord)]);

        let press = KeyEvent::new_with_kind(
            KeyCode::Char('h'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyEventKind::Press,
        );
        let repeat = KeyEvent::new_with_kind(
            KeyCode::Char('h'),
            KeyModifiers::CONTROL | KeyModifiers::ALT,
            KeyEventKind::Repeat,
        );
        assert!(matches!(
            router.handle_key(press, false, &snap),
            InputAction::FocusDirection(NavDirection::Left)
        ));
        assert!(matches!(
            router.handle_key(repeat, false, &snap),
            InputAction::None
        ));

        router.open_context_menu(
            "Session".into(),
            0,
            0,
            vec![ContextMenuItem {
                label: "Destroy".into(),
                action: ContextMenuAction::DestroySession {
                    host_id: "studio".into(),
                    session_id: "s9".into(),
                    label: "remote".into(),
                },
            }],
        );
        match router.execute_context_menu_index(0, &snap) {
            InputAction::HostTo {
                host_id,
                cmd: HostCommand::DestroySession { session_id },
            } => {
                assert_eq!(host_id, "studio");
                assert_eq!(session_id, "s9");
            }
            other => panic!("expected HostTo DestroySession, got {other:?}"),
        }
    }
}
