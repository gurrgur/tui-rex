use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Ephemeral UI state persisted at `${XDG_STATE_HOME:-~/.local/state}/tui-rex/state.json`
/// so restarting `tui-rex` reopens the user's last viewed host/session/window.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct UiStateStore {
    pub last_endpoint: Option<String>,
    pub last_host_id: Option<String>,
    pub last_session_id: Option<String>,
    pub last_window_id: Option<String>,
    pub sidebar_visible: Option<bool>,
    pub sidebar_width: Option<u16>,
    pub agents_collapsed: Option<bool>,
}

impl UiStateStore {
    pub fn default_path() -> Option<PathBuf> {
        if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
            && !xdg.trim().is_empty()
        {
            return Some(PathBuf::from(xdg).join("tui-rex/state.json"));
        }
        std::env::var("HOME")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .map(|h| PathBuf::from(h).join(".local/state/tui-rex/state.json"))
    }

    pub fn load_default() -> Self {
        Self::default_path()
            .map(|p| Self::load(&p))
            .unwrap_or_default()
    }

    pub fn load(path: &Path) -> Self {
        let Ok(text) = std::fs::read_to_string(path) else {
            return Self::default();
        };
        serde_json::from_str(&text).unwrap_or_default()
    }

    pub fn save_default(&self) {
        if let Some(path) = Self::default_path() {
            let _ = self.save(&path);
        }
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::write(&tmp, json)?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_state_store_and_handles_missing_file() {
        let dir = std::env::temp_dir().join(format!("tui-rex-state-test-{}", std::process::id()));
        let path = dir.join("state.json");
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(UiStateStore::load(&path), UiStateStore::default());

        let st = UiStateStore {
            last_endpoint: Some("unix:///tmp/rex.sock".into()),
            last_host_id: Some("local".into()),
            last_session_id: Some("session:1".into()),
            last_window_id: Some("window:2".into()),
            sidebar_visible: Some(false),
            sidebar_width: Some(28),
            agents_collapsed: Some(true),
        };
        st.save(&path).unwrap();
        assert_eq!(UiStateStore::load(&path), st);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
