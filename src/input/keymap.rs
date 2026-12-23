//! Prefix-free keymap: chords bound to registry commands, built from the
//! registry defaults plus `[keys]` overrides.

use crate::{commands::Command, input::keys::restore_shift};
use anyhow::{Result, bail};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};

/// One `[keys]` value: a chord list, or a single string (legacy `prefix = "ctrl+b"`).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum KeyBinding {
    One(String),
    Many(Vec<String>),
}

impl KeyBinding {
    fn specs(&self) -> Vec<&str> {
        match self {
            Self::One(s) => vec![s.as_str()],
            Self::Many(v) => v.iter().map(String::as_str).collect(),
        }
    }
}

const MODS: KeyModifiers = KeyModifiers::CONTROL
    .union(KeyModifiers::ALT)
    .union(KeyModifiers::SHIFT)
    .union(KeyModifiers::SUPER);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Chord {
    pub mods: KeyModifiers,
    pub code: KeyCode,
}

impl Chord {
    /// Parse `ctrl+shift+t`, `alt+shift+p`, `ctrl+shift+pageup`, `f1`. Letters are
    /// case-insensitive; shift must be explicit.
    pub fn parse(spec: &str) -> Result<Self> {
        let lower = spec.trim().to_ascii_lowercase();
        let parts: Vec<&str> = lower.split('+').filter(|p| !p.is_empty()).collect();
        let Some((&key, mod_parts)) = parts.split_last() else {
            bail!("empty keybinding in [keys]");
        };
        let mut mods = KeyModifiers::NONE;
        for &m in mod_parts {
            mods |= match m {
                "ctrl" | "control" => KeyModifiers::CONTROL,
                "alt" | "meta" | "opt" | "option" => KeyModifiers::ALT,
                "shift" => KeyModifiers::SHIFT,
                "super" | "cmd" | "win" => KeyModifiers::SUPER,
                other => bail!("unsupported modifier `{other}` in `{spec}`"),
            };
        }
        let code = match key {
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "pageup" | "pgup" => KeyCode::PageUp,
            "pagedown" | "pgdn" => KeyCode::PageDown,
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "insert" => KeyCode::Insert,
            "delete" | "del" => KeyCode::Delete,
            "backspace" => KeyCode::Backspace,
            "space" => KeyCode::Char(' '),
            "plus" => KeyCode::Char('+'),
            "tab" => KeyCode::Tab,
            "enter" | "return" => KeyCode::Enter,
            "esc" | "escape" => KeyCode::Esc,
            f if f.len() > 1
                && f.starts_with('f')
                && f[1..].parse::<u8>().is_ok_and(|n| (1..=12).contains(&n)) =>
            {
                KeyCode::F(f[1..].parse().unwrap())
            }
            k => {
                let mut chars = k.chars();
                match (chars.next(), chars.next()) {
                    (Some(c), None) if c.is_ascii_graphic() => KeyCode::Char(c),
                    _ => bail!("unsupported key `{key}` in `{spec}`"),
                }
            }
        };
        let modless_ok = matches!(code, KeyCode::F(_));
        if !modless_ok
            && !mods.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            bail!(
                "binding `{spec}` must include ctrl, alt or super (plain keys belong to the pane)"
            );
        }
        Ok(Self { mods, code })
    }

    /// The chord `event` represents, after recovering kitty's dropped SHIFT.
    pub fn from_event(event: &KeyEvent) -> Option<Self> {
        let event = restore_shift(*event);
        if event
            .modifiers
            .intersects(KeyModifiers::HYPER | KeyModifiers::META)
        {
            return None;
        }
        let mut mods = event.modifiers & MODS;
        let code = match event.code {
            KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
            KeyCode::BackTab => {
                mods |= KeyModifiers::SHIFT;
                KeyCode::Tab
            }
            other => other,
        };
        Some(Self { mods, code })
    }

    /// Without the kitty protocol a `ctrl+shift+<char>` press is the same byte as `ctrl+<char>`,
    /// so binding it would steal the plain ctrl chord from the pane. `ctrl+,` arrives as `,`.
    pub fn needs_kitty(&self) -> bool {
        self.mods.contains(KeyModifiers::CONTROL)
            && (self.mods.contains(KeyModifiers::SHIFT) && matches!(self.code, KeyCode::Char(_))
                || matches!(self.code, KeyCode::Char(',' | '.' | ';' | '\'' | '=')))
    }

    pub fn label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for (m, name) in [
            (KeyModifiers::CONTROL, "ctrl"),
            (KeyModifiers::ALT, "alt"),
            (KeyModifiers::SHIFT, "shift"),
            (KeyModifiers::SUPER, "super"),
        ] {
            if self.mods.contains(m) {
                parts.push(name.into());
            }
        }
        parts.push(match self.code {
            KeyCode::Char(' ') => "space".into(),
            KeyCode::Char('+') => "plus".into(),
            KeyCode::Char(c) => c.to_string(),
            KeyCode::F(n) => format!("f{n}"),
            KeyCode::PageUp => "pageup".into(),
            KeyCode::PageDown => "pagedown".into(),
            other => format!("{other:?}").to_ascii_lowercase(),
        });
        parts.join("+")
    }
}

/// Old `[keys]` names from the prefix era, translated to command ids.
const LEGACY_NAMES: &[(&str, &str)] = &[
    ("focus_pane_left", "pane.focus_left"),
    ("focus_pane_down", "pane.focus_down"),
    ("focus_pane_up", "pane.focus_up"),
    ("focus_pane_right", "pane.focus_right"),
    ("toggle_sidebar", "view.toggle_sidebar"),
    ("goto", "palette.goto"),
    ("next_attention", "pane.next_attention"),
];

#[derive(Clone, Debug, Default)]
pub struct Keymap {
    bindings: Vec<(Chord, Command)>,
}

impl Keymap {
    /// Registry defaults overridden by `[keys]`. Returns one-time warnings for the status bar.
    ///
    /// - A user entry replaces that command's defaults; `[]` unbinds.
    /// - A default chord reused by a user entry is dropped from its default owner.
    /// - The same chord in two user entries is an error.
    /// - Legacy names are translated; `prefix+…` chords and `prefix` are ignored.
    pub fn from_config(keys: &BTreeMap<String, KeyBinding>) -> Result<(Self, Vec<String>)> {
        let mut warnings = Vec::new();
        let mut user: Vec<(Command, Vec<Chord>)> = Vec::new();
        let mut user_owner: HashMap<Chord, Command> = HashMap::new();
        for (name, binding) in keys {
            if name == "prefix" {
                warnings.push("[keys] prefix is no longer used: tui-rex has no prefix key".into());
                continue;
            }
            let id = match LEGACY_NAMES.iter().find(|(old, _)| old == name) {
                Some((old, new)) => {
                    warnings.push(format!("[keys] `{old}` is now `\"{new}\"`"));
                    *new
                }
                None => name.as_str(),
            };
            let Some(cmd) = Command::from_id(id) else {
                bail!("[keys] unknown command `{name}`");
            };
            // A later legacy/new spelling of the same command replaces the earlier one.
            user_owner.retain(|_, owner| *owner != cmd);
            let mut chords = Vec::new();
            let mut skipped_prefix = false;
            for spec in binding.specs() {
                if spec.trim().to_ascii_lowercase().starts_with("prefix+") {
                    warnings.push(format!(
                        "[keys] `{spec}` ignored: tui-rex has no prefix key"
                    ));
                    skipped_prefix = true;
                    continue;
                }
                let chord = Chord::parse(spec)?;
                if let Some(other) = user_owner.insert(chord, cmd)
                    && other != cmd
                {
                    bail!(
                        "[keys] `{}` is bound to both `{}` and `{}`",
                        chord.label(),
                        other.id(),
                        cmd.id()
                    );
                }
                chords.push(chord);
            }
            user.retain(|(c, _)| *c != cmd);
            // Only `prefix+…` entries: keep the defaults instead of unbinding.
            if !(chords.is_empty() && skipped_prefix) {
                user.push((cmd, chords));
            }
        }

        let mut bindings = Vec::new();
        for &cmd in Command::ALL {
            match user.iter().find(|(c, _)| *c == cmd) {
                Some((_, chords)) => bindings.extend(chords.iter().map(|&ch| (ch, cmd))),
                None => {
                    for spec in cmd.spec().default_keys {
                        let chord = Chord::parse(spec).expect("registry default chord parses");
                        if !user_owner.contains_key(&chord) {
                            bindings.push((chord, cmd));
                        }
                    }
                }
            }
        }
        Ok((Self { bindings }, warnings))
    }

    pub fn defaults() -> Self {
        Self::from_config(&BTreeMap::new())
            .expect("defaults are valid")
            .0
    }

    /// Drop chords a legacy (non-kitty) terminal cannot tell apart from pane keys.
    /// Returns how many were dropped.
    pub fn retain_legacy_safe(&mut self) -> usize {
        let before = self.bindings.len();
        self.bindings.retain(|(chord, _)| !chord.needs_kitty());
        before - self.bindings.len()
    }

    pub fn lookup(&self, event: &KeyEvent) -> Option<Command> {
        let chord = Chord::from_event(event)?;
        self.bindings
            .iter()
            .find(|(c, _)| *c == chord)
            .map(|(_, cmd)| *cmd)
    }

    /// First chord per command, for palette/menu/status hints.
    pub fn labels(&self) -> HashMap<Command, String> {
        let mut out = HashMap::new();
        for (chord, cmd) in &self.bindings {
            out.entry(*cmd).or_insert_with(|| chord.label());
        }
        out
    }

    /// Every chord bound to `cmd`.
    pub fn chords(&self, cmd: Command) -> Vec<String> {
        self.bindings
            .iter()
            .filter(|(_, c)| *c == cmd)
            .map(|(chord, _)| chord.label())
            .collect()
    }

    /// Every bound chord, for checking which rex server bindings tui-rex shadows.
    pub fn chord_specs(&self) -> Vec<String> {
        self.bindings.iter().map(|(c, _)| c.label()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys(entries: &[(&str, &[&str])]) -> BTreeMap<String, KeyBinding> {
        entries
            .iter()
            .map(|(k, v)| {
                (
                    k.to_string(),
                    KeyBinding::Many(v.iter().map(|s| s.to_string()).collect()),
                )
            })
            .collect()
    }

    fn ev(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, mods)
    }

    #[test]
    fn defaults_match_kitty_and_legacy_events() {
        let km = Keymap::defaults();
        let cs = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        // kitty alternate keys: Char('T') + CONTROL.
        assert_eq!(
            km.lookup(&ev(KeyCode::Char('T'), KeyModifiers::CONTROL)),
            Some(Command::TabNew)
        );
        assert_eq!(
            km.lookup(&ev(KeyCode::Char('t'), cs)),
            Some(Command::TabNew)
        );
        assert_eq!(
            km.lookup(&ev(KeyCode::Char('t'), KeyModifiers::CONTROL)),
            None
        );
        // legacy ESC P (alt+shift+p) and xterm modified pgup.
        assert_eq!(
            km.lookup(&ev(
                KeyCode::Char('P'),
                KeyModifiers::ALT | KeyModifiers::SHIFT
            )),
            Some(Command::PaletteCommands)
        );
        assert_eq!(km.lookup(&ev(KeyCode::PageUp, cs)), Some(Command::TabPrev));
        assert_eq!(
            km.lookup(&ev(KeyCode::Char(' '), cs)),
            Some(Command::PaneCopyMode)
        );
        assert_eq!(
            km.lookup(&ev(KeyCode::Char('t'), cs | KeyModifiers::SUPER)),
            None,
            "extra modifiers never match"
        );
    }

    #[test]
    fn legacy_terminals_drop_ctrl_shift_char_chords_only() {
        let mut km = Keymap::defaults();
        assert!(km.retain_legacy_safe() > 0);
        let cs = KeyModifiers::CONTROL | KeyModifiers::SHIFT;
        assert_eq!(km.lookup(&ev(KeyCode::Char('t'), cs)), None);
        assert_eq!(
            km.lookup(&ev(KeyCode::Left, cs)),
            Some(Command::PaneFocus(crate::ui::layout::NavDirection::Left))
        );
        assert_eq!(
            km.lookup(&ev(
                KeyCode::Char('P'),
                KeyModifiers::ALT | KeyModifiers::SHIFT
            )),
            Some(Command::PaletteCommands)
        );
    }

    #[test]
    fn config_overrides_unbinds_migrates_and_rejects_conflicts() {
        let (km, warnings) = Keymap::from_config(&keys(&[
            ("tab.new", &["alt+t"]),
            ("pane.close", &[]),
            ("goto", &["ctrl+shift+t", "prefix+g"]),
        ]))
        .unwrap();
        assert_eq!(
            km.lookup(&ev(KeyCode::Char('t'), KeyModifiers::ALT)),
            Some(Command::TabNew)
        );
        // Default ctrl+shift+t now belongs to the migrated `goto` entry.
        assert_eq!(
            km.lookup(&ev(KeyCode::Char('T'), KeyModifiers::CONTROL)),
            Some(Command::PaletteGoto)
        );
        assert_eq!(
            km.lookup(&ev(KeyCode::Char('W'), KeyModifiers::CONTROL)),
            None,
            "unbound"
        );
        assert_eq!(warnings.len(), 2, "{warnings:?}");

        let err = Keymap::from_config(&keys(&[("tab.new", &["alt+x"]), ("tab.close", &["alt+x"])]));
        assert!(err.unwrap_err().to_string().contains("bound to both"));
        assert!(Keymap::from_config(&keys(&[("nope", &["alt+x"])])).is_err());
        assert!(
            Keymap::from_config(&keys(&[("tab.new", &["t"])])).is_err(),
            "plain keys rejected"
        );

        // A prefix-only legacy entry keeps the defaults; a legacy + new spelling of the same
        // command keeps only the last one, without stale chord ownership.
        let (km, _) = Keymap::from_config(&keys(&[("goto", &["prefix+g"])])).unwrap();
        assert_eq!(
            km.lookup(&ev(KeyCode::Char('G'), KeyModifiers::CONTROL)),
            Some(Command::PaletteGoto)
        );
        let (km, _) = Keymap::from_config(&keys(&[
            ("goto", &["alt+g"]),
            ("palette.goto", &["alt+h"]),
            ("tab.new", &["alt+g"]),
        ]))
        .unwrap();
        assert_eq!(
            km.lookup(&ev(KeyCode::Char('g'), KeyModifiers::ALT)),
            Some(Command::TabNew)
        );
        assert_eq!(
            km.lookup(&ev(KeyCode::Char('h'), KeyModifiers::ALT)),
            Some(Command::PaletteGoto)
        );
        // BackTab is shift+tab.
        let (km, _) = Keymap::from_config(&keys(&[("tab.prev", &["ctrl+shift+tab"])])).unwrap();
        assert_eq!(
            km.lookup(&ev(KeyCode::BackTab, KeyModifiers::CONTROL)),
            Some(Command::TabPrev)
        );
    }

    #[test]
    fn labels_round_trip() {
        for spec in [
            "ctrl+plus",
            "ctrl+shift+t",
            "alt+shift+p",
            "ctrl+shift+pageup",
            "ctrl+shift+space",
            "f1",
            "ctrl+shift+left",
        ] {
            assert_eq!(Chord::parse(spec).unwrap().label(), spec);
        }
    }
}
