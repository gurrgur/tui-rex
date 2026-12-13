use crate::{
    config::PrefixKey,
    rex::host::{HostCommand, HostSnapshot},
    ui::layout::NavDirection,
};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use rexrs::api::{Direction as SplitDirection, Side, session::Direction as FocusDir};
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
    CloseBlock { block_id: Option<String> },
    CloseWindow { window_id: Option<String> },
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
    Prompt {
        kind: PromptKind,
        input: String,
        /// Byte offset in `input`, always on a UTF-8 char boundary.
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
            Self::Help { .. } | Self::Prompt { .. } | Self::Confirm { .. }
        )
    }

    pub fn chip_label(&self) -> Option<&'static str> {
        match self {
            Self::Prefix => Some("PREFIX"),
            Self::Help { .. } => Some("HELP"),
            Self::Prompt { .. } => Some("PROMPT"),
            Self::Confirm { .. } => Some("CONFIRM"),
            Self::Terminal => None,
        }
    }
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
    /// Swap focused pane with neighbor in direction (resolved via ComputedLayout).
    SwapDirection(NavDirection),
    /// Detach (`prefix+q`) and exit `rtui` cleanly.
    Detach,
    /// Retry connecting when in `NoServer` or stream error state.
    Retry,
}

pub struct InputRouter {
    prefix: PrefixKey,
    close_confirm: String,
    mode: UiMode,
    kitty_enhanced: bool,
    /// Keys whose press was forwarded to the pane; prevents leaking Release events for keys
    /// consumed by Prefix mode or overlays.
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

    pub fn scroll_help(&mut self, delta: isize) -> bool {
        if let UiMode::Help { scroll, .. } = &mut self.mode {
            if delta < 0 {
                *scroll = scroll.saturating_sub(delta.unsigned_abs());
            } else {
                *scroll = scroll.saturating_add(delta as usize);
            }
            return true;
        }
        false
    }

    /// Initiate closing a specific block, honoring `close_confirm`.
    pub fn request_close_block(
        &mut self,
        block_id: Option<String>,
        label: &str,
    ) -> InputAction {
        if self.close_confirm == "never" {
            return InputAction::Host(HostCommand::CloseBlock { block_id });
        }
        self.mode = UiMode::Confirm {
            action: ConfirmAction::CloseBlock { block_id },
            message: format!("Close pane `{label}`? (y/Enter to confirm, n/Esc to cancel)"),
        };
        InputAction::ModeChanged
    }

    pub fn handle_key(
        &mut self,
        event: KeyEvent,
        in_no_server: bool,
        snap: &HostSnapshot,
    ) -> InputAction {
        if event.kind == KeyEventKind::Release {
            if !self.kitty_enhanced || !self.forwarded_presses.remove(&event.code) {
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
            UiMode::Terminal => self.handle_terminal_key(event),
            UiMode::Prefix => self.handle_prefix_key(event, snap),
            UiMode::Help { .. } => self.handle_help_key(event),
            UiMode::Prompt { .. } => self.handle_prompt_key(event),
            UiMode::Confirm { .. } => self.handle_confirm_key(event),
        }
    }

    fn handle_terminal_key(&mut self, event: KeyEvent) -> InputAction {
        if self.is_prefix(&event) {
            self.mode = UiMode::Prefix;
            return InputAction::ModeChanged;
        }
        match key_event_to_rex_payload(&event, self.kitty_enhanced) {
            Some(payload) => {
                if self.kitty_enhanced && event.kind == KeyEventKind::Press {
                    self.forwarded_presses.insert(event.code);
                }
                InputAction::SendKey(payload)
            }
            None => InputAction::None,
        }
    }

    fn handle_prefix_key(&mut self, event: KeyEvent, snap: &HostSnapshot) -> InputAction {
        self.mode = UiMode::Terminal;
        if self.is_prefix(&event) {
            return match key_event_to_rex_payload(&event, self.kitty_enhanced) {
                Some(payload) => {
                    if self.kitty_enhanced && event.kind == KeyEventKind::Press {
                        self.forwarded_presses.insert(event.code);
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
            KeyCode::Char('r') if no_ctrl_alt => InputAction::Retry,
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
                InputAction::Host(HostCommand::FocusDirection(FocusDir::Left))
            }
            KeyCode::Char('j') | KeyCode::Down if no_ctrl_alt => {
                InputAction::Host(HostCommand::FocusDirection(FocusDir::Down))
            }
            KeyCode::Char('k') | KeyCode::Up if no_ctrl_alt => {
                InputAction::Host(HostCommand::FocusDirection(FocusDir::Up))
            }
            KeyCode::Char('l') | KeyCode::Right if no_ctrl_alt => {
                InputAction::Host(HostCommand::FocusDirection(FocusDir::Right))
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
            KeyCode::Char('x') if no_ctrl_alt => {
                let label = snap
                    .target
                    .as_ref()
                    .map(|t| t.block_label.as_str())
                    .unwrap_or("focused");
                self.request_close_block(None, label)
            }
            KeyCode::Char('X') if no_ctrl_alt => {
                if self.close_confirm == "never" {
                    InputAction::Host(HostCommand::CloseWindow { window_id: None })
                } else {
                    let label = snap
                        .target
                        .as_ref()
                        .map(|t| t.window_label.as_str())
                        .unwrap_or("active");
                    self.mode = UiMode::Confirm {
                        action: ConfirmAction::CloseWindow { window_id: None },
                        message: format!(
                            "Close tab `{label}` and all its panes? (y/Enter to confirm, n/Esc to cancel)"
                        ),
                    };
                    InputAction::ModeChanged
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
            KeyCode::Char('W') if no_ctrl_alt => {
                if let Some(sid) = snap
                    .sessions
                    .iter()
                    .find(|s| s.active)
                    .map(|s| s.session_id.clone())
                {
                    let cur = snap.active_session_label.clone().unwrap_or_default();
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
                    self.mode = UiMode::Confirm {
                        action: ConfirmAction::DestroySession {
                            session_id: active.session_id.clone(),
                        },
                        message: format!(
                            "Destroy session `{}` and all its tabs? (y/Enter to confirm, n/Esc to cancel)",
                            active.label
                        ),
                    };
                }
                InputAction::ModeChanged
            }
            KeyCode::Char('T') if no_ctrl_alt => {
                if let Some(tab) = snap.windows.iter().find(|w| w.active) {
                    let cur = tab.label.clone();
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

    fn handle_help_key(&mut self, event: KeyEvent) -> InputAction {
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
            KeyCode::Char('j') | KeyCode::Down => *scroll = scroll.saturating_add(1),
            KeyCode::Char('k') | KeyCode::Up => *scroll = scroll.saturating_sub(1),
            KeyCode::PageDown => *scroll = scroll.saturating_add(8),
            KeyCode::PageUp => *scroll = scroll.saturating_sub(8),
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
            KeyCode::Left => *cursor = prev_char_boundary(input, *cursor),
            KeyCode::Right => *cursor = next_char_boundary(input, *cursor),
            KeyCode::Home => *cursor = 0,
            KeyCode::End => *cursor = input.len(),
            KeyCode::Backspace => {
                if *cursor > 0 {
                    let prev = prev_char_boundary(input, *cursor);
                    input.drain(prev..*cursor);
                    *cursor = prev;
                }
            }
            KeyCode::Delete => {
                if *cursor < input.len() {
                    let next = next_char_boundary(input, *cursor);
                    input.drain(*cursor..next);
                }
            }
            KeyCode::Char('a') if ctrl => *cursor = 0,
            KeyCode::Char('e') if ctrl => *cursor = input.len(),
            KeyCode::Char('b') if ctrl => *cursor = prev_char_boundary(input, *cursor),
            KeyCode::Char('f') if ctrl => *cursor = next_char_boundary(input, *cursor),
            KeyCode::Char('h') if ctrl => {
                if *cursor > 0 {
                    let prev = prev_char_boundary(input, *cursor);
                    input.drain(prev..*cursor);
                    *cursor = prev;
                }
            }
            KeyCode::Char('d') if ctrl => {
                if *cursor < input.len() {
                    let next = next_char_boundary(input, *cursor);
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
                input.insert(*cursor, c);
                *cursor += c.len_utf8();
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
                    ConfirmAction::CloseBlock { block_id } => HostCommand::CloseBlock { block_id },
                    ConfirmAction::CloseWindow { window_id } => {
                        HostCommand::CloseWindow { window_id }
                    }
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

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 {
        return 0;
    }
    let mut i = idx.min(s.len()) - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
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
    fn prefix_consumed_key_release_does_not_leak() {
        let snap = empty_snap();
        let mut router = InputRouter::new(
            PrefixKey::parse("ctrl+b").unwrap(),
            "if_running".into(),
            true,
        );
        assert!(matches!(
            router.handle_key(
                KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL),
                false,
                &snap
            ),
            InputAction::ModeChanged
        ));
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
    fn prompt_supports_readline_editing_and_emits_create_session() {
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
        for ch in "foo bar".chars() {
            router.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), false, &snap);
        }
        // Ctrl+W deletes "bar"
        router.handle_key(
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL),
            false,
            &snap,
        );
        match router.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false, &snap) {
            InputAction::Host(HostCommand::CreateSession { label }) => {
                assert_eq!(label.as_deref(), Some("foo"));
            }
            other => panic!("expected CreateSession, got {other:?}"),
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
