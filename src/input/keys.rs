use crate::{
    commands::{Command, Target, resolve_block, resolve_window, target_exists},
    input::keymap::Keymap,
    input::{
        palette::{self, Dest, PaletteEntry},
        settings::{Part, SettingsContext, SettingsDialog, SettingsRequest},
    },
    rex::{
        activity::GotoFilter,
        host::{HostCommand, HostSnapshot, ScrollAction, YankScope},
        prompt::{RexPromptAnswer, RexPromptItem, RexPromptKind},
    },
    settings::Setting,
    ui::{
        layout::{NavDirection, find_resize_border},
        terminal::sanitize_label,
    },
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use rexrs::api::{Direction as SplitDirection, Side};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

/// How long a confirmation ignores accept keys after opening.
const CONFIRM_ARM_DELAY: Duration = Duration::from_millis(200);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
    /// `host_id: None` = the active host.
    NewSession {
        host_id: Option<String>,
    },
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
            Self::NewSession { .. } => "New Session (optional label)",
            Self::RenameSession { .. } => "Rename Session",
            Self::RenameWindow { .. } => "Rename Tab (blank: auto)",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfirmAction {
    CloseBlock { block_id: String },
    CloseWindow { window_id: String },
    DestroySession { host_id: String, session_id: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CopyVisual {
    Char,
    Line,
    Block,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextMenuItem {
    pub label: String,
    pub cmd: Command,
    /// Captured when the menu opened, so the row acts on what was clicked.
    pub target: Target,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiMode {
    Terminal,
    /// `pane.send_next_key`: the next key goes to the pane even if it is a bound chord.
    SendNextKey,
    /// Keyboard split-border resize mode ("Resize Pane…").
    Resize,
    /// Copy / Yank / Scrollback mode.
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
        /// First visible row (synced from the last rendered frame).
        scroll: usize,
    },
    /// Command palette: `>` commands, goto panes, or a destination picker.
    Palette {
        query: String,
        filter: GotoFilter,
        /// Stable `PaletteEntry::key` of the highlighted row; `None` = first row.
        selected: Option<String>,
        /// First visible display row (synced from renderer when `follow_selection` is true, or
        /// controlled directly by wheel/scrollbar scrolling when false).
        scroll: usize,
        /// When true, the renderer scrolls minimally to keep `selected` visible.
        follow_selection: bool,
        dest: Option<Dest>,
    },
    Settings(Box<SettingsDialog>),
    Prompt {
        kind: PromptKind,
        input: String,
        /// Byte offset in `input`, always on a UTF-8 grapheme boundary.
        cursor: usize,
    },
    Confirm {
        action: ConfirmAction,
        message: String,
        /// Accepting needs a fresh key press after this instant (held Enter must not confirm).
        opened_at: Instant,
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
                | Self::Palette { .. }
                | Self::Settings(_)
                | Self::Prompt { .. }
                | Self::Confirm { .. }
                | Self::RexPrompt { .. }
        )
    }

    /// Dialogs with a list that the wheel and a scrollbar move.
    pub fn has_scroll_list(&self) -> bool {
        matches!(self, Self::Palette { .. } | Self::Settings(_))
    }

    pub fn chip_label(&self) -> Option<&'static str> {
        match self {
            Self::SendNextKey => Some("NEXT KEY → PANE"),
            Self::Resize => Some("RESIZE"),
            Self::Copy { .. } => Some("COPY"),
            Self::ContextMenu { .. } => Some("MENU"),
            Self::Palette { .. } => Some("PALETTE"),
            Self::Settings(_) => Some("SETTINGS"),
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

#[derive(Clone, Debug)]
pub enum InputAction {
    None,
    /// Send logical key JSON to the active terminal block via `client.key`.
    SendKey(Value),
    /// Mode or overlay state changed (requires redraw).
    ModeChanged,
    /// Toggle left workspace sidebar visibility.
    ToggleSidebar,
    /// Collapse / expand the sidebar's agents list.
    ToggleAgents,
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
    /// Swap `block_id` (or the focused pane) with its neighbor in `dir` (resolved via ComputedLayout).
    SwapDirection {
        block_id: Option<String>,
        dir: NavDirection,
    },
    /// Detach and exit `tui-rex` cleanly.
    Detach,
    /// Retry connecting or restarting errored streams.
    Retry,
}

pub struct InputRouter {
    keymap: Keymap,
    close_confirm: String,
    settings: SettingsContext,
    settings_request: Option<SettingsRequest>,
    mode: UiMode,
    kitty_enhanced: bool,
    /// Normalized keys whose press was forwarded to the pane; prevents leaking Release events for
    /// keys consumed by bound chords or overlays.
    forwarded_presses: HashSet<KeyCode>,
}

impl InputRouter {
    pub fn new(close_confirm: String, kitty_enhanced: bool) -> Self {
        Self {
            keymap: Keymap::default(),
            close_confirm,
            settings: SettingsContext::default(),
            settings_request: None,
            mode: UiMode::Terminal,
            kitty_enhanced,
            forwarded_presses: HashSet::new(),
        }
    }

    pub fn with_keymap(mut self, keymap: Keymap) -> Self {
        self.keymap = keymap;
        self
    }

    pub fn mode(&self) -> &UiMode {
        &self.mode
    }

    /// Take over changed settings; an open dialog shows them.
    pub fn set_settings(&mut self, context: SettingsContext) {
        self.close_confirm
            .clone_from(&context.config.ui.close_confirm);
        if let UiMode::Settings(dialog) = &mut self.mode {
            dialog.context = context.clone();
        }
        self.settings = context;
    }

    /// The open settings dialog.
    pub fn settings_dialog(&mut self) -> Option<&mut SettingsDialog> {
        match &mut self.mode {
            UiMode::Settings(dialog) => Some(dialog),
            _ => None,
        }
    }

    /// What the settings dialog wants done since the last call.
    pub fn take_settings_request(&mut self) -> Option<SettingsRequest> {
        self.settings_request.take()
    }

    pub fn open_settings(&mut self) -> InputAction {
        self.mode = UiMode::Settings(Box::new(SettingsDialog::new(self.settings.clone())));
        InputAction::ModeChanged
    }

    pub fn click_setting(&mut self, setting: Setting, part: Part) {
        if let UiMode::Settings(dialog) = &mut self.mode {
            self.settings_request = dialog.click(setting, part);
        }
    }

    fn handle_settings_key(&mut self, event: KeyEvent) -> InputAction {
        let UiMode::Settings(dialog) = &mut self.mode else {
            return InputAction::None;
        };
        let toggles = self.keymap.lookup(&event) == Some(Command::ViewSettings);
        if toggles || (event.code == KeyCode::Esc && dialog.editing.is_none()) {
            self.mode = UiMode::Terminal;
        } else {
            self.settings_request = dialog.handle_key(event);
        }
        InputAction::ModeChanged
    }

    fn list_scroll_mut(&mut self) -> Option<(&mut usize, &mut bool)> {
        match &mut self.mode {
            UiMode::Palette {
                scroll,
                follow_selection,
                ..
            } => Some((scroll, follow_selection)),
            UiMode::Settings(d) => Some((&mut d.scroll, &mut d.follow_selection)),
            _ => None,
        }
    }

    /// Scroll the open list by `delta` rows without moving the selection.
    pub fn scroll_list(&mut self, delta: isize, max_scroll: usize) -> bool {
        let Some((scroll, _)) = self.list_scroll_mut() else {
            return false;
        };
        let top = scroll.saturating_add_signed(delta);
        self.set_list_scroll(top, max_scroll)
    }

    /// Jump the open list to `top` without moving the selection (scrollbar click/drag).
    pub fn set_list_scroll(&mut self, top: usize, max_scroll: usize) -> bool {
        let Some((scroll, follow_selection)) = self.list_scroll_mut() else {
            return false;
        };
        let next = top.min(max_scroll);
        if next == *scroll {
            return false;
        }
        *scroll = next;
        *follow_selection = false;
        true
    }

    /// Run the palette row with `key` (mouse click).
    pub fn execute_palette_key(&mut self, key: &str, snap: &HostSnapshot) -> InputAction {
        let UiMode::Palette {
            query,
            filter,
            dest,
            ..
        } = &self.mode
        else {
            return InputAction::None;
        };
        let entry = palette::entries(query, *filter, dest.as_ref(), snap)
            .into_iter()
            .find(|e| e.key() == key);
        self.mode = UiMode::Terminal;
        match entry {
            Some(e) => self.run_palette_entry(e, snap),
            None => InputAction::ModeChanged,
        }
    }

    pub fn hover_palette_key(&mut self, key: &str) -> bool {
        if let UiMode::Palette { selected, .. } = &mut self.mode
            && selected.as_deref() != Some(key)
        {
            *selected = Some(key.to_owned());
            return true;
        }
        false
    }

    fn run_palette_entry(&mut self, entry: PaletteEntry, snap: &HostSnapshot) -> InputAction {
        match entry {
            PaletteEntry::Command { cmd, .. } => self.run_command(cmd, &Target::Focused, snap),
            PaletteEntry::Goto(e) => InputAction::JumpToHost {
                host_id: e.host_id,
                session_id: e.session_id,
                window_id: e.window_id,
                block_id: e.block_id,
            },
            PaletteEntry::Destination { action, .. } => InputAction::Host(action),
            PaletteEntry::Session {
                host_id,
                session_id,
                ..
            } => InputAction::SelectHostSession {
                host_id,
                session_id,
            },
        }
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
    /// `rex.ui` prompt arrives while in Terminal mode (deferred during Copy or other modals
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
            (UiMode::Terminal, Some(prompt)) => {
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
            scroll: 0,
        };
    }

    /// The pane selected in "Go to Pane", as `(host, session, block)`, unless it is already on
    /// screen and so has a live frame.
    pub fn wanted_preview(&self, snap: &HostSnapshot) -> Option<(String, String, String)> {
        let UiMode::Palette {
            query,
            filter,
            selected,
            dest: None,
            ..
        } = &self.mode
        else {
            return None;
        };
        let mut entries = palette::entries(query, *filter, None, snap);
        if entries.is_empty() {
            return None;
        }
        let idx = palette::selected_index(&entries, selected.as_deref());
        match entries.swap_remove(idx) {
            palette::PaletteEntry::Goto(e) if !snap.frames.contains_key(&e.block_id) => {
                Some((e.host_id, e.session_id, e.block_id))
            }
            _ => None,
        }
    }

    /// Adopt the scroll offset the renderer last used, so selection changes scroll minimally.
    pub fn sync_overlay_scroll(&mut self, top: usize) {
        match &mut self.mode {
            UiMode::Palette {
                scroll,
                follow_selection: true,
                ..
            }
            | UiMode::ContextMenu { scroll, .. } => *scroll = top,
            UiMode::Settings(d) if d.follow_selection => d.scroll = top,
            _ => {}
        }
    }

    pub fn scroll_context_menu(&mut self, delta: isize) -> bool {
        if let UiMode::ContextMenu {
            items, selected, ..
        } = &mut self.mode
            && !items.is_empty()
        {
            let next = (*selected as isize + delta).clamp(0, items.len() as isize - 1) as usize;
            if next != *selected {
                *selected = next;
                return true;
            }
        }
        false
    }

    /// New-session prompt for `host_id` (`None` = active host), from the sidebar `+` buttons.
    pub fn open_new_session(&mut self, host_id: Option<String>) -> InputAction {
        self.open_prompt(PromptKind::NewSession { host_id }, "")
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

    pub fn execute_context_menu_index(&mut self, index: usize, snap: &HostSnapshot) -> InputAction {
        let item = match &self.mode {
            UiMode::ContextMenu { items, .. } => items.get(index).cloned(),
            _ => None,
        };
        self.mode = UiMode::Terminal;
        match item {
            Some(item) => self.run_command(item.cmd, &item.target, snap),
            None => InputAction::ModeChanged,
        }
    }

    fn open_palette(&mut self, query: &str, dest: Option<Dest>) -> InputAction {
        self.mode = UiMode::Palette {
            query: query.to_owned(),
            filter: GotoFilter::All,
            selected: None,
            scroll: 0,
            follow_selection: true,
            dest,
        };
        InputAction::HydrateAllForGoto
    }

    fn open_prompt(&mut self, kind: PromptKind, initial: &str) -> InputAction {
        let input = sanitize_label(initial, 128);
        let cursor = input.len();
        self.mode = UiMode::Prompt {
            kind,
            input,
            cursor,
        };
        InputAction::ModeChanged
    }

    /// Execute a registry command on `target`. Commands whose target vanished
    /// do nothing.
    pub fn run_command(
        &mut self,
        cmd: Command,
        target: &Target,
        snap: &HostSnapshot,
    ) -> InputAction {
        if !target_exists(target, snap) {
            return InputAction::ModeChanged;
        }
        let block = resolve_block(target, snap).map(str::to_owned);
        let explicit_block = match target {
            Target::Block { block_id, .. } => Some(block_id.clone()),
            _ => None,
        };
        let block_label = match target {
            Target::Block { label, .. } => Some(label.clone()),
            _ => snap.target.as_ref().map(|t| t.block_label.clone()),
        };
        let window = resolve_window(target, snap).map(str::to_owned);
        let window_pos = window
            .as_deref()
            .and_then(|w| snap.windows.iter().position(|t| t.window_id == w));
        let split = |direction| {
            InputAction::Host(HostCommand::Split {
                direction,
                side: Side::After,
                anchor_block_id: explicit_block.clone(),
            })
        };
        match cmd {
            Command::PaletteCommands => {
                let query = match target {
                    Target::Focused => ">",
                    Target::Block { .. } => ">pane ",
                    Target::Window { .. } => ">tab ",
                    Target::Session { .. } => ">session ",
                };
                self.open_palette(query, None)
            }
            Command::PaletteGoto => self.open_palette("", None),
            Command::PaneMoveTo => match block {
                Some(block_id) => self.open_palette("", Some(Dest::PaneToTab { block_id })),
                None => InputAction::ModeChanged,
            },
            Command::TabMoveToSession => match window {
                Some(window_id) => self.open_palette("", Some(Dest::TabToSession { window_id })),
                None => InputAction::ModeChanged,
            },
            Command::PaneSplitRight => split(SplitDirection::Horizontal),
            Command::PaneSplitDown => split(SplitDirection::Vertical),
            Command::PaneClose => match block {
                Some(b) => {
                    self.request_close_block(b, block_label.as_deref().unwrap_or("pane"), snap)
                }
                None => InputAction::ModeChanged,
            },
            Command::PaneToggleZoom => InputAction::Host(HostCommand::ToggleZoom {
                block_id: explicit_block,
            }),
            Command::PaneFloat => {
                let Some(b) = block else {
                    return InputAction::ModeChanged;
                };
                match snap.panes.get(&b).and_then(|p| p.floating_layer_id.clone()) {
                    Some(layer_id) => InputAction::Host(HostCommand::SetLayerState {
                        layer_id,
                        minimized: true,
                        focus: false,
                    }),
                    None => InputAction::Host(HostCommand::FloatBlock { block_id: b }),
                }
            }
            Command::PaneFocus(dir) => InputAction::FocusDirection(dir),
            Command::PaneSwap(dir) => InputAction::SwapDirection {
                block_id: explicit_block,
                dir,
            },
            Command::PaneResize => {
                self.mode = UiMode::Resize;
                InputAction::ModeChanged
            }
            Command::PaneSendNextKey => {
                self.mode = UiMode::SendNextKey;
                InputAction::ModeChanged
            }
            Command::PaneCopyMode => {
                if let Some(b) = block
                    && cmd.enabled(target, snap)
                {
                    self.enter_copy_mode(b, snap);
                }
                InputAction::ModeChanged
            }
            Command::PaneYankScreen => match block {
                Some(block_id) => InputAction::Host(HostCommand::Yank {
                    block_id,
                    scope: YankScope::Screen,
                }),
                None => InputAction::ModeChanged,
            },
            Command::PaneDisown => match block {
                Some(block_id) => InputAction::Host(HostCommand::DisownBlock { block_id }),
                None => InputAction::ModeChanged,
            },
            Command::PaneUndoClose => InputAction::Host(HostCommand::UndoClose),
            Command::PaneNextAttention => InputAction::JumpNextAttention,
            Command::PaneFocusBack => InputAction::Host(HostCommand::FocusHistoryReverse),
            Command::TabNew => match target {
                Target::Session {
                    host_id,
                    session_id,
                    ..
                } => InputAction::HostTo {
                    host_id: host_id.clone(),
                    cmd: HostCommand::NewWindowInSession {
                        session_id: session_id.clone(),
                    },
                },
                _ => InputAction::Host(HostCommand::NewWindow),
            },
            Command::TabClose => match (window, window_pos) {
                (Some(w), Some(pos)) => {
                    let label = snap.windows[pos].label.clone();
                    self.request_close_window(w, &label, snap)
                }
                _ => InputAction::ModeChanged,
            },
            Command::TabRename => match (window, window_pos) {
                (Some(window_id), Some(pos)) => {
                    let tab = &snap.windows[pos];
                    let label = if tab.named { &tab.label } else { "" };
                    self.open_prompt(PromptKind::RenameWindow { window_id }, label)
                }
                _ => InputAction::ModeChanged,
            },
            Command::TabNext => InputAction::Host(HostCommand::NextWindow),
            Command::TabPrev => InputAction::Host(HostCommand::PrevWindow),
            Command::TabLast => InputAction::Host(HostCommand::LastWindow),
            Command::TabSelect(n) => {
                InputAction::Host(HostCommand::SelectWindowIndex(usize::from(n.max(1) - 1)))
            }
            Command::TabMoveLeft | Command::TabMoveRight => {
                let (Some(window_id), Some(pos)) = (window, window_pos) else {
                    return InputAction::ModeChanged;
                };
                let before = if cmd == Command::TabMoveLeft {
                    if pos == 0 {
                        return InputAction::ModeChanged;
                    }
                    snap.windows.get(pos - 1)
                } else {
                    if pos + 1 >= snap.windows.len() {
                        return InputAction::ModeChanged;
                    }
                    snap.windows.get(pos + 2)
                };
                InputAction::Host(HostCommand::MoveWindow {
                    window_id,
                    before_window_id: before.map(|w| w.window_id.clone()),
                })
            }
            Command::SessionNew => {
                let host_id = match target {
                    Target::Session { host_id, .. } => Some(host_id.clone()),
                    _ => None,
                };
                self.open_prompt(PromptKind::NewSession { host_id }, "")
            }
            Command::SessionRename | Command::SessionDestroy => {
                let (host_id, session_id, label, raw) = match target {
                    Target::Session {
                        host_id,
                        session_id,
                        label,
                    } => (
                        host_id.clone(),
                        session_id.clone(),
                        label.clone(),
                        label.clone(),
                    ),
                    _ => match snap.sessions.iter().find(|s| s.active) {
                        // Pre-fill only an actual server label (never a short ID).
                        Some(s) => (
                            snap.host_id.clone(),
                            s.session_id.clone(),
                            s.label.clone(),
                            snap.active_session_raw_label.clone().unwrap_or_default(),
                        ),
                        None => return InputAction::ModeChanged,
                    },
                };
                if cmd == Command::SessionRename {
                    self.open_prompt(
                        PromptKind::RenameSession {
                            host_id,
                            session_id,
                        },
                        &raw,
                    )
                } else {
                    self.request_destroy_session(host_id, session_id, &label)
                }
            }
            Command::ViewToggleSidebar => InputAction::ToggleSidebar,
            Command::ViewToggleAgents => InputAction::ToggleAgents,
            Command::ViewSettings => self.open_settings(),
            Command::HostRetry => InputAction::Retry,
            Command::HostDetach => InputAction::Detach,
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
                    || snap.frames.get(bid).is_some_and(|f| f.exit_code.is_some())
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
            opened_at: Instant::now(),
            message: format!("Close tab `{clean}` and all its panes?"),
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
            opened_at: Instant::now(),
            message: format!("Destroy session `{clean}` and all its tabs?"),
        };
        InputAction::ModeChanged
    }

    /// Handle pasted text according to active mode: Terminal forwards paste to Rex; Prompt inserts
    /// single-line sanitized text at cursor; the palette appends to its query.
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
            UiMode::Settings(dialog) => {
                dialog.paste(text);
                InputAction::ModeChanged
            }
            UiMode::Palette {
                query, selected, ..
            } => {
                let clean = sanitize_label(text, 64);
                if clean.is_empty() {
                    return InputAction::None;
                }
                query.push_str(&clean);
                *selected = None;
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
        if self.close_confirm == "never" || (self.close_confirm == "if_running" && idle_or_exited) {
            return InputAction::Host(HostCommand::CloseBlock {
                block_id: Some(block_id),
            });
        }
        let clean = sanitize_label(label, 48);
        self.mode = UiMode::Confirm {
            action: ConfirmAction::CloseBlock { block_id },
            opened_at: Instant::now(),
            message: format!("Close pane `{clean}`?"),
        };
        InputAction::ModeChanged
    }

    pub fn handle_key(
        &mut self,
        event: KeyEvent,
        no_workspace: bool,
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

        // A held Enter must not accept the overlay that the previous Enter opened.
        if event.kind == KeyEventKind::Repeat
            && event.code == KeyCode::Enter
            && self.mode.is_overlay()
        {
            return InputAction::None;
        }

        if no_workspace && !self.mode.is_overlay() {
            let on_remote = snap.on_remote_host();
            match event.code {
                KeyCode::Char('r') | KeyCode::Char('R') => return InputAction::Retry,
                // A wrong server address is fixed there.
                KeyCode::Char('s') | KeyCode::Char('S') => return self.open_settings(),
                KeyCode::Esc if on_remote => return InputAction::ReturnToPrimaryHost,
                KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc if !on_remote => {
                    return InputAction::Detach;
                }
                _ => {}
            }
        }

        match self.mode.clone() {
            UiMode::Terminal => self.handle_terminal_key(event, norm_code, snap),
            UiMode::SendNextKey => match self.handle_terminal_key(event, norm_code, snap) {
                // Redraw so the NEXT KEY chip disappears.
                act @ InputAction::SendKey(_) => {
                    InputAction::Batch(vec![InputAction::ModeChanged, act])
                }
                act => act,
            },
            UiMode::Resize => self.handle_resize_key(event, snap),
            UiMode::Copy { .. } => self.handle_copy_key(event, snap),
            UiMode::ContextMenu { .. } => self.handle_context_menu_key(event, snap),
            UiMode::Palette { .. } => self.handle_palette_key(event, snap),
            UiMode::Settings(_) => self.handle_settings_key(event),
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
        let send_next = self.mode == UiMode::SendNextKey;
        if send_next {
            // Wait for a fresh, forwardable press (a held Enter from the palette must not count).
            if event.kind != KeyEventKind::Press {
                return InputAction::None;
            }
            if key_event_to_rex_payload(&event, self.kitty_enhanced).is_some() {
                self.mode = UiMode::Terminal;
            }
        } else if let Some(cmd) = self.keymap.lookup(&event) {
            // Consume Repeat events for bound chords so held chords never leak unmatched
            // `action:"repeat"` keystrokes into the active pane.
            if event.kind == KeyEventKind::Repeat {
                return InputAction::None;
            }
            return self.run_command(cmd, &Target::Focused, snap);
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

    fn handle_palette_key(&mut self, event: KeyEvent, snap: &HostSnapshot) -> InputAction {
        let UiMode::Palette {
            query,
            filter,
            selected,
            scroll,
            follow_selection,
            dest,
        } = &mut self.mode
        else {
            return InputAction::None;
        };
        let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
        let alt = event.modifiers.contains(KeyModifiers::ALT);
        let entries = palette::entries(query, *filter, dest.as_ref(), snap);
        let cur = palette::selected_index(&entries, selected.as_deref());
        let mut select = |idx: usize| {
            *follow_selection = true;
            if let Some(e) = entries.get(idx) {
                *selected = Some(e.key());
            }
        };
        match event.code {
            KeyCode::Esc => {
                self.mode = UiMode::Terminal;
            }
            KeyCode::Enter => {
                let Some(entry) = entries.into_iter().nth(cur) else {
                    return InputAction::ModeChanged;
                };
                self.mode = UiMode::Terminal;
                return match self.run_palette_entry(entry, snap) {
                    InputAction::None => InputAction::ModeChanged,
                    act => act,
                };
            }
            KeyCode::Up => select(cur.saturating_sub(1)),
            KeyCode::Down => select((cur + 1).min(entries.len().saturating_sub(1))),
            KeyCode::PageUp => select(cur.saturating_sub(8)),
            KeyCode::PageDown => select((cur + 8).min(entries.len().saturating_sub(1))),
            KeyCode::Char('p') if ctrl => select(cur.saturating_sub(1)),
            KeyCode::Char('n') if ctrl => select((cur + 1).min(entries.len().saturating_sub(1))),
            // Goto view: Tab cycles the agent-state filter.
            KeyCode::Tab if dest.is_none() && !query.starts_with('>') => {
                *filter = filter.next();
                *selected = None;
                *scroll = 0;
                *follow_selection = true;
            }
            KeyCode::Backspace => {
                query.pop();
                *selected = None;
                *scroll = 0;
                *follow_selection = true;
            }
            KeyCode::Char('u') if ctrl => {
                query.clear();
                *selected = None;
                *scroll = 0;
                *follow_selection = true;
            }
            KeyCode::Char(c) if !ctrl && !alt => {
                query.push(c);
                *selected = None;
                *scroll = 0;
                *follow_selection = true;
            }
            _ => return InputAction::None,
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
                    PromptKind::NewSession { host_id } => {
                        let cmd = HostCommand::CreateSession {
                            label: (!value.is_empty()).then_some(value),
                        };
                        match host_id {
                            Some(host_id) => InputAction::HostTo { host_id, cmd },
                            None => InputAction::Host(cmd),
                        }
                    }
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
            _ => edit_text(input, cursor, event),
        }
        InputAction::ModeChanged
    }

    fn handle_confirm_key(&mut self, event: KeyEvent) -> InputAction {
        let UiMode::Confirm {
            action, opened_at, ..
        } = self.mode.clone()
        else {
            return InputAction::None;
        };
        // A held key (repeat) or a press racing the dialog open must not accept it.
        let fresh = event.kind == KeyEventKind::Press && opened_at.elapsed() >= CONFIRM_ARM_DELAY;
        match event.code {
            KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter if !fresh => InputAction::None,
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

/// Line editing for text fields: arrows, Home/End, deletion and the usual Ctrl shortcuts.
pub(crate) fn edit_text(input: &mut String, cursor: &mut usize, event: KeyEvent) {
    let ctrl = event.modifiers.contains(KeyModifiers::CONTROL);
    let alt = event.modifiers.contains(KeyModifiers::ALT);
    match event.code {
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
    row.iter().position(|c| !cell_is_blank(c)).unwrap_or(0) as u16
}

fn last_non_blank_col(frame: &crate::rex::terminal::Frame, y: u16) -> u16 {
    let Some(row) = frame.cells.get(usize::from(y)) else {
        return 0;
    };
    row.iter().rposition(|c| !cell_is_blank(c)).unwrap_or(0) as u16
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
        while i + 1 < row.len() && !cell_is_blank(&row[i]) && cell_is_word(&row[i]) == start_word {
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

    fn session_item(id: &str, active: bool) -> crate::rex::state::SessionItem {
        crate::rex::state::SessionItem {
            session_id: id.into(),
            label: id.into(),
            active,
            state: crate::rex::activity::ProgramState::Idle,
            attention_state: None,
            blocked_kind: None,
            progress: None,
            unseen_bell: false,
            attention_count: 0,
        }
    }

    fn window_tab(id: &str, active: bool) -> crate::rex::state::WindowTab {
        crate::rex::state::WindowTab {
            window_id: id.into(),
            label: id.into(),
            named: true,
            active,
            zoomed: false,
            pane_count: 1,
            state: crate::rex::activity::ProgramState::Idle,
            blocked_kind: None,
            progress: None,
            unseen_bell: false,
            anchor_block_id: Some(format!("{id}-b")),
        }
    }

    /// Menus capture targets; if the target vanished before the row runs, nothing happens.
    #[test]
    fn vanished_targets_do_nothing() {
        let snap = empty_snap();
        let mut router = InputRouter::new("never".into(), false);
        let block = Target::Block {
            block_id: "gone".into(),
            label: "x".into(),
        };
        let window = Target::Window {
            window_id: "gone".into(),
            label: "x".into(),
        };
        for (cmd, target) in [
            (Command::PaneSplitRight, &block),
            (Command::PaneClose, &block),
            (Command::PaneFloat, &block),
            (Command::TabClose, &window),
            (Command::TabMoveLeft, &window),
        ] {
            assert!(matches!(
                router.run_command(cmd, target, &snap),
                InputAction::ModeChanged
            ));
            assert_eq!(router.mode(), &UiMode::Terminal);
        }
    }

    /// Sessions without panes stay reachable from the goto view.
    #[test]
    fn goto_view_lists_paneless_sessions() {
        let mut snap = empty_snap();
        snap.sessions = vec![session_item("empty", false)];
        let mut router = InputRouter::new("never".into(), false);
        router.run_command(Command::PaletteGoto, &Target::Focused, &snap);
        match router.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            false,
            &snap,
        ) {
            InputAction::SelectHostSession { session_id, .. } => assert_eq!(session_id, "empty"),
            other => panic!("expected SelectHostSession, got {other:?}"),
        }
    }

    /// "Move Pane to…" anchors beside the destination tab's tiled anchor block.
    #[test]
    fn move_pane_to_tab_uses_tiled_anchor() {
        let mut snap = empty_snap();
        snap.windows = vec![window_tab("w1", true), window_tab("w2", false)];
        snap.target = Some(crate::rex::state::ActiveTarget {
            session_id: "s1".into(),
            session_label: "work".into(),
            window_id: "w1".into(),
            window_label: "w1".into(),
            block_id: "b1".into(),
            block_label: "sh".into(),
            creator_name: "com.superlogical.terminal".into(),
            is_terminal: true,
            owner: None,
        });
        let mut router = InputRouter::new("never".into(), false);
        let target = Target::Block {
            block_id: "b1".into(),
            label: "sh".into(),
        };
        router.run_command(Command::PaneMoveTo, &target, &snap);
        match router.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            false,
            &snap,
        ) {
            InputAction::Host(HostCommand::MoveBlock {
                block_id,
                anchor_block_id,
                ..
            }) => assert_eq!(
                (block_id.as_str(), anchor_block_id.as_str()),
                ("b1", "w2-b")
            ),
            other => panic!("expected MoveBlock, got {other:?}"),
        }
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
    fn bound_chord_release_does_not_leak_and_plain_ctrl_b_reaches_the_pane() {
        let snap = empty_snap();
        let mut router =
            InputRouter::new("if_running".into(), true).with_keymap(Keymap::defaults());
        let zoom = |kind| KeyEvent::new_with_kind(KeyCode::Char('Z'), KeyModifiers::CONTROL, kind);
        assert!(matches!(
            router.handle_key(zoom(KeyEventKind::Press), false, &snap),
            InputAction::Host(HostCommand::ToggleZoom { .. })
        ));
        assert!(matches!(
            router.handle_key(zoom(KeyEventKind::Repeat), false, &snap),
            InputAction::None
        ));
        let release = KeyEvent::new_with_kind(
            KeyCode::Char('z'),
            KeyModifiers::CONTROL,
            KeyEventKind::Release,
        );
        assert!(matches!(
            router.handle_key(release, false, &snap),
            InputAction::None
        ));

        // There is no prefix: ctrl+b is an ordinary pane key.
        match router.handle_key(
            KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
            false,
            &snap,
        ) {
            InputAction::SendKey(v) => assert_eq!(
                (v["key"].as_str(), v["mods"].as_str()),
                (Some("key_b"), Some("ctrl"))
            ),
            other => panic!("expected SendKey, got {other:?}"),
        }
        assert_eq!(*router.mode(), UiMode::Terminal);
    }

    #[test]
    fn prompt_supports_readline_paste_and_grapheme_editing() {
        let snap = empty_snap();
        let mut router = InputRouter::new("never".into(), false);
        router.run_command(Command::SessionNew, &Target::Focused, &snap);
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
        match router.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            false,
            &snap,
        ) {
            InputAction::Host(HostCommand::CreateSession { label }) => {
                assert_eq!(label.as_deref(), Some("foobar"));
            }
            other => panic!("expected CreateSession, got {other:?}"),
        }
    }

    #[test]
    fn palette_switches_views_filters_and_runs_entries() {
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
            crate::rex::activity::GotoEntry {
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
            crate::rex::activity::GotoEntry {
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

        let mut router = InputRouter::new("never".into(), false).with_keymap(Keymap::defaults());
        // ctrl+shift+g (kitty alternate-key form) opens the goto view.
        assert!(matches!(
            router.handle_key(
                KeyEvent::new(KeyCode::Char('G'), KeyModifiers::CONTROL),
                false,
                &snap
            ),
            InputAction::HydrateAllForGoto
        ));
        let key = |c| KeyEvent::new(c, KeyModifiers::NONE);
        // Goto view: typing filters panes across sessions; Enter jumps.
        for c in "tail".chars() {
            router.handle_key(key(KeyCode::Char(c)), false, &snap);
        }
        match router.handle_key(key(KeyCode::Enter), false, &snap) {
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

        // Commands view (`>`): Tab filter does not apply; Enter runs the selected command.
        router.run_command(Command::PaletteCommands, &Target::Focused, &snap);
        for c in "new tab".chars() {
            router.handle_key(key(KeyCode::Char(c)), false, &snap);
        }
        assert!(matches!(
            router.handle_key(key(KeyCode::Enter), false, &snap),
            InputAction::Host(HostCommand::NewWindow)
        ));
        assert_eq!(router.mode(), &UiMode::Terminal);

        // Deleting `>` switches to the goto view; Tab cycles the state filter there.
        router.run_command(Command::PaletteCommands, &Target::Focused, &snap);
        router.handle_key(key(KeyCode::Backspace), false, &snap);
        router.handle_key(key(KeyCode::Tab), false, &snap);
        let UiMode::Palette { query, filter, .. } = router.mode().clone() else {
            panic!("palette closed");
        };
        assert_eq!((query.as_str(), filter), ("", GotoFilter::Blocked));
        match router.handle_key(key(KeyCode::Enter), false, &snap) {
            InputAction::JumpToHost { block_id, .. } => assert_eq!(block_id, "b1"),
            other => panic!("expected blocked pane, got {other:?}"),
        }
    }

    /// Destination picker for "Move Tab to Session…" lists other sessions.
    #[test]
    fn move_tab_to_session_picker_transfers() {
        let mut snap = empty_snap();
        for (sid, active) in [("s1", true), ("s2", false)] {
            snap.sessions.push(crate::rex::state::SessionItem {
                session_id: sid.into(),
                label: sid.into(),
                active,
                state: crate::rex::activity::ProgramState::Idle,
                attention_state: None,
                blocked_kind: None,
                progress: None,
                unseen_bell: false,
                attention_count: 0,
            });
        }
        snap.windows.push(window_tab("w1", true));
        let mut router = InputRouter::new("never".into(), false);
        let target = Target::Window {
            window_id: "w1".into(),
            label: "agents".into(),
        };
        router.run_command(Command::TabMoveToSession, &target, &snap);
        match router.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            false,
            &snap,
        ) {
            InputAction::Host(HostCommand::TransferWindow {
                window_id,
                to_session_id,
            }) => assert_eq!((window_id.as_str(), to_session_id.as_str()), ("w1", "s2")),
            other => panic!("expected TransferWindow, got {other:?}"),
        }
    }

    /// A held Enter (repeat) or a press within the arm delay must not accept a confirmation.
    #[test]
    fn confirm_needs_fresh_press() {
        let snap = empty_snap();
        let mut router = InputRouter::new("always".into(), true);
        router.request_close_block("b1".into(), "pane", &snap);
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        assert!(matches!(
            router.handle_key(enter, false, &snap),
            InputAction::None
        ));
        if let UiMode::Confirm { opened_at, .. } = &mut router.mode {
            *opened_at -= CONFIRM_ARM_DELAY;
        }
        let repeat =
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat);
        assert!(matches!(
            router.handle_key(repeat, false, &snap),
            InputAction::None
        ));
        assert!(matches!(
            router.handle_key(enter, false, &snap),
            InputAction::Host(HostCommand::CloseBlock { .. })
        ));
    }

    #[test]
    fn detach_chord_and_no_server_keys() {
        let snap = empty_snap();
        let mut router = InputRouter::new("never".into(), true).with_keymap(Keymap::defaults());
        assert!(matches!(
            router.handle_key(
                KeyEvent::new(KeyCode::Char('Q'), KeyModifiers::CONTROL),
                false,
                &snap
            ),
            InputAction::Detach
        ));
        // Without a server, plain q still detaches and r retries.
        assert!(matches!(
            router.handle_key(
                KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE),
                true,
                &snap
            ),
            InputAction::Detach
        ));
        assert!(matches!(
            router.handle_key(
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
                true,
                &snap
            ),
            InputAction::Retry
        ));
    }

    #[test]
    fn resize_mode_from_palette_steps_ratio_5pct_and_1pct_with_shift() {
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

        let mut router = InputRouter::new("never".into(), false);
        // Palette: "resize" -> Resize Pane… enters Resize mode.
        router.run_command(Command::PaletteCommands, &Target::Focused, &snap);
        for c in "resize".chars() {
            router.handle_key(
                KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE),
                false,
                &snap,
            );
        }
        router.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            false,
            &snap,
        );
        assert_eq!(*router.mode(), UiMode::Resize);

        match router.handle_key(
            KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE),
            false,
            &snap,
        ) {
            InputAction::Host(HostCommand::ResizePane { ratio, .. }) => {
                assert!((ratio - 0.55).abs() < 1e-6);
            }
            other => panic!("expected ResizePane 0.55, got {other:?}"),
        }
        match router.handle_key(
            KeyEvent::new(KeyCode::Char('H'), KeyModifiers::SHIFT),
            false,
            &snap,
        ) {
            InputAction::Host(HostCommand::ResizePane { ratio, .. }) => {
                assert!((ratio - 0.49).abs() < 1e-6);
            }
            other => panic!("expected ResizePane 0.49, got {other:?}"),
        }
        router.handle_key(
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            false,
            &snap,
        );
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
        let mut router = InputRouter::new("never".into(), false);
        router.run_command(Command::PaneCopyMode, &Target::Focused, &snap);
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
            router.handle_key(
                KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE),
                false,
                &snap
            ),
            InputAction::Host(HostCommand::StartSelection { .. })
        ));
        assert!(matches!(
            router.handle_key(
                KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE),
                false,
                &snap
            ),
            InputAction::Host(HostCommand::UpdateSelection { .. })
        ));

        // `Y` exits Copy mode with full cleanup batch (Yank + ClearSelection + SearchSet + ScrollBottom).
        match router.handle_key(
            KeyEvent::new(KeyCode::Char('Y'), KeyModifiers::SHIFT),
            false,
            &snap,
        ) {
            InputAction::Batch(acts) => assert_eq!(acts.len(), 4),
            other => panic!("expected cleanup Batch on Y, got {other:?}"),
        }
        assert_eq!(*router.mode(), UiMode::Terminal);

        // Once back in Terminal mode, deferred remote prompt opens and routes ReplyPrompt via HostTo.
        assert!(router.sync_rex_prompt(&snap));
        assert!(matches!(
            router.mode(),
            UiMode::RexPrompt { pending: false, .. }
        ));
        match router.handle_key(
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            false,
            &snap,
        ) {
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
        assert!(matches!(
            router.mode(),
            UiMode::RexPrompt { pending: true, .. }
        ));
    }

    /// Kitty alternate-key events (`Char('P') + CONTROL`) must reach chords and panes with SHIFT.
    #[test]
    fn router_restores_shift_for_chords_and_forwarding() {
        let snap = empty_snap();
        // Defaults bind ctrl+shift+g (goto); unbind ctrl+shift+b so it falls through to the pane.
        let keys = [(
            "view.toggle_sidebar".to_owned(),
            crate::input::keymap::KeyBinding::Many(Vec::new()),
        )]
        .into_iter()
        .collect();
        let mut router = InputRouter::new("never".into(), true)
            .with_keymap(Keymap::from_config(&keys).unwrap().0);
        let ev = |c, kind| KeyEvent::new_with_kind(KeyCode::Char(c), KeyModifiers::CONTROL, kind);

        assert!(matches!(
            router.handle_key(ev('G', KeyEventKind::Press), false, &snap),
            InputAction::HydrateAllForGoto
        ));
        router.mode = UiMode::Terminal;

        // An unbound ctrl+shift+b goes to the pane with shift.
        let InputAction::SendKey(p) = router.handle_key(ev('B', KeyEventKind::Press), false, &snap)
        else {
            panic!("ctrl+shift+b should be forwarded");
        };
        assert_eq!(p["mods"], "shift+ctrl");
        // Release arrives after shift-up as lowercase and still pairs with the forwarded press.
        assert!(matches!(
            router.handle_key(ev('b', KeyEventKind::Release), false, &snap),
            InputAction::SendKey(_)
        ));

        let sup = KeyEvent::new(
            KeyCode::Char('b'),
            KeyModifiers::CONTROL | KeyModifiers::SUPER,
        );
        assert!(matches!(
            router.handle_key(sup, false, &snap),
            InputAction::SendKey(_)
        ));
        assert!(matches!(router.mode(), UiMode::Terminal));
    }

    #[test]
    fn send_next_key_forwards_one_bound_chord() {
        let snap = empty_snap();
        let mut router = InputRouter::new("never".into(), true).with_keymap(Keymap::defaults());
        let new_tab = KeyEvent::new(KeyCode::Char('T'), KeyModifiers::CONTROL);
        router.run_command(Command::PaneSendNextKey, &Target::Focused, &snap);
        let held_enter =
            KeyEvent::new_with_kind(KeyCode::Enter, KeyModifiers::NONE, KeyEventKind::Repeat);
        assert!(matches!(
            router.handle_key(held_enter, false, &snap),
            InputAction::None
        ));
        assert_eq!(router.mode(), &UiMode::SendNextKey);
        assert!(matches!(
            router.handle_key(new_tab, false, &snap),
            InputAction::Batch(ref v) if matches!(v[1], InputAction::SendKey(_))
        ));
        assert_eq!(router.mode(), &UiMode::Terminal);
        assert!(matches!(
            router.handle_key(new_tab, false, &snap),
            InputAction::Host(HostCommand::NewWindow)
        ));
    }

    #[test]
    fn shifted_symbol_release_pairs_with_press() {
        let snap = empty_snap();
        let mut router = InputRouter::new("never".into(), true);
        let press =
            KeyEvent::new_with_kind(KeyCode::Char('!'), KeyModifiers::SHIFT, KeyEventKind::Press);
        let release = KeyEvent::new_with_kind(
            KeyCode::Char('1'),
            KeyModifiers::NONE,
            KeyEventKind::Release,
        );
        assert!(matches!(
            router.handle_key(press, false, &snap),
            InputAction::SendKey(_)
        ));
        assert!(matches!(
            router.handle_key(release, false, &snap),
            InputAction::SendKey(_)
        ));
    }

    #[test]
    fn bound_chord_consumes_repeat_and_foreign_session_menu_routes_host_to() {
        let snap = empty_snap();
        let keys = [(
            "pane.focus_left".to_owned(),
            crate::input::keymap::KeyBinding::Many(vec!["ctrl+alt+h".into()]),
        )]
        .into_iter()
        .collect();
        let mut router = InputRouter::new("never".into(), true)
            .with_keymap(Keymap::from_config(&keys).unwrap().0);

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

        let mut snap = snap;
        snap.host_groups.push(crate::rex::host::HostGroupItem {
            host_id: "studio".into(),
            label: "studio".into(),
            endpoint: String::new(),
            status: crate::rex::host::ConnectionStatus::Connected,
            active: false,
            collapsed: false,
            sessions: vec![session_item("s9", false)],
            state: crate::rex::activity::ProgramState::Idle,
            attention_count: 0,
        });
        router.open_context_menu(
            "Session".into(),
            0,
            0,
            vec![ContextMenuItem {
                label: "Destroy".into(),
                cmd: Command::SessionDestroy,
                target: Target::Session {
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
