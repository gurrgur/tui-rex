use crate::rex::{
    activity::{GotoEntry, ProgramState},
    host::{DiscoveredHost, HostCommand, HostConfig, HostGroupItem, HostHandle, HostSnapshot},
    prompt::RexPrompt,
    transport::normalize_host_endpoint,
};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

const MAX_MERGED_NOTIFICATIONS: usize = 32;
const MAX_MERGED_CLIPBOARD: usize = 16;
const CLIPBOARD_EXPIRY: Duration = Duration::from_secs(12);

struct ManagedHost {
    id: String,
    label: String,
    endpoint: String,
    handle: HostHandle,
    last_notified_seq: u64,
    last_clipboard_seq: u64,
}

/// Multi-host coordinator owning the primary `HostHandle` plus one isolated per-host `LocalSet`
/// `HostHandle` thread per remote host discovered via `hosts.list` on the primary server.
pub struct HostManager {
    primary_id: String,
    active_host_id: String,
    preferred_host_id: Option<String>,
    base_config: HostConfig,
    hosts: HashMap<String, ManagedHost>,
    host_order: Vec<String>,
    collapsed_hosts: HashSet<String>,
    wake_tx: mpsc::UnboundedSender<String>,
    wake_rx: mpsc::UnboundedReceiver<String>,
    /// Detached `JoinHandle`s of removed/respawned hosts; reaped without blocking the input thread.
    reaper: Vec<thread::JoinHandle<()>>,
    last_pane_rects: HashMap<String, (u16, u16)>,
    last_cell_px: Option<(u16, u16)>,
    global_notif_seq: u64,
    merged_notifications: VecDeque<(u64, String, Instant)>,
    global_clipboard_seq: u64,
    merged_clipboard: VecDeque<(u64, Arc<str>, Instant)>,
    merged_frame_seq: u64,
}

impl HostManager {
    pub fn spawn(primary_config: HostConfig, preferred_host_id: Option<String>) -> Self {
        let (wake_tx, wake_rx) = mpsc::unbounded_channel();
        let primary_id = primary_config.host_id.clone();
        let primary_label = primary_config.host_label.clone();
        let primary_endpoint = primary_config.endpoint.clone();

        let primary = HostHandle::spawn_with_wake(primary_config.clone(), Some(wake_tx.clone()));
        let mut hosts = HashMap::new();
        hosts.insert(
            primary_id.clone(),
            ManagedHost {
                id: primary_id.clone(),
                label: primary_label,
                endpoint: primary_endpoint,
                handle: primary,
                last_notified_seq: 0,
                last_clipboard_seq: 0,
            },
        );

        Self {
            active_host_id: primary_id.clone(),
            primary_id: primary_id.clone(),
            preferred_host_id: preferred_host_id.filter(|id| id != &primary_id),
            base_config: primary_config,
            hosts,
            host_order: vec![primary_id],
            collapsed_hosts: HashSet::new(),
            wake_tx,
            wake_rx,
            reaper: Vec::new(),
            last_pane_rects: HashMap::new(),
            last_cell_px: None,
            global_notif_seq: 0,
            merged_notifications: VecDeque::new(),
            global_clipboard_seq: 0,
            merged_clipboard: VecDeque::new(),
            merged_frame_seq: 0,
        }
    }

    /// Reconnect what is waiting to, and refresh the rest.
    pub fn retry_all(&self) {
        for host in self.hosts.values() {
            host.handle.send(HostCommand::Retry);
        }
    }

    /// Leave every host and start over with another primary server.
    pub fn replace_primary(&mut self, endpoint: String, host_label: String) {
        let config = HostConfig {
            endpoint,
            host_label,
            preferred_session: None,
            session_requested: false,
            preferred_window: None,
            startup_notice: None,
            ..self.base_config.clone()
        };
        let mut old = std::mem::replace(self, Self::spawn(config, None));
        // The renderer only takes notifications, copies and frames newer than the last it saw.
        self.global_notif_seq = old.global_notif_seq;
        self.global_clipboard_seq = old.global_clipboard_seq;
        self.merged_frame_seq = old.merged_frame_seq;
        // It reports pane sizes only when they change, which they may not.
        let rects = std::mem::take(&mut old.last_pane_rects);
        self.set_pane_viewports(rects, old.last_cell_px);
        // Their threads end on their own; waiting for them would freeze the UI.
        for (_, host) in old.hosts.drain() {
            let _ = host.handle.into_shutdown_handle();
        }
    }

    pub fn active_host_id(&self) -> &str {
        &self.active_host_id
    }

    pub fn is_primary_active(&self) -> bool {
        self.active_host_id == self.primary_id
    }

    pub fn host_count(&self) -> usize {
        self.host_order.len()
    }

    /// Wait until any managed host publishes a new snapshot, drain burst wakeups, reconcile
    /// discovered hosts from `hosts.list`, and return the merged [`HostSnapshot`].
    pub async fn next_snapshot(&mut self) -> Option<HostSnapshot> {
        self.wake_rx.recv().await?;
        while self.wake_rx.try_recv().is_ok() {}
        self.reap_finished();
        self.reconcile_discovered_hosts();
        Some(self.merged_snapshot())
    }

    /// Snapshot without spawning or mutating discovery (safe to call during shutdown).
    pub fn latest_readonly(&mut self) -> HostSnapshot {
        self.merged_snapshot()
    }

    pub fn latest(&mut self) -> HostSnapshot {
        self.reap_finished();
        self.reconcile_discovered_hosts();
        self.merged_snapshot()
    }

    /// Send a command to the currently active host.
    pub fn send_active(&self, cmd: HostCommand) {
        if let Some(host) = self.hosts.get(&self.active_host_id) {
            host.handle.send(cmd);
        }
    }

    /// Send a command to a specific host by ID (activating it if needed for interactive mutations).
    pub fn send_to(&self, host_id: &str, cmd: HostCommand) {
        if let Some(host) = self.hosts.get(host_id) {
            host.handle.send(cmd);
        }
    }

    /// Trigger background hydration on every connected host when the Goto picker opens.
    pub fn hydrate_all_hosts_for_goto(&self) {
        for host in self.hosts.values() {
            host.handle.send(HostCommand::HydrateAllForGoto);
        }
    }

    /// Forward computed viewport rects to the active host and cache them for instant resize on
    /// host switch.
    pub fn set_pane_viewports(
        &mut self,
        rects: HashMap<String, (u16, u16)>,
        cell_px: Option<(u16, u16)>,
    ) {
        self.last_pane_rects = rects.clone();
        self.last_cell_px = cell_px;
        self.send_active(HostCommand::PaneViewports { rects, cell_px });
    }

    /// Switch back to the primary host (e.g. Esc on an offline/unpaired remote host).
    pub fn select_primary_host(&mut self) -> HostSnapshot {
        if self.active_host_id != self.primary_id {
            self.active_host_id = self.primary_id.clone();
            if !self.last_pane_rects.is_empty() {
                self.send_active(HostCommand::PaneViewports {
                    rects: self.last_pane_rects.clone(),
                    cell_px: self.last_cell_px,
                });
            }
        }
        self.merged_snapshot()
    }

    /// Switch active host (if needed, ignoring already-removed hosts) and select `session_id` on it.
    pub fn select_host_session(&mut self, host_id: &str, session_id: String) -> HostSnapshot {
        if !self.hosts.contains_key(host_id) {
            return self.merged_snapshot();
        }
        if self.active_host_id != host_id {
            self.active_host_id = host_id.to_owned();
            self.send_active(HostCommand::Activate);
            if !self.last_pane_rects.is_empty() {
                self.send_active(HostCommand::PaneViewports {
                    rects: self.last_pane_rects.clone(),
                    cell_px: self.last_cell_px,
                });
            }
        }
        self.send_active(HostCommand::SelectSession(session_id));
        self.merged_snapshot()
    }

    /// Switch active host (if needed) and jump straight to `(session_id, window_id, block_id)`.
    pub fn jump_to(
        &mut self,
        host_id: Option<&str>,
        session_id: String,
        window_id: String,
        block_id: String,
    ) -> HostSnapshot {
        if let Some(hid) = host_id
            && !hid.is_empty()
        {
            if !self.hosts.contains_key(hid) {
                return self.merged_snapshot();
            }
            if self.active_host_id != hid {
                self.active_host_id = hid.to_owned();
                self.send_active(HostCommand::Activate);
                if !self.last_pane_rects.is_empty() {
                    self.send_active(HostCommand::PaneViewports {
                        rects: self.last_pane_rects.clone(),
                        cell_px: self.last_cell_px,
                    });
                }
            }
        }
        self.send_active(HostCommand::JumpTo {
            session_id,
            window_id,
            block_id,
        });
        self.merged_snapshot()
    }

    /// Jump to the highest-priority pane needing attention across ALL connected hosts, cycling
    /// strictly forward from the active block within the top priority tier.
    pub fn jump_next_attention(&mut self) -> HostSnapshot {
        let merged = self.merged_snapshot();
        if let Some(entry) = next_cross_host_attention(&merged.goto_entries) {
            return self.jump_to(
                Some(&entry.host_id),
                entry.session_id,
                entry.window_id,
                entry.block_id,
            );
        }
        self.send_active(HostCommand::JumpNextAttention);
        merged
    }

    pub fn toggle_host_collapse(&mut self, host_id: &str) -> HostSnapshot {
        if !self.collapsed_hosts.remove(host_id) {
            self.collapsed_hosts.insert(host_id.to_owned());
        }
        self.merged_snapshot()
    }

    pub fn shutdown_with_timeout(&mut self, timeout: Duration) {
        let ids: Vec<String> = self.hosts.keys().cloned().collect();
        for id in ids {
            if let Some(h) = self.hosts.remove(&id)
                && let Some(join) = h.handle.into_shutdown_handle()
            {
                self.reaper.push(join);
            }
        }
        let deadline = Instant::now() + timeout;
        while !self.reaper.is_empty() && Instant::now() < deadline {
            self.reap_finished();
            if !self.reaper.is_empty() {
                thread::sleep(Duration::from_millis(10));
            }
        }
        self.reap_finished();
    }

    fn reap_finished(&mut self) {
        let mut remaining = Vec::new();
        for join in self.reaper.drain(..) {
            if join.is_finished() {
                let _ = join.join();
            } else {
                remaining.push(join);
            }
        }
        self.reaper = remaining;
    }

    fn reconcile_discovered_hosts(&mut self) {
        let Some(primary) = self.hosts.get(&self.primary_id) else {
            return;
        };
        let p_snap = primary.handle.latest();
        // H1: Never tear down remote hosts before `hosts.list` has actually completed on the
        // current primary connection (prevents primary reconnects from dropping active remotes).
        if !p_snap.discovered_loaded {
            return;
        }
        let primary_server_host_id = p_snap.server_host_id.clone();
        let primary_endpoint = primary.endpoint.clone();
        let discovered: Vec<DiscoveredHost> = p_snap.discovered_hosts;

        let mut desired: HashMap<String, (String, String)> = HashMap::new();
        for h in discovered {
            // Never overwrite the primary host slot or spawn a duplicate local connection.
            if h.id == self.primary_id {
                continue;
            }
            if primary_server_host_id.is_some() && h.host_id == primary_server_host_id {
                continue;
            }
            let Some(ep) = h
                .endpoints
                .iter()
                .find_map(|raw| normalize_host_endpoint(raw))
            else {
                continue;
            };
            if ep == primary_endpoint {
                continue;
            }
            desired.insert(h.id, (h.label, ep));
        }

        // Remove hosts that disappeared from `hosts.list` WITHOUT blocking the input thread (H2).
        let stale: Vec<String> = self
            .hosts
            .keys()
            .filter(|id| *id != &self.primary_id && !desired.contains_key(*id))
            .cloned()
            .collect();
        for id in stale {
            if let Some(old) = self.hosts.remove(&id)
                && let Some(join) = old.handle.into_shutdown_handle()
            {
                self.reaper.push(join);
            }
            self.host_order.retain(|x| x != &id);
            self.collapsed_hosts.remove(&id);
            if self.active_host_id == id {
                self.active_host_id = self.primary_id.clone();
            }
        }

        // Spawn newly discovered remote hosts in passive mode (H3: no session.create / no streams
        // until the user selects or jumps to that host).
        let mut sorted_new: Vec<(String, String, String)> = desired
            .into_iter()
            .map(|(id, (label, ep))| (id, label, ep))
            .collect();
        sorted_new.sort_by_key(|a| a.1.to_ascii_lowercase());

        for (id, label, ep) in sorted_new {
            let needs_spawn = match self.hosts.get(&id) {
                Some(existing) => existing.endpoint != ep,
                None => true,
            };
            if needs_spawn {
                if let Some(old) = self.hosts.remove(&id)
                    && let Some(join) = old.handle.into_shutdown_handle()
                {
                    self.reaper.push(join);
                }
                let is_restored_preferred = self.preferred_host_id.as_deref() == Some(id.as_str());
                let cfg = HostConfig {
                    host_id: id.clone(),
                    host_label: label.clone(),
                    endpoint: ep.clone(),
                    autostart: false,
                    discover_hosts: false,
                    passive: !is_restored_preferred,
                    preferred_session: None,
                    session_requested: false,
                    preferred_window: None,
                    shortcut_specs: self.base_config.shortcut_specs.clone(),
                    startup_notice: None,
                    settings: Arc::clone(&self.base_config.settings),
                    client_label: self.base_config.client_label.clone(),
                };
                let handle = HostHandle::spawn_with_wake(cfg, Some(self.wake_tx.clone()));
                self.hosts.insert(
                    id.clone(),
                    ManagedHost {
                        id: id.clone(),
                        label,
                        endpoint: ep,
                        handle,
                        last_notified_seq: 0,
                        last_clipboard_seq: 0,
                    },
                );
                if !self.host_order.contains(&id) {
                    self.host_order.push(id.clone());
                }
                if is_restored_preferred {
                    self.preferred_host_id = None;
                    self.active_host_id = id;
                }
            }
        }
    }

    fn merged_snapshot(&mut self) -> HostSnapshot {
        self.merged_frame_seq = self.merged_frame_seq.saturating_add(1);
        let now = Instant::now();
        let active_id = if self.hosts.contains_key(&self.active_host_id) {
            self.active_host_id.clone()
        } else {
            self.primary_id.clone()
        };

        let mut active_snap = self
            .hosts
            .get(&active_id)
            .map(|h| h.handle.latest())
            .unwrap_or_else(|| HostSnapshot::initial(self.base_config.endpoint.clone()));

        let mut host_groups = Vec::with_capacity(self.host_order.len());
        let mut all_goto = Vec::new();
        let mut merged_prompt: Option<RexPrompt> = active_snap.active_prompt.clone();
        let multi_host = self.host_order.len() > 1;

        // Prune expired clipboard payloads so sensitive text never lingers across frames.
        self.merged_clipboard
            .retain(|(_, _, at)| now.saturating_duration_since(*at) <= CLIPBOARD_EXPIRY);

        for hid in &self.host_order {
            let Some(host) = self.hosts.get_mut(hid) else {
                continue;
            };
            let snap = host.handle.latest();
            let is_active_host = hid == &active_id;
            // Only the host of the pane selected in the palette has one.
            if snap.preview.is_some() {
                active_snap.preview = snap.preview.clone();
            }

            // H5: Surface interactive `rex.ui` prompts from ANY connected host (active host wins
            // if both have one), stamped with `host_id` so ReplyPrompt routes to the right host.
            if merged_prompt.is_none()
                && let Some(mut p) = snap.active_prompt
            {
                if p.host_id.is_empty() {
                    p.host_id = host.id.clone();
                }
                merged_prompt = Some(p);
            }

            // Merge new desktop notifications from every host into one globally monotonic queue.
            for (seq, body, at) in &snap.recent_notifications {
                if *seq > host.last_notified_seq {
                    host.last_notified_seq = *seq;
                    self.global_notif_seq = self.global_notif_seq.saturating_add(1);
                    let msg = if multi_host {
                        format!("[{}] {body}", host.label)
                    } else {
                        body.clone()
                    };
                    self.merged_notifications
                        .push_back((self.global_notif_seq, msg, *at));
                    while self.merged_notifications.len() > MAX_MERGED_NOTIFICATIONS {
                        self.merged_notifications.pop_front();
                    }
                }
            }

            // H10: Globally renumber OSC 52 clipboard payloads across all hosts so switching hosts
            // never drops yanks whose per-host sequence number is lower than the previous host's.
            for (seq, text, at) in &snap.recent_clipboard {
                if *seq > host.last_clipboard_seq {
                    host.last_clipboard_seq = *seq;
                    self.global_clipboard_seq = self.global_clipboard_seq.saturating_add(1);
                    self.merged_clipboard.push_back((
                        self.global_clipboard_seq,
                        Arc::clone(text),
                        *at,
                    ));
                    while self.merged_clipboard.len() > MAX_MERGED_CLIPBOARD {
                        self.merged_clipboard.pop_front();
                    }
                }
            }

            for mut entry in snap.goto_entries {
                entry.host_id = host.id.clone();
                entry.host_label = host.label.clone();
                if !is_active_host {
                    entry.is_active = false;
                }
                all_goto.push(entry);
            }

            let mut sessions = snap.sessions;
            if !is_active_host {
                for s in &mut sessions {
                    s.active = false;
                }
            }
            let state = sessions
                .iter()
                .map(|s| s.state)
                .max()
                .unwrap_or(ProgramState::Idle);
            let attention_count: usize = sessions.iter().map(|s| s.attention_count).sum();

            host_groups.push(HostGroupItem {
                host_id: host.id.clone(),
                label: host.label.clone(),
                endpoint: host.endpoint.clone(),
                status: snap.status,
                active: is_active_host,
                collapsed: self.collapsed_hosts.contains(&host.id),
                sessions,
                state,
                attention_count,
            });
        }

        active_snap.host_groups = host_groups;
        active_snap.goto_entries = all_goto;
        active_snap.active_prompt = merged_prompt;
        active_snap.recent_notifications = self.merged_notifications.clone();
        active_snap.recent_clipboard = self.merged_clipboard.clone();
        active_snap.frame_seq = self.merged_frame_seq;
        active_snap
    }
}

/// Cross-host equivalent of `HostState::next_attention_target`: cycles forward within the highest
/// priority tier across all connected hosts (handles both active-present and no-active cases,
/// including `n == 1`).
pub fn next_cross_host_attention(entries: &[GotoEntry]) -> Option<GotoEntry> {
    let max_prio = entries
        .iter()
        .filter(|e| !e.is_active)
        .map(GotoEntry::attention_priority)
        .max()
        .filter(|&p| p > 0)?;
    let n = entries.len();
    let start = match entries.iter().position(|e| e.is_active) {
        Some(cur) => (cur + 1) % n,
        None => 0,
    };
    for offset in 0..n {
        let idx = (start + offset) % n;
        let e = &entries[idx];
        if !e.is_active && e.attention_priority() == max_prio {
            return Some(e.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rex::activity::BlockedKind;

    #[test]
    fn cross_host_attention_cycles_across_hosts_and_handles_single_inactive_entry() {
        let mk = |host: &str, bid: &str, state: ProgramState, active: bool| GotoEntry {
            host_id: host.into(),
            host_label: host.into(),
            session_id: "s1".into(),
            session_label: "work".into(),
            window_id: "w1".into(),
            window_label: "main".into(),
            block_id: bid.into(),
            block_label: bid.into(),
            app_name: None,
            process_name: None,
            title: None,
            cwd: None,
            state,
            blocked_kind: (state == ProgramState::Blocked).then_some(BlockedKind::Permission),
            status_msg: None,
            unseen_bell: false,
            is_active: active,
        };
        let entries = vec![
            mk("local", "b1", ProgramState::Blocked, true),
            mk("studio", "b2", ProgramState::Blocked, false),
            mk("prod", "b3", ProgramState::Done, false),
        ];
        let next = next_cross_host_attention(&entries).unwrap();
        assert_eq!(next.host_id, "studio");
        assert_eq!(next.block_id, "b2");

        // Regression test for single non-active remote Blocked entry (`n == 1`, no active entry).
        let single = vec![mk("studio", "b9", ProgramState::Blocked, false)];
        let only = next_cross_host_attention(&single).unwrap();
        assert_eq!(only.host_id, "studio");
        assert_eq!(only.block_id, "b9");
    }
}
