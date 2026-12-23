use crate::rex::activity::{
    ActivityStore, BlockedKind, GotoEntry, ProgramState, TerminalProgress, rollup_group,
};
use rexrs::api::session::{LayerBlock, Session, ViewLayoutNode, ViewResponse, Window};
use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, atomic::AtomicU64},
    time::Instant,
};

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

    /// Accept a read-back reply (`>=` floor) for a per-block value (`"title"`, `"process"`, `"status"`, `"pwd"`).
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

    pub fn remove_block(&mut self, block_id: &str) {
        self.block_value_floors
            .retain(|(bid, _), _| bid != block_id);
    }

    pub fn retain_blocks(&mut self, live: &HashSet<String>) {
        self.block_value_floors
            .retain(|(bid, _), _| live.contains(bid));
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
    pub state: ProgramState,
    pub attention_state: Option<ProgramState>,
    pub blocked_kind: Option<BlockedKind>,
    pub progress: Option<TerminalProgress>,
    pub unseen_bell: bool,
    pub attention_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WindowTab {
    pub window_id: String,
    pub label: String,
    pub named: bool,
    pub active: bool,
    pub zoomed: bool,
    pub pane_count: usize,
    pub state: ProgramState,
    pub blocked_kind: Option<BlockedKind>,
    pub progress: Option<TerminalProgress>,
    pub unseen_bell: bool,
    /// Tiled block to place moved panes beside: the window's focused block if tiled, else its
    /// first tiled block (`None` = no tiled layout).
    pub anchor_block_id: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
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
    pub state: ProgramState,
    pub blocked_kind: Option<BlockedKind>,
    pub app_name: Option<String>,
    pub status_msg: Option<String>,
    pub process_name: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub progress: Option<TerminalProgress>,
    pub unseen_bell: bool,
    pub shell_idle: bool,
    pub exited: bool,
    /// When this pane belongs to a Rex floating layer, holds its `layer_id`.
    pub floating_layer_id: Option<String>,
}

/// Snapshot metadata for a Rex floating layer in the active window (back-to-front z-order).
#[derive(Clone, Debug)]
pub struct FloatingLayerInfo {
    pub layer_id: String,
    pub bounds: [f64; 4],
    pub minimized: bool,
    pub layout_root: Option<ViewLayoutNode>,
    pub block_ids: Vec<String>,
    pub title: String,
}

pub struct HostState {
    pub client_id: String,
    pub sessions: Vec<Session>,
    pub views: HashMap<String, ViewResponse>,
    pub attached_sessions: HashSet<String>,
    pub active_session_id: Option<String>,
    pub active_window_id: Option<String>,
    pub active_block_id: Option<String>,
    /// Per-session last-visited window ID for the `tab.last` toggle.
    pub previous_window_by_session: HashMap<String, String>,
    /// Cached descriptions from `session.describe_block` for non-terminal blocks.
    pub block_descriptions: HashMap<String, String>,
    /// Terminal blocks whose initial `program_status` was hydrated.
    pub status_hydrated_blocks: HashSet<String>,
    /// Terminal blocks whose full activity (`process`/`title`/`pwd`) was hydrated.
    pub full_hydrated_blocks: HashSet<String>,
    pub activity: ActivityStore,
    pub seq_floors: SeqFloors,
    pub pending_self_focus: Option<String>,
    /// Blocks-per-window limit learned from a `conflict`; reset on reconnect.
    pub block_limit: Option<usize>,
}

impl Default for HostState {
    fn default() -> Self {
        Self::new(3600)
    }
}

impl HostState {
    /// Unseen `Done` badges fade after `ttl_secs`, which may change later.
    pub fn sharing_ttl(ttl_secs: Arc<AtomicU64>) -> Self {
        let mut state = Self::new(0);
        state.activity.done_ttl_secs = ttl_secs;
        state
    }

    pub fn new(done_badge_ttl_secs: u64) -> Self {
        Self {
            client_id: String::new(),
            sessions: Vec::new(),
            views: HashMap::new(),
            attached_sessions: HashSet::new(),
            active_session_id: None,
            active_window_id: None,
            active_block_id: None,
            previous_window_by_session: HashMap::new(),
            block_descriptions: HashMap::new(),
            status_hydrated_blocks: HashSet::new(),
            full_hydrated_blocks: HashSet::new(),
            activity: ActivityStore::new(done_badge_ttl_secs),
            seq_floors: SeqFloors::default(),
            pending_self_focus: None,
            block_limit: None,
        }
    }

    pub fn apply_view(&mut self, session_id: &str, view: ViewResponse, seq: u64) -> bool {
        self.seq_floors.record_layout_read(session_id, seq);
        if let Some(existing) = self.views.get(session_id)
            && view.revision < existing.revision
        {
            return false;
        }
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
        self.prune_dead_block_metadata();
        true
    }

    fn prune_dead_block_metadata(&mut self) {
        let live: HashSet<String> = self
            .views
            .values()
            .flat_map(|v| v.windows.iter())
            .filter_map(tiled_layer)
            .flat_map(|l| l.blocks.iter())
            .filter_map(|b| b.block_id.clone())
            .collect();
        self.status_hydrated_blocks.retain(|bid| live.contains(bid));
        self.full_hydrated_blocks.retain(|bid| live.contains(bid));
        self.block_descriptions.retain(|bid, _| live.contains(bid));
        self.activity.retain_blocks(&live);
        self.seq_floors.retain_blocks(&live);
    }

    pub fn block_exists_in_any_view(&self, block_id: &str) -> bool {
        self.views
            .values()
            .flat_map(|v| v.windows.iter())
            .filter_map(tiled_layer)
            .flat_map(|l| l.blocks.iter())
            .any(|b| b.block_id.as_deref() == Some(block_id))
    }

    /// Find which window holds `block_id` inside `session_id` (handles moved blocks).
    pub fn find_window_for_block(&self, session_id: &str, block_id: &str) -> Option<String> {
        let view = self.views.get(session_id)?;
        for win in &view.windows {
            if find_tiled_block_in_window(win, block_id).is_some() {
                return win.window_id.clone();
            }
        }
        None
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
        if let Some(old_view) = self.views.remove(session_id) {
            for win in &old_view.windows {
                for layer in &win.layers {
                    for b in &layer.blocks {
                        if let Some(bid) = b.block_id.as_deref() {
                            self.activity.remove_block(bid);
                            self.seq_floors.remove_block(bid);
                            self.status_hydrated_blocks.remove(bid);
                            self.full_hydrated_blocks.remove(bid);
                            self.block_descriptions.remove(bid);
                        }
                    }
                }
            }
        }
        self.sessions.retain(|s| s.session_id != session_id);
        self.attached_sessions.remove(session_id);
        self.previous_window_by_session.remove(session_id);
        if self.active_session_id.as_deref() == Some(session_id) {
            self.active_session_id = None;
            self.active_window_id = None;
            self.active_block_id = None;
        }
        self.reconcile_selection();
    }

    /// `(session, block)` of every known terminal pane, in all sessions.
    pub fn terminal_blocks(&self) -> impl Iterator<Item = (&str, &str)> {
        self.views.iter().flat_map(|(sid, view)| {
            view.windows
                .iter()
                .flat_map(|w| &w.layers)
                .flat_map(|l| &l.blocks)
                .filter(|b| b.creator_name.as_deref() == Some(TERMINAL_CREATOR))
                .filter_map(move |b| Some((sid.as_str(), b.block_id.as_deref()?)))
        })
    }

    /// Return `(session_id, block_id)` pairs needing full hydration in the active session first,
    /// or across all sessions when `all_sessions` is true (e.g., when Goto picker opens).
    pub fn unhydrated_full_blocks(&self, all_sessions: bool) -> Vec<(String, String)> {
        let mut out = Vec::new();
        let sids: Vec<String> = if all_sessions {
            self.ordered_session_ids()
        } else {
            self.active_session_id.iter().cloned().collect()
        };
        for sid in sids {
            let Some(view) = self.views.get(&sid) else {
                continue;
            };
            for win in &view.windows {
                let Some(layer) = tiled_layer(win) else {
                    continue;
                };
                for b in &layer.blocks {
                    if b.creator_name.as_deref() == Some(TERMINAL_CREATOR)
                        && let Some(bid) = b.block_id.as_deref()
                        && !self.full_hydrated_blocks.contains(bid)
                    {
                        out.push((sid.clone(), bid.to_owned()));
                    }
                }
            }
        }
        out
    }

    /// Return `(session_id, block_id)` pairs across background sessions needing lightweight
    /// `program_status`-only hydration for sidebar rollups.
    pub fn unhydrated_background_status_blocks(&self) -> Vec<(String, String)> {
        let active_sid = self.active_session_id.as_deref();
        let mut out = Vec::new();
        for sid in self.ordered_session_ids() {
            if Some(sid.as_str()) == active_sid {
                continue;
            }
            let Some(view) = self.views.get(&sid) else {
                continue;
            };
            for win in &view.windows {
                let Some(layer) = tiled_layer(win) else {
                    continue;
                };
                for b in &layer.blocks {
                    if b.creator_name.as_deref() == Some(TERMINAL_CREATOR)
                        && let Some(bid) = b.block_id.as_deref()
                        && !self.status_hydrated_blocks.contains(bid)
                    {
                        out.push((sid.clone(), bid.to_owned()));
                    }
                }
            }
        }
        out
    }

    /// Select a local window within the active session, recording the previous window for `tab.last`.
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
            self.previous_window_by_session.insert(sid, prev.to_owned());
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

    /// Mark every currently visible block in the active window (focused AND visible splits) as seen.
    pub fn mark_visible_blocks_seen(&mut self) {
        let visible = self.visible_terminal_block_ids();
        for bid in visible {
            self.activity.mark_block_seen(&bid);
        }
        if let Some(bid) = self.active_block_id.clone() {
            self.activity.mark_block_seen(&bid);
        }
    }

    pub fn is_block_visible(&self, block_id: &str) -> bool {
        if self.active_block_id.as_deref() == Some(block_id) {
            return true;
        }
        self.visible_terminal_block_ids()
            .iter()
            .any(|id| id == block_id)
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

        // If a floating block is zoomed, it covers the window in front of every layer.
        if let Some(zoomed) = win.zoomed_block_id.as_deref()
            && win.tiled_zoomed_block_id.as_deref() != Some(zoomed)
            && find_visible_block_in_window(win, zoomed).is_some()
        {
            self.active_block_id = Some(zoomed.to_owned());
            return;
        }

        // If the tiled layer is zoomed, keep focus on it unless the user is focused on a visible
        // floating layer block.
        if let Some(zoomed) = win.tiled_zoomed_block_id.as_deref()
            && find_tiled_block_in_window(win, zoomed).is_some()
        {
            let in_visible_float = self
                .active_block_id
                .as_deref()
                .is_some_and(|bid| find_visible_floating_block_in_window(win, bid).is_some());
            if !in_visible_float {
                self.active_block_id = Some(zoomed.to_owned());
                return;
            }
        }

        let block_valid = self
            .active_block_id
            .as_deref()
            .is_some_and(|bid| find_visible_block_in_window(win, bid).is_some());
        if !block_valid {
            self.active_block_id = win
                .focused_block_id
                .clone()
                .filter(|bid| find_visible_block_in_window(win, bid).is_some())
                .or_else(|| first_visible_block_in_window(win).and_then(|b| b.block_id.clone()));
        }
    }

    pub fn has_block_in_active_window(&self, block_id: &str) -> bool {
        self.active_window()
            .is_some_and(|w| find_visible_block_in_window(w, block_id).is_some())
    }

    pub fn active_window(&self) -> Option<&Window> {
        let sid = self.active_session_id.as_deref()?;
        let view = self.views.get(sid)?;
        let wid = self.active_window_id.as_deref()?;
        view.windows
            .iter()
            .find(|w| w.window_id.as_deref() == Some(wid))
    }

    /// Tiled layout per window of the active session.
    pub fn window_layouts(&self) -> HashMap<String, ViewLayoutNode> {
        let Some(view) = self
            .active_session_id
            .as_deref()
            .and_then(|sid| self.views.get(sid))
        else {
            return HashMap::new();
        };
        view.windows
            .iter()
            .filter_map(|w| Some((w.window_id.clone()?, tiled_layer(w)?.layout.clone()?)))
            .collect()
    }

    /// Window containing `block_id` (any session).
    pub fn window_id_of(&self, block_id: &str) -> Option<String> {
        self.views
            .values()
            .flat_map(|v| v.windows.iter())
            .find_map(|w| {
                w.layers
                    .iter()
                    .flat_map(|l| l.blocks.iter())
                    .any(|b| b.block_id.as_deref() == Some(block_id))
                    .then(|| w.window_id.clone())
                    .flatten()
            })
    }

    /// Number of blocks in the window containing `block_id` (any session).
    pub fn window_block_count_of(&self, block_id: &str) -> Option<usize> {
        self.views
            .values()
            .flat_map(|v| v.windows.iter())
            .find_map(|w| {
                let blocks = w.layers.iter().flat_map(|l| l.blocks.iter());
                blocks
                    .clone()
                    .any(|b| b.block_id.as_deref() == Some(block_id))
                    .then(|| blocks.count())
            })
    }

    pub fn active_layout_root(&self) -> Option<ViewLayoutNode> {
        let win = self.active_window()?;
        tiled_layer(win).and_then(|l| l.layout.clone())
    }

    pub fn active_zoomed_block_id(&self) -> Option<String> {
        let win = self.active_window()?;
        win.tiled_zoomed_block_id.clone()
    }

    /// When a block inside a floating layer is zoomed (`zoomed_block_id != tiled_zoomed_block_id`),
    /// returns that block ID so the renderer draws it full-viewport above all layers.
    pub fn active_floating_zoomed_block_id(&self) -> Option<String> {
        let win = self.active_window()?;
        let z = win.zoomed_block_id.as_ref()?;
        if win.tiled_zoomed_block_id.as_deref() == Some(z.as_str()) {
            None
        } else {
            Some(z.clone())
        }
    }

    /// Floating layers in the active window in back-to-front z-order (API >= 13).
    pub fn active_floating_layers(&self) -> Vec<FloatingLayerInfo> {
        let Some(win) = self.active_window() else {
            return Vec::new();
        };
        win.layers
            .iter()
            .filter(|l| is_floating_layer(l))
            .filter_map(|l| {
                let lid = l.layer_id.clone()?;
                let bounds = parse_layer_bounds(&l.bounds);
                let minimized = is_layer_minimized(l);
                let block_ids: Vec<String> =
                    l.blocks.iter().filter_map(|b| b.block_id.clone()).collect();
                let title = l
                    .blocks
                    .first()
                    .and_then(|b| {
                        b.label
                            .clone()
                            .filter(|s| !s.is_empty())
                            .or_else(|| b.block_id.as_deref().map(short_id))
                    })
                    .unwrap_or_else(|| short_id(&lid));
                Some(FloatingLayerInfo {
                    layer_id: lid,
                    bounds,
                    minimized,
                    layout_root: l.layout.clone(),
                    block_ids,
                    title,
                })
            })
            .collect()
    }

    /// Find the minimized floating layer containing `block_id` (if any), so jumping to a block in a
    /// minimized layer can restore it first.
    pub fn minimized_layer_for_block(&self, session_id: &str, block_id: &str) -> Option<String> {
        let view = self.views.get(session_id)?;
        for win in &view.windows {
            for layer in &win.layers {
                if is_floating_layer(layer)
                    && is_layer_minimized(layer)
                    && layer
                        .blocks
                        .iter()
                        .any(|b| b.block_id.as_deref() == Some(block_id))
                {
                    return layer.layer_id.clone();
                }
            }
        }
        None
    }

    pub fn session_items(&self, now: Instant) -> Vec<SessionItem> {
        let active_sid = self.active_session_id.as_deref();
        let ordered_ids = self.ordered_session_ids();
        ordered_ids
            .into_iter()
            .map(|sid| {
                let label = self.session_label_for(&sid);
                let summaries: Vec<_> = self
                    .views
                    .get(&sid)
                    .into_iter()
                    .flat_map(|v| v.windows.iter())
                    .flat_map(|w| w.layers.iter())
                    .flat_map(|l| l.blocks.iter())
                    .filter_map(|b| b.block_id.as_deref())
                    .map(|bid| self.activity.summary(bid, now))
                    .collect();
                let rollup = rollup_group(&summaries);
                SessionItem {
                    active: active_sid == Some(sid.as_str()),
                    session_id: sid,
                    label,
                    state: rollup.state,
                    attention_state: rollup.attention_state,
                    blocked_kind: rollup.blocked_kind,
                    progress: rollup.progress,
                    unseen_bell: rollup.unseen_bell,
                    attention_count: rollup.attention_count,
                }
            })
            .collect()
    }

    pub fn window_tabs(&self, now: Instant) -> Vec<WindowTab> {
        let Some(sid) = self.active_session_id.as_deref() else {
            return Vec::new();
        };
        let Some(view) = self.views.get(sid) else {
            return Vec::new();
        };
        let active_wid = self.active_window_id.as_deref();
        view.windows
            .iter()
            .zip(self.window_titles(view, now))
            .filter_map(|(w, (label, named))| {
                let wid = w.window_id.clone()?;
                let pane_count: usize = w.layers.iter().map(|l| l.blocks.len()).sum();
                let summaries: Vec<_> = w
                    .layers
                    .iter()
                    .flat_map(|l| l.blocks.iter())
                    .filter_map(|b| b.block_id.as_deref())
                    .map(|bid| self.activity.summary(bid, now))
                    .collect();
                let rollup = rollup_group(&summaries);
                let zoomed = w.tiled_zoomed_block_id.is_some() || w.zoomed_block_id.is_some();
                let tiled: Vec<&str> = w
                    .layers
                    .iter()
                    .filter(|l| l.kind == "tiled")
                    .flat_map(|l| l.blocks.iter())
                    .filter_map(|b| b.block_id.as_deref())
                    .collect();
                let anchor_block_id = w
                    .focused_block_id
                    .as_deref()
                    .filter(|f| tiled.contains(f))
                    .or_else(|| tiled.first().copied())
                    .map(str::to_owned);
                Some(WindowTab {
                    anchor_block_id,
                    active: active_wid == Some(wid.as_str()),
                    window_id: wid,
                    label,
                    named,
                    zoomed,
                    pane_count,
                    state: rollup.state,
                    blocked_kind: rollup.blocked_kind,
                    progress: rollup.progress,
                    unseen_bell: rollup.unseen_bell,
                })
            })
            .collect()
    }

    pub fn active_window_panes(
        &self,
        stream_errors: &HashMap<String, String>,
        now: Instant,
    ) -> HashMap<String, PaneInfo> {
        let mut map = HashMap::new();
        let Some(win) = self.active_window() else {
            return map;
        };
        for layer in &win.layers {
            if is_floating_layer(layer) && is_layer_minimized(layer) {
                continue;
            }
            let floating_layer_id = if is_floating_layer(layer) {
                layer.layer_id.clone()
            } else {
                None
            };
            for block in &layer.blocks {
                let Some(bid) = block.block_id.clone() else {
                    continue;
                };
                let creator_name = block.creator_name.clone().unwrap_or_default();
                let summary = self.activity.summary(&bid, now);
                let label = pane_display_label(
                    block.label.as_deref(),
                    Some(&creator_name),
                    summary.app_name.as_deref(),
                    summary.process_name.as_deref(),
                )
                .to_owned();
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
                        state: summary.state,
                        blocked_kind: summary.blocked_kind,
                        app_name: summary.app_name,
                        status_msg: summary.status_msg,
                        process_name: summary.process_name,
                        title: summary.title,
                        cwd: summary.cwd,
                        progress: summary.progress,
                        unseen_bell: summary.unseen_bell,
                        shell_idle: summary.shell_idle,
                        exited: summary.exited,
                        floating_layer_id: floating_layer_id.clone(),
                    },
                );
            }
        }
        map
    }

    fn window_titles(&self, view: &ViewResponse, now: Instant) -> Vec<(String, bool)> {
        let titles: Vec<_> = view
            .windows
            .iter()
            .map(|window| {
                if let Some(label) = manual_window_label(window) {
                    return (label.to_owned(), None, true);
                }
                // Server block order, not focus order; a focus change must not rename the tab.
                let summaries: Vec<_> = tiled_layer(window)
                    .into_iter()
                    .flat_map(|l| &l.blocks)
                    .filter_map(|b| b.block_id.as_deref())
                    .map(|id| self.activity.summary(id, now))
                    .collect();
                let paths = summaries.iter().filter_map(|p| p.cwd.as_deref());
                if let Some(path) = tab_directory(paths) {
                    let label = path.rsplit('/').next().unwrap_or(path).to_owned();
                    return (label, Some(path.to_owned()), false);
                }
                let name = summaries.iter().find_map(|p| {
                    p.app_name
                        .as_deref()
                        .filter(|s| !s.trim().is_empty())
                        .or_else(|| p.process_name.as_deref().filter(|s| !s.trim().is_empty()))
                });
                (name.unwrap_or("Tab").to_owned(), None, false)
            })
            .collect();
        titles
            .iter()
            .enumerate()
            .map(|(index, (label, path, named))| {
                let collision = |candidate: &str| {
                    titles
                        .iter()
                        .enumerate()
                        .any(|(i, (other, other_path, _))| {
                            if i == index {
                                return false;
                            }
                            candidate == other
                                || other_path.as_deref().is_some_and(|p| {
                                    p == candidate
                                        || p.strip_suffix(candidate)
                                            .is_some_and(|prefix| prefix.ends_with('/'))
                                })
                        })
                };
                if !named && collision(label) {
                    if let Some(path) = path {
                        let parts = path.trim_start_matches('/');
                        for (i, _) in parts.rmatch_indices('/') {
                            let parent = &parts[..i];
                            let start = parent.rfind('/').map_or(0, |j| j + 1);
                            let candidate = &parts[start..];
                            if !collision(candidate) {
                                return (candidate.to_owned(), false);
                            }
                        }
                    }
                    return (format!("{label} #{}", index + 1), false);
                }
                (label.clone(), *named)
            })
            .collect()
    }

    /// Build the global Goto picker inventory (every block across tiled and floating layers of all
    /// sessions, grouped by session order so split and floating panes are never hidden).
    pub fn goto_entries(&self, now: Instant) -> Vec<GotoEntry> {
        let mut out = Vec::new();
        let active_bid = self.active_block_id.as_deref();
        for sid in self.ordered_session_ids() {
            let session_label = self.session_label_for(&sid);
            let Some(view) = self.views.get(&sid) else {
                continue;
            };
            for (win, (window_label, _)) in view.windows.iter().zip(self.window_titles(view, now)) {
                let Some(wid) = win.window_id.clone() else {
                    continue;
                };
                for layer in &win.layers {
                    for b in &layer.blocks {
                        let Some(bid) = b.block_id.clone() else {
                            continue;
                        };
                        let summary = self.activity.summary(&bid, now);
                        let block_label = pane_display_label(
                            b.label.as_deref(),
                            b.creator_name.as_deref(),
                            summary.app_name.as_deref(),
                            summary.process_name.as_deref(),
                        )
                        .to_owned();
                        out.push(GotoEntry {
                            host_id: String::new(),
                            host_label: String::new(),
                            session_id: sid.clone(),
                            session_label: session_label.clone(),
                            window_id: wid.clone(),
                            window_label: window_label.clone(),
                            is_active: active_bid == Some(bid.as_str()),
                            block_id: bid,
                            block_label,
                            app_name: summary.app_name,
                            process_name: summary.process_name,
                            title: summary.title,
                            cwd: summary.cwd,
                            state: summary.state,
                            blocked_kind: summary.blocked_kind,
                            status_msg: summary.status_msg,
                            unseen_bell: summary.unseen_bell,
                        });
                    }
                }
            }
        }
        out
    }

    /// Pick the next pane needing attention (`Blocked > Error > unseen Done > Bell`), cycling
    /// strictly forward from the active block's position within the highest-priority tier so
    /// 3+ Blocked panes cycle A -> B -> C -> A instead of oscillating A <-> B.
    pub fn next_attention_target(&self, now: Instant) -> Option<GotoEntry> {
        let entries = self.goto_entries(now);
        let max_prio = entries
            .iter()
            .filter(|e| !e.is_active)
            .map(GotoEntry::attention_priority)
            .max()
            .filter(|&p| p > 0)?;
        let cur_idx = entries.iter().position(|e| e.is_active).unwrap_or(0);
        let n = entries.len();
        for offset in 1..n {
            let idx = (cur_idx + offset) % n;
            let e = &entries[idx];
            if !e.is_active && e.attention_priority() == max_prio {
                return Some(e.clone());
            }
        }
        None
    }

    fn ordered_session_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self.sessions.iter().map(|s| s.session_id.clone()).collect();
        let mut extra: Vec<String> = self
            .views
            .keys()
            .filter(|k| !ids.contains(k))
            .cloned()
            .collect();
        extra.sort();
        ids.extend(extra);
        ids
    }

    fn session_label_for(&self, sid: &str) -> String {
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
            .unwrap_or_else(|| short_id(sid))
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
        let block = find_visible_block_in_window(win, bid)?;

        let session_label = self.active_session_label().unwrap_or_else(|| short_id(sid));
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

    /// Working directory to inherit when opening a new tab in the active window:
    /// prefers the focused pane's cwd, falling back to the first visible pane with a cwd.
    pub fn active_window_cwd(&self, now: Instant) -> Option<String> {
        let win = self.active_window()?;
        let cwd_for = |bid: &str| {
            self.activity
                .summary(bid, now)
                .cwd
                .filter(|p| !p.trim().is_empty())
        };
        if let Some(bid) = self.active_block_id.as_deref()
            && find_visible_block_in_window(win, bid).is_some()
            && let Some(cwd) = cwd_for(bid)
        {
            return Some(cwd);
        }
        if let Some(layer) = tiled_layer(win) {
            for b in &layer.blocks {
                if let Some(bid) = b.block_id.as_deref()
                    && let Some(cwd) = cwd_for(bid)
                {
                    return Some(cwd);
                }
            }
        }
        win.layers
            .iter()
            .filter(|l| is_floating_layer(l) && !is_layer_minimized(l))
            .flat_map(|l| l.blocks.iter())
            .filter_map(|b| b.block_id.as_deref())
            .find_map(cwd_for)
    }

    pub fn visible_terminal_block_ids(&self) -> Vec<String> {
        let Some(win) = self.active_window() else {
            return Vec::new();
        };
        if let Some(zoomed) = self.active_floating_zoomed_block_id() {
            if let Some(b) = find_visible_block_in_window(win, &zoomed)
                && b.creator_name.as_deref() == Some(TERMINAL_CREATOR)
            {
                return vec![zoomed];
            }
            return Vec::new();
        }
        let mut out = Vec::new();
        if let Some(zoomed) = win.tiled_zoomed_block_id.as_deref() {
            if let Some(b) = find_tiled_block_in_window(win, zoomed)
                && b.creator_name.as_deref() == Some(TERMINAL_CREATOR)
            {
                out.push(zoomed.to_owned());
            }
        } else if let Some(layer) = tiled_layer(win) {
            for b in &layer.blocks {
                if b.creator_name.as_deref() == Some(TERMINAL_CREATOR)
                    && let Some(bid) = b.block_id.clone()
                {
                    out.push(bid);
                }
            }
        }
        for layer in &win.layers {
            if is_floating_layer(layer) && !is_layer_minimized(layer) {
                for b in &layer.blocks {
                    if b.creator_name.as_deref() == Some(TERMINAL_CREATOR)
                        && let Some(bid) = b.block_id.clone()
                        && !out.contains(&bid)
                    {
                        out.push(bid);
                    }
                }
            }
        }
        out
    }

    pub fn visible_non_terminal_block_ids(&self) -> Vec<String> {
        let Some(win) = self.active_window() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for layer in &win.layers {
            if is_floating_layer(layer) && is_layer_minimized(layer) {
                continue;
            }
            for b in &layer.blocks {
                if b.creator_name.as_deref() != Some(TERMINAL_CREATOR)
                    && let Some(bid) = b.block_id.clone()
                {
                    out.push(bid);
                }
            }
        }
        out
    }
}

fn is_floating_layer(layer: &rexrs::api::session::Layer) -> bool {
    layer.kind != "tiled"
}

fn is_layer_minimized(layer: &rexrs::api::session::Layer) -> bool {
    layer.state.as_deref() == Some("minimized")
}

fn parse_layer_bounds(raw: &[f64]) -> [f64; 4] {
    if raw.len() == 4 && raw.iter().all(|v| v.is_finite()) {
        let w = raw[2].clamp(0.1, 1.0);
        let h = raw[3].clamp(0.1, 1.0);
        let x = raw[0].clamp(0.0, (1.0 - w).max(0.0));
        let y = raw[1].clamp(0.0, (1.0 - h).max(0.0));
        [x, y, w, h]
    } else {
        [0.12, 0.10, 0.76, 0.78]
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

fn find_visible_floating_block_in_window<'a>(
    win: &'a Window,
    block_id: &str,
) -> Option<&'a LayerBlock> {
    win.layers
        .iter()
        .filter(|l| is_floating_layer(l) && !is_layer_minimized(l))
        .flat_map(|l| l.blocks.iter())
        .find(|b| b.block_id.as_deref() == Some(block_id))
}

fn find_visible_block_in_window<'a>(win: &'a Window, block_id: &str) -> Option<&'a LayerBlock> {
    find_visible_floating_block_in_window(win, block_id)
        .or_else(|| find_tiled_block_in_window(win, block_id))
}

fn first_visible_block_in_window(win: &Window) -> Option<&LayerBlock> {
    if let Some(layer) = tiled_layer(win)
        && let Some(b) = layer
            .blocks
            .iter()
            .find(|b| b.creator_name.as_deref() == Some(TERMINAL_CREATOR))
            .or_else(|| layer.blocks.first())
    {
        return Some(b);
    }
    win.layers
        .iter()
        .filter(|l| is_floating_layer(l) && !is_layer_minimized(l))
        .flat_map(|l| l.blocks.iter())
        .next()
}

fn manual_window_label(window: &Window) -> Option<&str> {
    let label = window.label.as_deref()?.trim();
    // Rex stamps shell windows with "Shell" and a cleared name with "Window <short ID>".
    let generated = label == "Shell"
        || label.strip_prefix("Window ").is_some_and(|suffix| {
            suffix.len() >= 6
                && suffix.bytes().all(|b| b.is_ascii_hexdigit())
                && window
                    .window_id
                    .as_deref()
                    .is_some_and(|id| id.contains(suffix))
        });
    (!label.is_empty() && !generated).then_some(label)
}

/// Find a shared workspace directory without probing the server filesystem.
fn tab_directory<'a>(paths: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    use std::path::Path;

    let mut paths = paths
        .map(|p| p.trim_end_matches('/'))
        .filter(|p| !p.is_empty() && *p != "~");
    let first = paths.next()?;
    let mut common = Path::new(first);
    for path in paths {
        while !Path::new(path).starts_with(common) {
            let Some(parent) = common.parent() else {
                return Some(first);
            };
            common = parent;
        }
    }
    let useful = common.file_name().is_some()
        && !matches!(common.to_str(), Some("~" | "/home" | "/Users"))
        && !matches!(
            common.parent().and_then(Path::to_str),
            Some("/home" | "/Users")
        );
    common.to_str().filter(|_| useful).or(Some(first))
}

fn pane_display_label<'a>(
    label: Option<&'a str>,
    creator: Option<&str>,
    app: Option<&'a str>,
    process: Option<&'a str>,
) -> &'a str {
    let terminal = creator == Some(TERMINAL_CREATOR);
    // Rex gives shell blocks the label "shell" even when nobody named the pane.
    let custom = label.filter(|s| !(s.trim().is_empty() || terminal && *s == "shell"));
    custom
        .or(app.filter(|s| !s.trim().is_empty()))
        .or(process.filter(|s| !s.trim().is_empty()))
        .or(label.filter(|s| !s.trim().is_empty()))
        .unwrap_or(if terminal { "Terminal" } else { "Pane" })
}

fn short_id(id: &str) -> String {
    let tail = id.rsplit_once(':').map_or(id, |(_, rest)| rest);
    tail.chars().take(8).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_shell_label_does_not_hide_the_foreground_app() {
        let title =
            |label, app, process| pane_display_label(label, Some(TERMINAL_CREATOR), app, process);
        assert_eq!(title(Some("shell"), Some("pi"), Some("node")), "pi");
        assert_eq!(title(Some("shell"), None, Some("pi")), "pi");
        assert_eq!(title(Some("review"), Some("pi"), Some("node")), "review");
        assert_eq!(title(Some("shell"), None, None), "shell");
    }
    use crate::rex::activity::{BlockEvent, StatusRecord};
    use rexrs::api::session::Layer;
    use serde_json::json;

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
    fn tab_names_use_shared_cwd_disambiguation_and_manual_overrides() {
        let now = Instant::now();
        let mut state = HostState::new(3600);
        let window = |id: &str, label: Option<&str>, blocks: &[&str]| Window {
            window_id: Some(id.into()),
            label: label.map(str::to_owned),
            layers: vec![Layer {
                kind: "tiled".into(),
                blocks: blocks
                    .iter()
                    .map(|id| LayerBlock {
                        block_id: Some((*id).into()),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let view = ViewResponse {
            windows: vec![
                window("w1", Some("Shell"), &["b1", "b2"]),
                window("window:89abcdef", Some("Window 89abcdef"), &["b3"]),
                window("w3", Some("Review"), &["b4"]),
                window("w4", None, &["b5"]),
                window("w5", None, &[]),
            ],
            ..Default::default()
        };
        for (block, pwd) in [
            ("b1", "/home/me/work/tui-rex/src"),
            ("b2", "/home/me/work/tui-rex/tests"),
            ("b3", "/home/me/scratch/tui-rex"),
            ("b4", "/home/me/work/ignored"),
        ] {
            state.activity.hydrate_pwd(block, Some(pwd.into()));
        }
        state.activity.hydrate_status(
            "b5",
            &[(
                String::new(),
                StatusRecord::parse(&json!({"app":"pi", "state":"working"}), true, now),
            )],
        );
        state.apply_view("s1", view, 1);
        state.active_session_id = Some("s1".into());
        let tabs = state.window_tabs(now);
        assert_eq!(
            tabs.iter()
                .map(|w| (w.label.as_str(), w.named))
                .collect::<Vec<_>>(),
            [
                ("work/tui-rex", false),
                ("scratch/tui-rex", false),
                ("Review", true),
                ("pi", false),
                ("Tab", false),
            ]
        );
        let entries = state.goto_entries(now);
        assert!(
            entries
                .iter()
                .any(|e| e.block_id == "b2" && e.window_label == "work/tui-rex")
        );
        assert_eq!(
            tab_directory(["/home/me/one", "/home/me/two"].into_iter()),
            Some("/home/me/one")
        );

        // Active window cwd prefers the focused pane, falling back to another visible pane.
        state.active_window_id = Some("w1".into());
        state.active_block_id = Some("b2".into());
        assert_eq!(
            state.active_window_cwd(now).as_deref(),
            Some("/home/me/work/tui-rex/tests")
        );
        state.active_block_id = Some("missing".into());
        assert_eq!(
            state.active_window_cwd(now).as_deref(),
            Some("/home/me/work/tui-rex/src")
        );
    }

    #[test]
    fn goto_entries_and_attention_queue_rank_blocked_over_done() {
        let now = Instant::now();
        let mut st = HostState::new(3600);
        let mk_win = |wid: &str, bid: &str| Window {
            window_id: Some(wid.into()),
            label: Some(wid.into()),
            focused_block_id: Some(bid.into()),
            layers: vec![Layer {
                kind: "tiled".into(),
                blocks: vec![LayerBlock {
                    block_id: Some(bid.into()),
                    creator_name: Some(TERMINAL_CREATOR.into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            ..Default::default()
        };
        st.apply_view(
            "s1",
            ViewResponse {
                revision: 1,
                session_id: Some("s1".into()),
                label: Some("alpha".into()),
                active_window_id: Some("w1".into()),
                windows: vec![mk_win("w1", "b1"), mk_win("w2", "b2"), mk_win("w3", "b3")],
            },
            1,
        );
        // b2 done, b3 blocked -> attention jump must pick b3 first.
        st.activity.apply_event(
            "b2",
            BlockEvent::StatusChanged {
                id: String::new(),
                record: StatusRecord::parse(&json!({"state":"done","updated_at":"1"}), true, now),
            },
            false,
        );
        st.activity.apply_event(
            "b3",
            BlockEvent::StatusChanged {
                id: String::new(),
                record: StatusRecord::parse(
                    &json!({"state":"blocked","kind":"permission","updated_at":"2"}),
                    true,
                    now,
                ),
            },
            false,
        );
        let next = st.next_attention_target(now).unwrap();
        assert_eq!(next.block_id, "b3");
        assert_eq!(next.state, ProgramState::Blocked);

        let tabs = st.window_tabs(now);
        assert_eq!(tabs[1].state, ProgramState::Done);
        assert_eq!(tabs[2].state, ProgramState::Blocked);
    }
}
