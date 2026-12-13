use crate::config::PrefixKey;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputMode {
    Terminal,
    Prefix,
}

#[derive(Clone, Debug, PartialEq)]
pub enum InputAction {
    None,
    /// Send logical key JSON to the active terminal block via `client.key`.
    SendKey(Value),
    /// Mode changed (requires redrawing status strip).
    ModeChanged(InputMode),
    /// Detach (`prefix+q`) and exit `rtui` cleanly.
    Detach,
    /// Retry connecting when in `NoServer` or stream error state.
    Retry,
}

pub struct InputRouter {
    prefix: PrefixKey,
    mode: InputMode,
    kitty_enhanced: bool,
    /// Keys whose press was forwarded to the pane; prevents leaking Release events for keys
    /// consumed by Prefix mode or `NoServer` overlays.
    forwarded_presses: HashSet<KeyCode>,
}

impl InputRouter {
    pub fn new(prefix: PrefixKey, kitty_enhanced: bool) -> Self {
        Self {
            prefix,
            mode: InputMode::Terminal,
            kitty_enhanced,
            forwarded_presses: HashSet::new(),
        }
    }

    pub fn mode(&self) -> InputMode {
        self.mode
    }

    pub fn handle_key(&mut self, event: KeyEvent, in_no_server: bool) -> InputAction {
        // Only forward Release events when outer Kitty enhancement is active AND the matching
        // press was actually forwarded to the pane.
        if event.kind == KeyEventKind::Release {
            if !self.kitty_enhanced || !self.forwarded_presses.remove(&event.code) {
                return InputAction::None;
            }
            return match key_event_to_rex_payload(&event, self.kitty_enhanced) {
                Some(payload) => InputAction::SendKey(payload),
                None => InputAction::None,
            };
        }

        if in_no_server {
            match event.code {
                KeyCode::Char('r') | KeyCode::Char('R') => return InputAction::Retry,
                KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc => {
                    return InputAction::Detach;
                }
                _ => {}
            }
        }

        match self.mode {
            InputMode::Terminal => {
                if self.is_prefix(&event) {
                    self.mode = InputMode::Prefix;
                    return InputAction::ModeChanged(self.mode);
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
            InputMode::Prefix => {
                self.mode = InputMode::Terminal;
                if self.is_prefix(&event) {
                    // Double-prefix forwards literal prefix chord to the pane.
                    return match key_event_to_rex_payload(&event, self.kitty_enhanced) {
                        Some(payload) => {
                            if self.kitty_enhanced && event.kind == KeyEventKind::Press {
                                self.forwarded_presses.insert(event.code);
                            }
                            InputAction::SendKey(payload)
                        }
                        None => InputAction::ModeChanged(self.mode),
                    };
                }
                match event.code {
                    KeyCode::Char('q') if !event.modifiers.contains(KeyModifiers::CONTROL) => {
                        InputAction::Detach
                    }
                    KeyCode::Char('r') if !event.modifiers.contains(KeyModifiers::CONTROL) => {
                        InputAction::Retry
                    }
                    KeyCode::Esc => InputAction::ModeChanged(self.mode),
                    _ => InputAction::ModeChanged(self.mode),
                }
            }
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

/// Convert a `crossterm` [`KeyEvent`] into Rex's logical `client.key` payload.
///
/// Rex's server-side libghostty performs Kitty/app-cursor/app-keypad encoding from this logical
/// representation; `rtui` never duplicates VT key encoding client-side.
/// Because `crossterm` exposes logical `KeyCode` rather than physical scancodes or IME composition
/// events, `composing` is always `false`, unknown codes map to `"unidentified"`, and `text` +
/// `unshifted_codepoint` carry layout-dependent character typing.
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

/// Map a character to its best-effort US-layout W3C `KeyboardEvent.code`, unshifted char, and
/// whether the character implies Shift on a US layout.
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
        let mut router = InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), true);
        assert_eq!(
            router.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL), false),
            InputAction::ModeChanged(InputMode::Prefix)
        );
        // Unbound key `k` consumed in Prefix mode, then its Release arrives in Terminal mode.
        assert_eq!(
            router.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE), false),
            InputAction::ModeChanged(InputMode::Terminal)
        );
        assert_eq!(
            router.handle_key(
                KeyEvent::new_with_kind(
                    KeyCode::Char('k'),
                    KeyModifiers::NONE,
                    KeyEventKind::Release,
                ),
                false
            ),
            InputAction::None
        );
    }

    #[test]
    fn prefix_q_detaches_and_double_prefix_forwards_literal() {
        let mut router = InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), false);
        assert_eq!(
            router.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL), false),
            InputAction::ModeChanged(InputMode::Prefix)
        );
        assert_eq!(
            router.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE), false),
            InputAction::Detach
        );

        let mut router = InputRouter::new(PrefixKey::parse("ctrl+b").unwrap(), false);
        router.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL), false);
        match router.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL), false) {
            InputAction::SendKey(v) => {
                assert_eq!(v["key"], "key_b");
                assert_eq!(v["mods"], "ctrl");
            }
            other => panic!("expected SendKey, got {other:?}"),
        }
        assert_eq!(router.mode(), InputMode::Terminal);
    }
}
