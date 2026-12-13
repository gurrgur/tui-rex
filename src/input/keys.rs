use crate::{
    config::PrefixKey,
    rex::{
        activity::{GotoEntry, GotoFilter},
        host::{HostCommand, HostSnapshot},
    },
    ui::{layout::NavDirection, overlays::help_line_count, terminal::sanitize_label},
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use rexrs::api::{Direction as SplitDirection, Side};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
    NewSession,
    RenameSession { session_id: String },
    RenameWindow { window_id: String },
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
    CloseBlock { block_id: String },
    CloseWindow { window_id: String },
    DestroySession { session_id: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiMode {
    Terminal,
    Prefix,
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
}

impl UiMode {
    pub fn is_overlay(&self) -> bool {
        matches!(
            self,
            Self::Help { .. } | Self::Goto { .. } | Self::Prompt { .. } | Self::Confirm { .. }
        )
    }

    pub fn chip_label(&self) -> Option<&'static str> {
        match self {
            Self::Prefix => Some("PREFIX"),
            Self::Help { .. } => Some("HELP"),
            Self::Goto { .. } => Some("GOTO"),
            Self::Prompt { .. } => Some("PROMPT"),
            Self::Confirm { .. } => Some("CONFIRM"),
            Self::Terminal => None,
        }
    }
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
    /// Execute a host control/layout command.
    Host(HostCommand),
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
            close_confirm,
            mode: UiMode::Terminal,
            kitty_enhanced,
            forwarded_presses: HashSet::new(),
        }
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

    pub fn close_overlay(&mut self) {
        if self.mode.is_overlay() {
            self.mode = UiMode::Terminal;
        }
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
            match event.code {
                KeyCode::Char('r') | KeyCode::Char('R') => return InputAction::Retry,
                KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                    return InputAction::Detach;
                }
                _ => {}
            }
        }

        match self.mode.clone() {
            UiMode::Terminal => self.handle_terminal_key(event, norm_code),
            UiMode::Prefix => self.handle_prefix_key(event, norm_code, snap),
            UiMode::Help { .. } => self.handle_help_key(event, snap),
            UiMode::Goto { .. } => self.handle_goto_key(event, snap),
            UiMode::Prompt { .. } => self.handle_prompt_key(event),
            UiMode::Confirm { .. } => self.handle_confirm_key(event),
        }
    }

    fn handle_terminal_key(&mut self, event: KeyEvent, norm_code: KeyCode) -> InputAction {
        if self.is_prefix(&event) {
            if event.kind == KeyEventKind::Repeat {
                return InputAction::None;
            }
            self.mode = UiMode::Prefix;
            return InputAction::ModeChanged;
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
            }),
            KeyCode::Char('-') if no_ctrl_alt => InputAction::Host(HostCommand::Split {
                direction: SplitDirection::Vertical,
                side: Side::After,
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
                InputAction::Host(HostCommand::HydrateAllForGoto)
            }
            KeyCode::Char('a') if no_ctrl_alt => InputAction::Host(HostCommand::JumpNextAttention),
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
                        kind: PromptKind::RenameSession { session_id: sid },
                        input: cur,
                        cursor: len,
                    };
                }
                InputAction::ModeChanged
            }
            KeyCode::Char('D') if no_ctrl_alt => {
                if let Some(active) = snap.sessions.iter().find(|s| s.active) {
                    if self.close_confirm == "never" {
                        return InputAction::Host(HostCommand::DestroySession {
                            session_id: active.session_id.clone(),
                        });
                    }
                    let clean = sanitize_label(&active.label, 48);
                    self.mode = UiMode::Confirm {
                        action: ConfirmAction::DestroySession {
                            session_id: active.session_id.clone(),
                        },
                        message: format!(
                            "Destroy session `{clean}` and all its tabs? (y/Enter to confirm, n/Esc to cancel)"
                        ),
                    };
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
                        let cmd = HostCommand::JumpTo {
                            session_id: chosen.session_id.clone(),
                            window_id: chosen.window_id.clone(),
                            block_id: chosen.block_id.clone(),
                        };
                        self.mode = UiMode::Terminal;
                        return InputAction::Host(cmd);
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
                    let cmd = HostCommand::JumpTo {
                        session_id: chosen.session_id.clone(),
                        window_id: chosen.window_id.clone(),
                        block_id: chosen.block_id.clone(),
                    };
                    self.mode = UiMode::Terminal;
                    return InputAction::Host(cmd);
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
                let cmd = match kind {
                    PromptKind::NewSession => HostCommand::CreateSession {
                        label: (!value.is_empty()).then_some(value),
                    },
                    PromptKind::RenameSession { session_id } => HostCommand::RenameSession {
                        session_id,
                        label: value,
                    },
                    PromptKind::RenameWindow { window_id } => HostCommand::RenameWindow {
                        window_id: Some(window_id),
                        label: value,
                    },
                };
                return InputAction::Host(cmd);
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
                let cmd = match action {
                    ConfirmAction::CloseBlock { block_id } => HostCommand::CloseBlock {
                        block_id: Some(block_id),
                    },
                    ConfirmAction::CloseWindow { window_id } => HostCommand::CloseWindow {
                        window_id: Some(window_id),
                    },
                    ConfirmAction::DestroySession { session_id } => {
                        HostCommand::DestroySession { session_id }
                    }
                };
                InputAction::Host(cmd)
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.mode = UiMode::Terminal;
                InputAction::ModeChanged
            }
            _ => InputAction::None,
        }
    }

    fn is_prefix(&self, event: &KeyEvent) -> bool {
        let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
        let alt = event.modifiers.contains(KeyModifiers::ALT);
        if ctrl != self.prefix.ctrl || alt != self.prefix.alt {
            return false;
        }
        matches!(event.code, KeyCode::Char(c) if c.to_ascii_lowercase() == self.prefix.ch)
    }
}

fn normalize_key_code(code: KeyCode) -> KeyCode {
    match code {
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
            InputAction::Host(HostCommand::JumpTo {
                session_id,
                window_id,
                block_id,
            }) => {
                assert_eq!(session_id, "s2");
                assert_eq!(window_id, "w2");
                assert_eq!(block_id, "b2");
            }
            other => panic!("expected JumpTo, got {other:?}"),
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
}
