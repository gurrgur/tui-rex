use rexrs::api::session::{LayerBlock, Session, ViewLayoutNode, ViewResponse, Window};
use std::collections::{HashMap, HashSet};

pub const TERMINAL_CREATOR: &str = "com.superlogical.terminal";

/// Per-value sequence floors preventing a layout read (`session.view`) from discarding newer
/// live block values (`title`, `process`, `program_status`) and distinguishing read-back (`>=`)
/// from live reports (`>`).
#[derive(Clone, Debug, Default)]
pub struct SeqFloors {
    layout_floor: HashMap<String, u64>,
    block_value_floors: HashMap<(String, &'static str), u64>,
}

impl SeqFloors {
    pub fn record_layout_read(&mut self, session_id: &str, seq: u64) {
        let entry = self.layout_floor.entry(session_id.to_owned()).or_insert(0);
        *entry = (*entry).max(seq);
    }

    pub fn accept_layout_event(&mut self, session_id: &str, seq: u64) -> bool {
        let floor = self.layout_floor.get(session_id).copied().unwrap_or(0);
        if seq > floor {
            self.layout_floor.insert(session_id.to_owned(), seq);
            true
        } else {
            false
        }
    }

    /// Accept a read-back reply (`>=` floor) for a per-block value (`"title"`, `"process"`, `"status"`).
    pub fn accept_block_read(&mut self, block_id: &str, kind: &'static str, seq: u64) -> bool {
        let key = (block_id.to_owned(), kind);
        let floor = self.block_value_floors.get(&key).copied().unwrap_or(0);
        if seq >= floor {
            self.block_value_floors.insert(key, seq);
            true
        } else {
            false
        }
    }

    /// Accept a live block event (`>` floor) for a per-block value.
    pub fn accept_block_report(&mut self, block_id: &str, kind: &'static str, seq: u64) -> bool {
        let key = (block_id.to_owned(), kind);
        let floor = self.block_value_floors.get(&key).copied().unwrap_or(0);
        if seq > floor {
            self.block_value_floors.insert(key, seq);
            true
        } else {
            false
        }
    }

    pub fn reset(&mut self) {
        self.layout_floor.clear();
        self.block_value_floors.clear();
    }
}

/// Targeted recovery action derived from a server `event_dropped` notification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DropRecovery {
    RefetchView {
        session_id: String,
    },
    RefetchBlockValue {
        session_id: String,
        block_id: String,
        event_name: Option<String>,
    },
    RefetchSessionList,
    Ignore,
}

pub fn classify_event_dropped(
    session_id: Option<&str>,
    payload: &serde_json::Value,
) -> DropRecovery {
    let event_type = payload["event_type"].as_str().unwrap_or("");
    let sid = payload["session_id"]
        .as_str()
        .or(session_id)
        .map(str::to_owned);
    match event_type {
        "session_view_changed"
        | "window_created"
        | "window_closed"
        | "window_label_changed"
        | "active_window_changed"
        | "block_owner_changed"
        | "block_closed" => match sid {
            Some(session_id) => DropRecovery::RefetchView { session_id },
            None => DropRecovery::RefetchSessionList,
        },
        "block_event" => {
            if let (Some(session_id), Some(block_id)) =
                (sid, payload["block_id"].as_str().map(str::to_owned))
            {
                DropRecovery::RefetchBlockValue {
                    session_id,
                    block_id,
                    event_name: payload["block_event_name"].as_str().map(str::to_owned),
                }
            } else {
                DropRecovery::Ignore
            }
        }
        "session_created" | "session_destroyed" | "session_moved" | "session_label_changed" => {
            DropRecovery::RefetchSessionList
        }
        _ => DropRecovery::Ignore,
    }
}

/// Summary of the focused block selected for rendering and keyboard input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveTarget {
    pub session_id: String,
    pub session_label: String,
    pub window_id: String,
    pub window_label: String,
    pub block_id: String,
    pub block_label: String,
    pub creator_name: String,
    pub owner: Option<String>,
    pub is_terminal: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionItem {
    pub session_id: String,
    pub label: String,
    pub active: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowTab {
    pub window_id: String,
    pub label: String,
    pub active: bool,
    pub zoomed: bool,
    pub pane_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneInfo {
    pub block_id: String,
    pub label: String,
    pub creator_name: String,
    pub flavor: String,
    pub owner: Option<String>,
    pub owned_by_self: bool,
    pub is_terminal: bool,
    pub description: Option<String>,
    pub stream_error: Option<String>,
}

#[derive(Default)]
pub struct HostState {
    pub client_id: String,
    pub sessions: Vec<Session>,
    pub views: HashMap<String, ViewResponse>,
    pub attached_sessions: HashSet<String>,
    pub active_session_id: Option<String>,
    pub active_window_id: Option<String>,
    pub active_block_id: Option<String>,
    /// Per-session last-visited window ID for `prefix+Tab` toggle.
    pub previous_window_by_session: HashMap<String, String>,
    /// Cached descriptions from `session.describe_block` for non-terminal blocks.
    pub block_descriptions: HashMap<String, String>,
    pub seq_floors: SeqFloors,
    /// Echo suppression for self-initiated focus/ownership requests.
    pub pending_self_focus: Option<String>,
}

impl HostState {
    pub fn apply_view(&mut self, session_id: &str, view: ViewResponse, seq: u64) -> bool {
        self.seq_floors.record_layout_read(session_id, seq);
        if let Some(existing) = self.views.get(session_id)
            && view.revision < existing.revision
        {
            return false;
        }
        // Keep session list label in sync when view carries an updated label.
        if let Some(ref lbl) = view.label
            && let Some(s) = self
                .sessions
                .iter_mut()
                .find(|s| s.session_id == session_id)
        {
            s.label = lbl.clone();
        }
        self.views.insert(session_id.to_owned(), view);
        self.reconcile_selection();
        true
    }

    pub fn update_block_owner(&mut self, session_id: &str, block_id: &str, owner: Option<String>) {
        let Some(view) = self.views.get_mut(session_id) else {
            return;
        };
        for win in &mut view.windows {
            for layer in &mut win.layers {
                for block in &mut layer.blocks {
                    if block.block_id.as_deref() == Some(block_id) {
                        block.owner = owner.clone();
                    }
                }
            }
        }
    }

    pub fn remove_session(&mut self, session_id: &str) {
        self.sessions.retain(|s| s.session_id != session_id);
        self.views.remove(session_id);
        self.attached_sessions.remove(session_id);
        self.previous_window_by_session.remove(session_id);
        if self.active_session_id.as_deref() == Some(session_id) {
            self.active_session_id = None;
            self.active_window_id = None;
            self.active_block_id = None;
        }
        self.reconcile_selection();
    }

    /// Select a local window within the active session, recording the previous window for `prefix+Tab`.
    pub fn select_local_window(&mut self, window_id: String) -> bool {
        let Some(sid) = self.active_session_id.clone() else {
            return false;
        };
        let Some(view) = self.views.get(&sid) else {
            return false;
        };
        if !view
            .windows
            .iter()
            .any(|w| w.window_id.as_deref() == Some(window_id.as_str()))
        {
            return false;
        }
        if let Some(prev) = self.active_window_id.as_deref()
            && prev != window_id
        {
            self.previous_window_by_session
                .insert(sid, prev.to_owned());
        }
        self.active_window_id = Some(window_id);
        self.active_block_id = None;
        self.reconcile_selection();
        true
    }

    pub fn select_last_window(&mut self) -> bool {
        let Some(sid) = self.active_session_id.clone() else {
            return false;
        };
        let Some(prev) = self.previous_window_by_session.get(&sid).cloned() else {
            return false;
        };
        self.select_local_window(prev)
    }

    pub fn active_session_is_empty(&self) -> bool {
        let Some(sid) = self.active_session_id.as_deref() else {
            return false;
        };
        self.views
            .get(sid)
            .is_some_and(|view| view.windows.is_empty())
    }

    pub fn active_session_label(&self) -> Option<String> {
        let sid = self.active_session_id.as_deref()?;
        // Prefer `sessions[].label` (kept fresh on `session_label_changed`) over `view.label`.
        self.sessions
            .iter()
            .find(|s| s.session_id == sid)
            .map(|s| s.label.clone())
            .filter(|s| !s.is_empty())
            .or_else(|| {
                self.views
                    .get(sid)
                    .and_then(|v| v.label.clone())
                    .filter(|s| !s.is_empty())
            })
            .or_else(|| Some(short_id(sid)))
    }

    /// Raw session label (empty if server assigned no explicit label) for rename pre-fill.
    pub fn active_session_raw_label(&self) -> Option<String> {
        let sid = self.active_session_id.as_deref()?;
        self.sessions
            .iter()
            .find(|s| s.session_id == sid)
            .map(|s| s.label.clone())
            .or_else(|| self.views.get(sid).and_then(|v| v.label.clone()))
    }

    pub fn active_view_revision(&self) -> u64 {
        self.active_session_id
            .as_deref()
            .and_then(|sid| self.views.get(sid))
            .map_or(0, |v| v.revision)
    }

    /// Ensure local active session/window/block points to an existing entity if possible.
    pub fn reconcile_selection(&mut self) {
        let session_valid = self
            .active_session_id
            .as_deref()
            .is_some_and(|id| self.views.contains_key(id));
        if !session_valid {
            self.active_session_id = self
                .sessions
                .iter()
                .find(|s| self.views.contains_key(&s.session_id))
                .map(|s| s.session_id.clone())
                .or_else(|| {
                    let mut ids: Vec<&String> = self.views.keys().collect();
                    ids.sort();
                    ids.first().copied().cloned()
                });
            self.active_window_id = None;
            self.active_block_id = None;
        }

        let Some(sid) = self.active_session_id.as_deref() else {
            return;
        };
        let Some(view) = self.views.get(sid) else {
            return;
        };

        let win_valid = self.active_window_id.as_deref().is_some_and(|wid| {
            view.windows
                .iter()
                .any(|w| w.window_id.as_deref() == Some(wid))
        });
        if !win_valid {
            self.active_window_id = view
                .active_window_id
                .clone()
                .filter(|wid| {
                    view.windows
                        .iter()
                        .any(|w| w.window_id.as_deref() == Some(wid.as_str()))
                })
                .or_else(|| view.windows.first().and_then(|w| w.window_id.clone()));
            self.active_block_id = None;
        }

        let Some(wid) = self.active_window_id.as_deref() else {
            return;
        };
        let Some(win) = view
            .windows
            .iter()
            .find(|w| w.window_id.as_deref() == Some(wid))
        else {
            return;
        };

        // If the tiled layer is zoomed, local active focus must follow the zoomed block so keys
        // never go to a hidden pane.
        if let Some(zoomed) = win.tiled_zoomed_block_id.as_deref()
            && find_tiled_block_in_window(win, zoomed).is_some()
        {
            self.active_block_id = Some(zoomed.to_owned());
            return;
        }

        let block_valid = self
            .active_block_id
            .as_deref()
            .is_some_and(|bid| find_tiled_block_in_window(win, bid).is_some());
        if !block_valid {
            self.active_block_id = win
                .focused_block_id
                .clone()
                .filter(|bid| find_tiled_block_in_window(win, bid).is_some())
                .or_else(|| first_tiled_block_in_window(win).and_then(|b| b.block_id.clone()));
        }
    }

    pub fn has_block_in_active_window(&self, block_id: &str) -> bool {
        self.active_window()
            .is_some_and(|w| find_tiled_block_in_window(w, block_id).is_some())
    }

    pub fn active_window(&self) -> Option<&Window> {
        let sid = self.active_session_id.as_deref()?;
        let view = self.views.get(sid)?;
        let wid = self.active_window_id.as_deref()?;
        view.windows
            .iter()
            .find(|w| w.window_id.as_deref() == Some(wid))
    }

    pub fn active_layout_root(&self) -> Option<ViewLayoutNode> {
        let win = self.active_window()?;
        win.layers
            .iter()
            .find(|l| l.kind == "tiled")
            .or_else(|| win.layers.first())
            .and_then(|l| l.layout.clone())
    }

    /// Zoom state comes strictly from `tiled_zoomed_block_id` until floating layers land in Phase 4.
    pub fn active_zoomed_block_id(&self) -> Option<String> {
        let win = self.active_window()?;
        win.tiled_zoomed_block_id.clone()
    }

    pub fn session_items(&self) -> Vec<SessionItem> {
        let active_sid = self.active_session_id.as_deref();
        let mut items: Vec<SessionItem> = self
            .sessions
            .iter()
            .map(|s| {
                let label = if !s.label.is_empty() {
                    s.label.clone()
                } else {
                    short_id(&s.session_id)
                };
                SessionItem {
                    session_id: s.session_id.clone(),
                    label,
                    active: active_sid == Some(s.session_id.as_str()),
                }
            })
            .collect();
        // Include any attached session not yet reflected in `sessions`.
        for (sid, view) in &self.views {
            if !items.iter().any(|i| &i.session_id == sid) {
                items.push(SessionItem {
                    session_id: sid.clone(),
                    label: view
                        .label
                        .clone()
                        .filter(|l| !l.is_empty())
                        .unwrap_or_else(|| short_id(sid)),
                    active: active_sid == Some(sid.as_str()),
                });
            }
        }
        items
    }

    pub fn window_tabs(&self) -> Vec<WindowTab> {
        let Some(sid) = self.active_session_id.as_deref() else {
            return Vec::new();
        };
        let Some(view) = self.views.get(sid) else {
            return Vec::new();
        };
        let active_wid = self.active_window_id.as_deref();
        view.windows
            .iter()
            .filter_map(|w| {
                let wid = w.window_id.clone()?;
                let label = w
                    .label
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| short_id(&wid));
                let pane_count = tiled_layer(w).map_or(0, |l| l.blocks.len());
                let zoomed = w.tiled_zoomed_block_id.is_some();
                Some(WindowTab {
                    active: active_wid == Some(wid.as_str()),
                    window_id: wid,
                    label,
                    zoomed,
                    pane_count,
                })
            })
            .collect()
    }

    pub fn active_window_panes(&self, stream_errors: &HashMap<String, String>) -> HashMap<String, PaneInfo> {
        let mut map = HashMap::new();
        let Some(win) = self.active_window() else {
            return map;
        };
        let Some(layer) = tiled_layer(win) else {
            return map;
        };
        for block in &layer.blocks {
                let Some(bid) = block.block_id.clone() else {
                    continue;
                };
                let creator_name = block.creator_name.clone().unwrap_or_default();
                let label = block
                    .label
                    .clone()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| short_id(&bid));
                let owned_by_self = block.owner.as_deref() == Some(self.client_id.as_str());
                let is_terminal = creator_name == TERMINAL_CREATOR;
                map.insert(
                    bid.clone(),
                    PaneInfo {
                        block_id: bid.clone(),
                        label,
                        creator_name,
                        flavor: block.flavor.clone().unwrap_or_default(),
                        owner: block.owner.clone(),
                        owned_by_self,
                        is_terminal,
                        description: self.block_descriptions.get(&bid).cloned(),
                        stream_error: stream_errors.get(&bid).cloned(),
                    },
                );
            }
        map
    }

    pub fn active_target(&self) -> Option<ActiveTarget> {
        let sid = self.active_session_id.as_deref()?;
        let view = self.views.get(sid)?;
        let wid = self.active_window_id.as_deref()?;
        let win = view
            .windows
            .iter()
            .find(|w| w.window_id.as_deref() == Some(wid))?;
        let bid = self.active_block_id.as_deref()?;
        let block = find_tiled_block_in_window(win, bid)?;

        let session_label = self
            .active_session_label()
            .unwrap_or_else(|| short_id(sid));
        let window_label = win
            .label
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| short_id(wid));
        let block_label = block
            .label
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| short_id(bid));
        let creator_name = block.creator_name.clone().unwrap_or_default();

        Some(ActiveTarget {
            session_id: sid.to_owned(),
            session_label,
            window_id: wid.to_owned(),
            window_label,
            block_id: bid.to_owned(),
            block_label,
            is_terminal: creator_name == TERMINAL_CREATOR,
            creator_name,
            owner: block.owner.clone(),
        })
    }

    pub fn visible_terminal_block_ids(&self) -> Vec<String> {
        let Some(win) = self.active_window() else {
            return Vec::new();
        };
        if let Some(zoomed) = win.tiled_zoomed_block_id.as_deref() {
            if let Some(b) = find_tiled_block_in_window(win, zoomed)
                && b.creator_name.as_deref() == Some(TERMINAL_CREATOR)
            {
                return vec![zoomed.to_owned()];
            }
            return Vec::new();
        }
        let Some(layer) = tiled_layer(win) else {
            return Vec::new();
        };
        layer
            .blocks
            .iter()
            .filter(|b| b.creator_name.as_deref() == Some(TERMINAL_CREATOR))
            .filter_map(|b| b.block_id.clone())
            .collect()
    }

    pub fn visible_non_terminal_block_ids(&self) -> Vec<String> {
        let Some(win) = self.active_window() else {
            return Vec::new();
        };
        let Some(layer) = tiled_layer(win) else {
            return Vec::new();
        };
        layer
            .blocks
            .iter()
            .filter(|b| b.creator_name.as_deref() != Some(TERMINAL_CREATOR))
            .filter_map(|b| b.block_id.clone())
            .collect()
    }
}

fn tiled_layer(win: &Window) -> Option<&rexrs::api::session::Layer> {
    win.layers
        .iter()
        .find(|l| l.kind == "tiled")
        .or_else(|| win.layers.first())
}

fn find_tiled_block_in_window<'a>(win: &'a Window, block_id: &str) -> Option<&'a LayerBlock> {
    tiled_layer(win)?
        .blocks
        .iter()
        .find(|b| b.block_id.as_deref() == Some(block_id))
}

fn first_tiled_block_in_window(win: &Window) -> Option<&LayerBlock> {
    let layer = tiled_layer(win)?;
    layer
        .blocks
        .iter()
        .find(|b| b.creator_name.as_deref() == Some(TERMINAL_CREATOR))
        .or_else(|| layer.blocks.first())
}

fn short_id(id: &str) -> String {
    let tail = id.rsplit_once(':').map_or(id, |(_, rest)| rest);
    tail.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rexrs::api::session::Layer;

    #[test]
    fn per_value_seq_floors_do_not_drop_live_block_reports_on_layout_read() {
        let mut floors = SeqFloors::default();
        floors.record_layout_read("s1", 100);
        assert!(!floors.accept_layout_event("s1", 100));
        assert!(floors.accept_layout_event("s1", 101));

        assert!(floors.accept_block_report("b1", "status", 95));
        assert!(floors.accept_block_read("b1", "status", 95));
        assert!(!floors.accept_block_report("b1", "status", 95));
        assert!(floors.accept_block_report("b1", "status", 96));
    }

    #[test]
    fn classifies_event_dropped_targets() {
        assert_eq!(
            classify_event_dropped(
                Some("s1"),
                &serde_json::json!({"event_type": "session_view_changed"})
            ),
            DropRecovery::RefetchView {
                session_id: "s1".into()
            }
        );
        assert_eq!(
            classify_event_dropped(
                Some("s1"),
                &serde_json::json!({
                    "event_type": "block_event",
                    "block_id": "b1",
                    "block_event_name": "program_status_changed"
                })
            ),
            DropRecovery::RefetchBlockValue {
                session_id: "s1".into(),
                block_id: "b1".into(),
                event_name: Some("program_status_changed".into())
            }
        );
    }

    #[test]
    fn reconciles_active_target_and_last_window_toggle() {
        let mut st = HostState::default();
        let make_win = |wid: &str, bid: &str, label: &str| Window {
            window_id: Some(wid.into()),
            label: Some(label.into()),
            focused_block_id: Some(bid.into()),
            layers: vec![Layer {
                kind: "tiled".into(),
                blocks: vec![LayerBlock {
                    block_id: Some(bid.into()),
                    label: Some("shell".into()),
                    creator_name: Some(TERMINAL_CREATOR.into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        let view = ViewResponse {
            revision: 1,
            session_id: Some("session:abc".into()),
            label: Some("work".into()),
            active_window_id: Some("win:1".into()),
            windows: vec![make_win("win:1", "blk:1", "one"), make_win("win:2", "blk:2", "two")],
        };
        st.apply_view("session:abc", view, 5);
        assert_eq!(st.active_window_id.as_deref(), Some("win:1"));
        assert!(st.select_local_window("win:2".into()));
        assert_eq!(st.active_window_id.as_deref(), Some("win:2"));
        assert!(st.select_last_window());
        assert_eq!(st.active_window_id.as_deref(), Some("win:1"));
    }
}
