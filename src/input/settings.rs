//! State and input handling of the settings dialog. Changes are requests: the main loop applies
//! and saves them, then hands back the new context.

use crate::{
    config::Config,
    input::keys::edit_text,
    rex::transport::parse_endpoint,
    settings::{Kind, Setting},
    ui::terminal::sanitize_label,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use toml::Value;

/// What the dialog shows besides the settings' definitions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsContext {
    pub config: Config,
    /// Where changes are saved.
    pub file: String,
    /// What `auto` stands for in this terminal.
    pub auto_theme: String,
    pub auto_images: String,
    pub kitty: bool,
    pub sixel: bool,
    /// The address given with `-S`, which outranks the setting at the next start too.
    pub server_flag: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum SettingsRequest {
    /// Set a value, or go back to the default.
    Change(Setting, Option<Value>),
    /// Switch to another server, if it answers (or in any case with `force`).
    Connect { address: String, force: bool },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Message {
    Info(String),
    Error(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Heading(&'static str),
    Setting(Setting),
}

/// The part of a row that was clicked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Label,
    /// The value itself: a switch flips, a choice advances, text opens for editing.
    Value,
    Previous,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsDialog {
    pub context: SettingsContext,
    pub query: String,
    pub selected: Setting,
    /// First visible row; follows the selection only after keyboard navigation.
    pub scroll: usize,
    pub follow_selection: bool,
    /// Address being typed, and the cursor's byte offset.
    pub editing: Option<(String, usize)>,
    pub message: Option<Message>,
    /// Address that just failed: submitting it again uses it anyway.
    failed: Option<String>,
    /// Address being tried, as long as the user hasn't touched the dialog since.
    waiting: Option<String>,
}

impl SettingsDialog {
    pub fn new(context: SettingsContext) -> Self {
        Self {
            context,
            query: String::new(),
            selected: Setting::ALL[0],
            scroll: 0,
            follow_selection: true,
            editing: None,
            message: None,
            failed: None,
            waiting: None,
        }
    }

    /// Rows matching the search, each section under its heading.
    pub fn rows(&self) -> Vec<Row> {
        let query = self.query.trim().to_lowercase();
        let mut rows = Vec::new();
        let mut section = "";
        for &setting in Setting::ALL {
            let spec = setting.spec();
            let matches = [spec.title, spec.section, spec.help]
                .iter()
                .any(|text| text.to_lowercase().contains(&query));
            if !matches {
                continue;
            }
            if spec.section != section {
                section = spec.section;
                rows.push(Row::Heading(section));
            }
            rows.push(Row::Setting(setting));
        }
        rows
    }

    fn visible(&self) -> Vec<Setting> {
        self.rows()
            .into_iter()
            .filter_map(|row| match row {
                Row::Setting(s) => Some(s),
                Row::Heading(_) => None,
            })
            .collect()
    }

    fn move_selection(&mut self, delta: isize) {
        let visible = self.visible();
        if visible.is_empty() {
            return;
        }
        let at = visible.iter().position(|s| *s == self.selected);
        let next = at.map_or(0, |i| i.saturating_add_signed(delta));
        self.selected = visible[next.min(visible.len() - 1)];
        self.follow_selection = true;
        self.message = None;
    }

    fn set_query(&mut self, query: String) {
        self.query = query;
        self.scroll = 0;
        if !self.visible().contains(&self.selected) {
            self.move_selection(0);
        }
        self.follow_selection = true;
    }

    /// Handle a key other than the ones that close the dialog.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<SettingsRequest> {
        self.waiting = None;
        if self.editing.is_some() {
            return self.handle_edit_key(key);
        }
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        match key.code {
            KeyCode::Up => self.move_selection(-1),
            KeyCode::Down => self.move_selection(1),
            KeyCode::PageUp => self.move_selection(-8),
            KeyCode::PageDown => self.move_selection(8),
            KeyCode::Home => self.move_selection(isize::MIN),
            KeyCode::End => self.move_selection(isize::MAX),
            // Nothing below acts on a setting the search hides.
            _ if self.visible().is_empty() && !matches!(key.code, KeyCode::Char(_)) => {
                if key.code == KeyCode::Backspace {
                    self.pop_query();
                }
            }
            KeyCode::Left => return self.step(-1),
            KeyCode::Right => return self.step(1),
            KeyCode::Enter => return self.activate(),
            KeyCode::Char(' ') if self.query.is_empty() => return self.activate(),
            KeyCode::Delete => return self.reset(),
            KeyCode::Backspace => self.pop_query(),
            KeyCode::Char(c) if plain => {
                let mut query = self.query.clone();
                query.push_str(&sanitize_label(&c.to_string(), 4));
                self.set_query(query);
            }
            _ => {}
        }
        None
    }

    fn pop_query(&mut self) {
        let mut query = self.query.clone();
        query.pop();
        self.set_query(query);
    }

    fn handle_edit_key(&mut self, key: KeyEvent) -> Option<SettingsRequest> {
        let (text, cursor) = self.editing.as_mut()?;
        match key.code {
            KeyCode::Esc => {
                self.editing = None;
                self.failed = None;
                self.message = None;
            }
            KeyCode::Enter => {
                let address = match text.trim() {
                    "" => "local".to_owned(),
                    text => text.to_owned(),
                };
                return self.submit(address);
            }
            _ => edit_text(text, cursor, key),
        }
        None
    }

    /// Enter would use an address that just failed.
    pub fn would_force(&self) -> bool {
        let typed = self.editing.as_ref().map(|(text, _)| text.trim());
        typed.is_some() && typed == self.failed.as_deref()
    }

    fn submit(&mut self, address: String) -> Option<SettingsRequest> {
        if address != "local"
            && let Err(err) = parse_endpoint(&address)
        {
            self.message = Some(Message::Error(format!("{err:#}")));
            return None;
        }
        let force = self.failed.as_deref() == Some(address.as_str());
        self.editing = None;
        self.failed = None;
        self.waiting = Some(address.clone());
        self.message = Some(Message::Info(format!("Connecting to {address}…")));
        Some(SettingsRequest::Connect { address, force })
    }

    fn step(&mut self, delta: isize) -> Option<SettingsRequest> {
        self.message = None;
        let value = self.selected.step(&self.context.config, delta)?;
        Some(SettingsRequest::Change(self.selected, Some(value)))
    }

    fn activate(&mut self) -> Option<SettingsRequest> {
        if !matches!(self.selected.spec().kind, Kind::Text) {
            return self.step(1);
        }
        let text = self.selected.label(&self.context.config);
        self.editing = Some((text.clone(), text.len()));
        self.follow_selection = true;
        self.message = None;
        None
    }

    fn reset(&mut self) -> Option<SettingsRequest> {
        self.message = None;
        if self.selected == Setting::Server {
            return self.submit(self.selected.label(&Config::default()));
        }
        Some(SettingsRequest::Change(self.selected, None))
    }

    /// Clicking selects the row but never moves the view.
    pub fn click(&mut self, setting: Setting, part: Part) -> Option<SettingsRequest> {
        if self.editing.is_some() && setting == self.selected {
            return None;
        }
        self.waiting = None;
        self.editing = None;
        self.failed = None;
        self.message = None;
        self.selected = setting;
        let request = match part {
            Part::Label => None,
            Part::Value => self.activate(),
            Part::Previous => self.step(-1),
        };
        self.follow_selection = false;
        request
    }

    pub fn paste(&mut self, text: &str) {
        self.waiting = None;
        let clean = sanitize_label(text.trim(), 256);
        match &mut self.editing {
            Some((text, cursor)) => {
                text.insert_str(*cursor, &clean);
                *cursor += clean.len();
            }
            None => self.set_query(format!("{}{clean}", self.query)),
        }
    }

    /// The server didn't answer: back to editing, unless the user moved on.
    pub fn connect_failed(&mut self, address: String, error: &str) {
        if self.waiting.take().as_ref() != Some(&address) {
            // Don't take over what they are doing now.
            self.message = Some(Message::Error(format!("{address}: {error}")));
            return;
        }
        self.message = Some(Message::Error(error.to_owned()));
        self.selected = Setting::Server;
        self.follow_selection = true;
        self.editing = Some((address.clone(), address.len()));
        self.failed = Some(address);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(d: &mut SettingsDialog, code: KeyCode) -> Option<SettingsRequest> {
        d.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn type_text(d: &mut SettingsDialog, text: &str) {
        for c in text.chars() {
            assert_eq!(press(d, KeyCode::Char(c)), None);
        }
    }

    #[test]
    fn keys_select_step_search_and_reset() {
        let mut d = SettingsDialog::new(SettingsContext::default());
        assert_eq!(
            press(&mut d, KeyCode::Right),
            Some(SettingsRequest::Change(
                Setting::Theme,
                Some(Value::String("dark".into()))
            ))
        );
        press(&mut d, KeyCode::Up);
        assert_eq!(d.selected, Setting::Theme);
        press(&mut d, KeyCode::End);
        assert_eq!(d.selected, Setting::Autostart);
        assert_eq!(
            press(&mut d, KeyCode::Char(' ')),
            Some(SettingsRequest::Change(
                Setting::Autostart,
                Some(Value::Boolean(false))
            ))
        );

        // Searching moves the selection to a match; a space is then part of the search.
        type_text(&mut d, "tab n");
        assert_eq!(
            d.rows(),
            [
                Row::Heading("Appearance"),
                Row::Setting(Setting::TabNumbers)
            ]
        );
        assert_eq!(d.selected, Setting::TabNumbers);
        assert_eq!(
            press(&mut d, KeyCode::Delete),
            Some(SettingsRequest::Change(Setting::TabNumbers, None))
        );
        type_text(&mut d, "zzz");
        assert!(d.rows().is_empty());
        for code in [
            KeyCode::Enter,
            KeyCode::Right,
            KeyCode::Delete,
            KeyCode::Down,
        ] {
            assert_eq!(press(&mut d, code), None, "{code:?}");
        }
        for _ in 0..8 {
            press(&mut d, KeyCode::Backspace);
        }
        assert!(d.rows().len() > Setting::ALL.len());
    }

    #[test]
    fn server_addresses_are_checked_then_tried_then_forced() {
        let mut d = SettingsDialog::new(SettingsContext::default());
        d.click(Setting::Server, Part::Value);
        assert_eq!(d.editing.as_ref().unwrap().0, "local");
        for _ in 0..5 {
            press(&mut d, KeyCode::Backspace);
        }
        type_text(&mut d, "foo://bar");
        assert_eq!(press(&mut d, KeyCode::Enter), None);
        assert!(matches!(d.message, Some(Message::Error(_))));
        assert!(d.editing.is_some(), "still editing after a typo");

        d.editing = Some(("ws://a:1".into(), 8));
        let connect = |force| {
            Some(SettingsRequest::Connect {
                address: "ws://a:1".into(),
                force,
            })
        };
        assert_eq!(press(&mut d, KeyCode::Enter), connect(false));
        d.connect_failed("ws://a:1".into(), "refused");
        assert!(d.would_force());
        assert_eq!(press(&mut d, KeyCode::Enter), connect(true));

        // Moving on while it connects: the failure is only reported.
        d.selected = Setting::Server;
        d.editing = Some(("ws://a:1".into(), 8));
        press(&mut d, KeyCode::Enter);
        type_text(&mut d, "theme");
        d.connect_failed("ws://a:1".into(), "refused");
        assert!(d.editing.is_none() && d.query == "theme");
        assert_eq!(d.selected, Setting::Theme);
        assert_eq!(d.message, Some(Message::Error("ws://a:1: refused".into())));
        d.set_query(String::new());
        d.selected = Setting::Server;
        d.waiting = Some("ws://a:1".into());

        // An edited address is a new attempt.
        d.connect_failed("ws://a:1".into(), "refused");
        press(&mut d, KeyCode::Char('2'));
        assert!(!d.would_force());
        assert_eq!(
            press(&mut d, KeyCode::Enter),
            Some(SettingsRequest::Connect {
                address: "ws://a:12".into(),
                force: false
            })
        );

        d.selected = Setting::Server;
        assert_eq!(
            press(&mut d, KeyCode::Delete),
            Some(SettingsRequest::Connect {
                address: "local".into(),
                force: false
            })
        );
    }
}
