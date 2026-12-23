//! The settings the dialog offers: how to show, change and save each one.
//!
//! A setting is a key in `config.toml`. Reading and changing go through the serialized `Config`,
//! so a new setting only needs an entry here.

use crate::config::Config;
use anyhow::{Context, Result, bail};
use std::path::Path;
use toml::Value;
use toml_edit::DocumentMut;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Setting {
    Theme,
    ProgramColors,
    Icons,
    PaneHeaders,
    TabNumbers,
    PaneScrollbars,
    Images,
    TerminalTitle,
    Notifications,
    Clipboard,
    CloseConfirm,
    DoneBadges,
    Server,
    Autostart,
}

pub enum Kind {
    Switch,
    /// `(value, label)`, in stepping order.
    Choice(&'static [(&'static str, &'static str)]),
    /// Like `Choice`, for whole numbers.
    Number(&'static [(i64, &'static str)]),
    Text,
}

pub struct Spec {
    pub section: &'static str,
    pub title: &'static str,
    pub help: &'static str,
    /// Table and key in `config.toml`.
    pub path: (&'static str, &'static str),
    pub kind: Kind,
}

impl Setting {
    /// Display order; settings of a section are adjacent.
    pub const ALL: &'static [Setting] = &[
        Self::Theme,
        Self::ProgramColors,
        Self::Icons,
        Self::PaneHeaders,
        Self::TabNumbers,
        Self::PaneScrollbars,
        Self::Images,
        Self::TerminalTitle,
        Self::Notifications,
        Self::Clipboard,
        Self::CloseConfirm,
        Self::DoneBadges,
        Self::Server,
        Self::Autostart,
    ];

    pub fn spec(self) -> Spec {
        let spec = |section, title, help, path, kind| Spec {
            section,
            title,
            help,
            path,
            kind,
        };
        match self {
            Self::Theme => spec(
                "Appearance",
                "Theme",
                "Colors of tui-rex itself. Auto follows your terminal's background.",
                ("theme", "name"),
                Kind::Choice(&[
                    ("auto", "Auto"),
                    ("dark", "Dark"),
                    ("light", "Light"),
                    ("terminal", "Terminal colors"),
                ]),
            ),
            Self::ProgramColors => spec(
                "Appearance",
                "Match programs to theme",
                "Tells programs in panes, such as pi, if they run on light or dark.",
                ("ui", "program_colors"),
                Kind::Switch,
            ),
            Self::Icons => spec(
                "Appearance",
                "Icons",
                "Nerd Font icons show as boxes unless your terminal uses such a font.",
                ("ui", "icons"),
                Kind::Choice(&[
                    ("unicode", "Unicode"),
                    ("nerd", "Nerd Font"),
                    ("ascii", "ASCII"),
                ]),
            ),
            Self::PaneHeaders => spec(
                "Appearance",
                "Pane headers",
                "Auto shows them only when a tab has several panes.",
                ("ui", "pane_headers"),
                Kind::Choice(&[("always", "Always"), ("auto", "Auto"), ("hidden", "Hidden")]),
            ),
            Self::TabNumbers => spec(
                "Appearance",
                "Tab numbers",
                "Number the first nine tabs.",
                ("ui", "tab_numbers"),
                Kind::Switch,
            ),
            Self::PaneScrollbars => spec(
                "Appearance",
                "Pane scrollbars",
                "Keep one column for a scrollbar in every terminal pane.",
                ("ui", "pane_scrollbars"),
                Kind::Switch,
            ),
            Self::Images => spec(
                "Terminal",
                "Images",
                "How images reach your terminal. Auto uses what it reports to support.",
                ("ui", "image_protocol"),
                Kind::Choice(&[
                    ("auto", "Auto"),
                    ("kitty", "Kitty"),
                    ("sixel", "Sixel"),
                    ("none", "Off"),
                ]),
            ),
            Self::TerminalTitle => spec(
                "Terminal",
                "Set terminal title",
                "Show the session and what needs attention in the window title.",
                ("ui", "terminal_title"),
                Kind::Switch,
            ),
            Self::Notifications => spec(
                "Terminal",
                "Forward notifications",
                "Pass desktop notifications from panes on to your terminal.",
                ("ui", "forward_notifications"),
                Kind::Switch,
            ),
            Self::Clipboard => spec(
                "Terminal",
                "Copy through the terminal",
                "Uses OSC 52, so copying also works over SSH.",
                ("ui", "osc52_clipboard"),
                Kind::Switch,
            ),
            Self::CloseConfirm => spec(
                "Behavior",
                "Confirm before closing",
                "Ask before closing panes, tabs and sessions.",
                ("ui", "close_confirm"),
                Kind::Choice(&[
                    ("if_running", "If running"),
                    ("always", "Always"),
                    ("never", "Never"),
                ]),
            ),
            Self::DoneBadges => spec(
                "Behavior",
                "Clear \"done\" badges after",
                "They also clear when you look at the pane.",
                ("ui", "done_badge_ttl_secs"),
                Kind::Number(&[
                    (600, "10 minutes"),
                    (3600, "1 hour"),
                    (28_800, "8 hours"),
                    (0, "Never"),
                ]),
            ),
            Self::Server => spec(
                "Server",
                "Address",
                "local, a socket path, or a unix://, ws(s):// or http(s):// address.",
                ("connection", "default_server"),
                Kind::Text,
            ),
            Self::Autostart => spec(
                "Server",
                "Start local server if needed",
                "Runs `rex server start` when the local server isn't running.",
                ("connection", "autostart"),
                Kind::Switch,
            ),
        }
    }

    pub fn get(self, cfg: &Config) -> Value {
        let (table, key) = self.spec().path;
        toml::Table::try_from(cfg)
            .ok()
            .and_then(|t| t.get(table)?.get(key).cloned())
            .expect("every setting is a config key")
    }

    pub fn default_value(self) -> Value {
        self.get(&Config::default())
    }

    /// `cfg` with this setting changed, or why the value isn't valid.
    pub fn set(self, cfg: &Config, value: Value) -> Result<Config> {
        let (table, key) = self.spec().path;
        let mut root = toml::Table::try_from(cfg)?;
        root.get_mut(table)
            .and_then(Value::as_table_mut)
            .context("every setting is in a config table")?
            .insert(key.to_owned(), value);
        let cfg: Config = root.try_into()?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// The value `delta` choices further, wrapping around. A switch flips either way; text has no
    /// next value.
    pub fn step(self, cfg: &Config, delta: isize) -> Option<Value> {
        let value = self.get(cfg);
        // A hand-written value that isn't offered counts as the one before the first.
        let next = |current: Option<usize>, len: usize| match current {
            Some(i) => (i as isize + delta).rem_euclid(len as isize) as usize,
            None if delta < 0 => len - 1,
            None => 0,
        };
        match self.spec().kind {
            Kind::Switch => Some(Value::Boolean(!value.as_bool()?)),
            Kind::Choice(all) => {
                let i = all.iter().position(|(v, _)| value.as_str() == Some(v));
                Some(Value::String(all[next(i, all.len())].0.to_owned()))
            }
            Kind::Number(all) => {
                let i = all.iter().position(|(v, _)| value.as_integer() == Some(*v));
                Some(Value::Integer(all[next(i, all.len())].0))
            }
            Kind::Text => None,
        }
    }

    /// The current value in words.
    pub fn label(self, cfg: &Config) -> String {
        let value = self.get(cfg);
        let known = match self.spec().kind {
            Kind::Switch => Some(if value.as_bool() == Some(true) {
                "on"
            } else {
                "off"
            }),
            Kind::Choice(all) => all
                .iter()
                .find(|(v, _)| value.as_str() == Some(v))
                .map(|(_, l)| *l),
            Kind::Number(all) => all
                .iter()
                .find(|(v, _)| value.as_integer() == Some(*v))
                .map(|(_, l)| *l),
            Kind::Text => None,
        };
        match (known, value) {
            (Some(label), _) => label.to_owned(),
            (None, Value::Integer(secs)) => format!("{secs} seconds"),
            (None, Value::String(text)) => text,
            (None, other) => other.to_string(),
        }
    }
}

/// Write one setting to the config file, or remove its line (`None`) to go back to the default.
/// Keeps everything else in the file as it is, comments included.
pub fn save(path: &Path, setting: Setting, value: Option<&Value>) -> Result<()> {
    // Dotfile managers link the config: replace the file, not the link.
    let path = match std::fs::canonicalize(path) {
        Ok(real) => real,
        Err(_) if path.is_symlink() => bail!("the config file links to a missing file"),
        Err(_) => path.to_path_buf(),
    };
    let old = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).context("can't read the config file"),
    };
    let mut new = edit(&old, setting, value)?;
    if old.contains("\r\n") {
        // toml_edit writes plain newlines.
        new = new.replace("\r\n", "\n").replace('\n', "\r\n");
    }
    if new == old {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).context("can't create the config folder")?;
    }
    if std::fs::metadata(&path).is_ok_and(|m| m.permissions().readonly()) {
        bail!("the config file is read-only");
    }
    // Rename into place, so a crash or full disk never leaves half a config.
    let tmp = path.with_extension(format!("toml.{}.tmp", std::process::id()));
    let written = std::fs::write(&tmp, &new)
        .and_then(|()| match std::fs::metadata(&path) {
            Ok(m) => std::fs::set_permissions(&tmp, m.permissions()),
            Err(_) => Ok(()),
        })
        .and_then(|()| std::fs::rename(&tmp, &path));
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    written.context("can't write the config file")
}

fn edit(text: &str, setting: Setting, value: Option<&Value>) -> Result<String> {
    let mut doc: DocumentMut = text.parse().context("the config file has a syntax error")?;
    let (table, key) = setting.spec().path;
    let Some(value) = value else {
        if let Some(t) = doc.get_mut(table).and_then(|t| t.as_table_like_mut()) {
            t.remove(key);
        }
        return Ok(doc.to_string());
    };
    let mut new: toml_edit::Value = match value {
        Value::Boolean(b) => (*b).into(),
        Value::Integer(i) => (*i).into(),
        Value::String(s) => s.as_str().into(),
        other => bail!("can't save {other}"),
    };
    let table = doc
        .entry(table)
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .with_context(|| format!("`{table}` in the config file isn't a table"))?;
    match table.get_mut(key).and_then(|item| item.as_value_mut()) {
        Some(old) => {
            // Spacing and the comment after the value.
            *new.decor_mut() = old.decor().clone();
            *old = new;
        }
        None => {
            table.insert(key, toml_edit::value(new));
        }
    }
    Ok(doc.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_setting_reads_steps_and_labels() {
        let cfg = Config::default();
        for &s in Setting::ALL {
            let spec = s.spec();
            assert_eq!(s.get(&cfg), s.default_value(), "{}", spec.title);
            let count = match spec.kind {
                Kind::Switch => 2,
                Kind::Choice(all) => all.len(),
                Kind::Number(all) => all.len(),
                Kind::Text => continue,
            };
            // Stepping visits every valid value and comes back.
            let mut now = cfg.clone();
            let mut seen = Vec::new();
            for _ in 0..count {
                now = s.set(&now, s.step(&now, 1).unwrap()).unwrap();
                seen.push(s.label(&now));
            }
            assert_eq!(now, cfg);
            seen.sort();
            seen.dedup();
            assert_eq!(seen.len(), count, "{}: {seen:?}", spec.title);
            let back = s.set(&now, s.step(&now, 1).unwrap()).unwrap();
            assert_eq!(s.set(&back, s.step(&back, -1).unwrap()).unwrap(), cfg);
        }
        // A hand-written number that isn't offered.
        let odd = Setting::DoneBadges.set(&cfg, Value::Integer(90)).unwrap();
        assert_eq!(Setting::DoneBadges.label(&odd), "90 seconds");
        assert_eq!(Setting::DoneBadges.step(&odd, 1), Some(Value::Integer(600)));
    }

    #[test]
    fn editing_keeps_the_rest_of_the_file() {
        let text = "# mine\n[ui]\nicons = \"nerd\"  # looks nice\nsidebar_width = 30\n\n[keys]\n\"tab.new\" = [\"ctrl+shift+t\"]\n";
        let ascii = Value::String("ascii".into());
        assert_eq!(
            edit(text, Setting::Icons, Some(&ascii)).unwrap(),
            text.replace("\"nerd\"", "\"ascii\"")
        );
        let dark = Value::String("dark".into());
        let with_theme = edit(text, Setting::Theme, Some(&dark)).unwrap();
        assert!(with_theme.starts_with(text), "{with_theme}");
        assert!(
            with_theme.contains("[theme]\nname = \"dark\""),
            "{with_theme}"
        );
        assert_eq!(
            edit(text, Setting::Icons, None).unwrap(),
            text.replace("icons = \"nerd\"  # looks nice\n", "")
        );
        // Unusual but valid spellings, and nothing at all.
        for (text, want) in [
            (
                "ui = { icons = \"nerd\" }\n",
                "ui = { icons = \"ascii\" }\n",
            ),
            ("ui.icons = \"nerd\"\n", "ui.icons = \"ascii\"\n"),
            ("", "[ui]\nicons = \"ascii\"\n"),
        ] {
            assert_eq!(edit(text, Setting::Icons, Some(&ascii)).unwrap(), want);
        }
        assert!(edit("[ui\n", Setting::Icons, Some(&ascii)).is_err());
        assert!(edit("ui = 1\n", Setting::Icons, Some(&ascii)).is_err());
    }

    #[test]
    fn saving_follows_links_and_respects_read_only_files() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = std::env::temp_dir().join(format!("tui-rex-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let off = Value::Boolean(false);

        // Nothing exists yet, not even the folder.
        let real = dir.join("dotfiles/config.toml");
        save(&real, Setting::TabNumbers, Some(&off)).unwrap();
        std::fs::set_permissions(&real, PermissionsExt::from_mode(0o600)).unwrap();

        let link = dir.join("config.toml");
        symlink(&real, &link).unwrap();
        save(&link, Setting::Autostart, Some(&off)).unwrap();
        assert!(std::fs::symlink_metadata(&link).unwrap().is_symlink());
        let (cfg, warnings) = Config::load(Some(&link)).unwrap();
        assert!(!cfg.ui.tab_numbers && !cfg.connection.autostart);
        assert!(warnings.is_empty());
        let mode = std::fs::metadata(&real).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        std::fs::write(&real, "# windows\r\n[ui]\r\nicons = \"nerd\"\r\n").unwrap();
        save(&link, Setting::Icons, Some(&Value::String("ascii".into()))).unwrap();
        assert_eq!(
            std::fs::read_to_string(&real).unwrap(),
            "# windows\r\n[ui]\r\nicons = \"ascii\"\r\n"
        );

        std::fs::set_permissions(&real, PermissionsExt::from_mode(0o400)).unwrap();
        let before = std::fs::read_to_string(&real).unwrap();
        assert!(save(&link, Setting::Icons, None).is_err());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), before);
        assert_eq!(
            std::fs::read_dir(real.parent().unwrap()).unwrap().count(),
            1
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
