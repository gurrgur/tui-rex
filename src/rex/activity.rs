use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    time::{Duration, Instant},
};

pub const TERMINAL_CREATOR: &str = "com.superlogical.terminal";

/// Program state in strict precedence order for window/session rollup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProgramState {
    #[default]
    Idle,
    Done,
    Working,
    Error,
    Blocked,
}

impl ProgramState {
    /// Unknown states normalize to `Idle` so future servers never raise false alarms.
    pub fn parse(value: &str) -> Self {
        match value {
            "working" => Self::Working,
            "done" => Self::Done,
            "blocked" => Self::Blocked,
            "error" => Self::Error,
            _ => Self::Idle,
        }
    }

    pub fn label(self, kind: Option<BlockedKind>) -> &'static str {
        match self {
            Self::Blocked => match kind {
                Some(BlockedKind::Permission) => "blocked: permission",
                Some(BlockedKind::Question) => "blocked: question",
                Some(BlockedKind::Auth) => "blocked: auth",
                None => "blocked",
            },
            Self::Error => "error",
            Self::Working => "working",
            Self::Done => "done",
            Self::Idle => "idle",
        }
    }

    pub fn short_word(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Error => "error",
            Self::Working => "working",
            Self::Done => "done",
            Self::Idle => "",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
}

impl BlockedKind {
    pub fn parse(value: Option<&str>) -> Option<Self> {
        match value? {
            "permission" => Some(Self::Permission),
            "question" => Some(Self::Question),
            "auth" => Some(Self::Auth),
            _ => None,
        }
    }
}

/// OSC 9;4 progress report. Rollup precedence: `Error > Paused > Set / Indeterminate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalProgress {
    Set(Option<u8>),
    Indeterminate,
    Paused(Option<u8>),
    Error(Option<u8>),
}

impl TerminalProgress {
    fn rank(self) -> u8 {
        match self {
            Self::Error(_) => 3,
            Self::Paused(_) => 2,
            Self::Set(_) => 1,
            Self::Indeterminate => 0,
        }
    }

    pub fn merge(a: Option<Self>, b: Option<Self>) -> Option<Self> {
        match (a, b) {
            (Some(x), Some(y)) => {
                if y.rank() > x.rank() {
                    Some(y)
                } else {
                    Some(x)
                }
            }
            (x, y) => x.or(y),
        }
    }

    pub fn short_label(self) -> String {
        match self {
            Self::Set(Some(p)) => format!("{p}%"),
            Self::Set(None) | Self::Indeterminate => "…".to_owned(),
            Self::Paused(Some(p)) => format!("‖{p}%"),
            Self::Paused(None) => "‖".to_owned(),
            Self::Error(Some(p)) => format!("!{p}%"),
            Self::Error(None) => "!".to_owned(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusRecord {
    pub state: ProgramState,
    pub kind: Option<BlockedKind>,
    /// Resolved app name (`effective_app` wins over `app`).
    pub app: Option<String>,
    pub title: Option<String>,
    pub msg: Option<String>,
    /// Percentage 0..=100, valid only for `Working`/`Blocked`.
    pub progress: Option<u8>,
    pub updated_at: String,
    /// `true` for live `program_status_changed` events, `false` for read-back hydration.
    pub live: bool,
    pub observed_at: Instant,
}

impl StatusRecord {
    pub fn parse(value: &Value, live: bool, now: Instant) -> Self {
        let state = ProgramState::parse(value["state"].as_str().unwrap_or("idle"));
        let kind = if state == ProgramState::Blocked {
            BlockedKind::parse(value["kind"].as_str())
        } else {
            None
        };
        let app = value["effective_app"]
            .as_str()
            .or_else(|| value["app"].as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let title = value["title"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let msg = value["msg"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let progress = matches!(state, ProgramState::Working | ProgramState::Blocked)
            .then(|| value["progress"].as_u64().filter(|p| *p <= 100).map(|p| p as u8))
            .flatten();
        let updated_at = value["updated_at"].as_str().unwrap_or_default().to_owned();
        Self {
            state,
            kind,
            app,
            title,
            msg,
            progress,
            updated_at,
            live,
            observed_at: now,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProcessInfo {
    pub name: Option<String>,
    pub cwd: Option<String>,
    pub shell_idle: bool,
    pub exited: bool,
}

/// Parsed terminal `block_event` variants from Rex's control stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockEvent {
    StatusChanged {
        id: String,
        record: StatusRecord,
    },
    StatusRemoved {
        ids: Vec<String>,
    },
    Process(ProcessInfo),
    Title(String),
    Progress(Option<TerminalProgress>),
    Notification {
        title: String,
        body: String,
    },
    Bell,
}

/// Parse a Rex `block_event` envelope `{ creator_name, block_id, name, payload }`.
pub fn parse_block_event(payload: &Value, now: Instant) -> Option<(String, BlockEvent)> {
    if payload["creator_name"].as_str() != Some(TERMINAL_CREATOR) {
        return None;
    }
    let block_id = payload["block_id"].as_str()?.to_owned();
    let body = &payload["payload"];
    let ev = match payload["name"].as_str()? {
        "program_status_changed" => {
            let id = body["id"].as_str().unwrap_or_default().to_owned();
            let record = StatusRecord::parse(&body["record"], true, now);
            BlockEvent::StatusChanged { id, record }
        }
        "program_status_removed" => {
            let ids = body["ids"]
                .as_array()?
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect();
            BlockEvent::StatusRemoved { ids }
        }
        "process_changed" => BlockEvent::Process(parse_process_body(body)),
        "title_changed" => {
            let title = body["title"].as_str().unwrap_or_default().trim().to_owned();
            BlockEvent::Title(title)
        }
        "progress_report" => {
            let pct = body["progress"]
                .as_u64()
                .filter(|p| *p <= 100)
                .map(|p| p as u8);
            let prog = match body["state"].as_str()? {
                "remove" => None,
                "set" => Some(TerminalProgress::Set(pct)),
                "indeterminate" => Some(TerminalProgress::Indeterminate),
                "pause" => Some(TerminalProgress::Paused(pct)),
                "error" => Some(TerminalProgress::Error(pct)),
                _ => return None,
            };
            BlockEvent::Progress(prog)
        }
        "desktop_notification" => BlockEvent::Notification {
            title: body["title"].as_str().unwrap_or_default().to_owned(),
            body: body["body"].as_str().unwrap_or_default().to_owned(),
        },
        "bell" => BlockEvent::Bell,
        _ => return None,
    };
    Some((block_id, ev))
}

/// Parse either a `process_changed` event body or a `com.superlogical.terminal.process` reply.
pub fn parse_process_body(body: &Value) -> ProcessInfo {
    let exited = !body["last_exit"].is_null() && body.get("last_exit").is_some();
    let fg = &body["foreground"];
    let child = &body["child"];
    let fg_pid = fg["pid"].as_i64();
    let child_pid = child["pid"].as_i64();
    // When foreground process IS the terminal's initial shell child and no ancestors sit between,
    // the shell is idle at its prompt.
    let shell_idle = !exited
        && fg_pid.is_some()
        && fg_pid == child_pid
        && body["ancestors"]
            .as_array()
            .is_none_or(|arr| arr.is_empty());

    let name = extract_process_name(fg).or_else(|| extract_process_name(child));
    let cwd = fg["cwd"]
        .as_str()
        .or_else(|| child["cwd"].as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    ProcessInfo {
        name,
        cwd,
        shell_idle,
        exited,
    }
}

fn extract_process_name(proc_obj: &Value) -> Option<String> {
    if let Some(script) = proc_obj["script"].as_str().filter(|s| !s.trim().is_empty()) {
        return Some(basename(script).to_owned());
    }
    if let Some(argv0) = proc_obj["argv0"].as_str().filter(|s| !s.trim().is_empty()) {
        let trimmed = argv0.trim_start_matches('-');
        return Some(basename(trimmed).to_owned());
    }
    proc_obj["name"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Convert an OSC 7 `file://host/path` URL or plain path into a clean display path.
pub fn normalize_pwd(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("file://")
        && let Some(slash) = rest.find('/')
    {
        return rest[slash..].to_owned();
    }
    trimmed.to_owned()
}

/// Rolled-up summary of a single block's agent/program activity.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BlockActivitySummary {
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
}

impl BlockActivitySummary {
    pub fn needs_attention(&self) -> bool {
        matches!(
            self.state,
            ProgramState::Blocked | ProgramState::Error | ProgramState::Done
        ) || self.unseen_bell
    }

    /// Sort key for `prefix+a` attention jump (higher = more urgent).
    pub fn attention_priority(&self) -> u8 {
        match self.state {
            ProgramState::Blocked => 4,
            ProgramState::Error => 3,
            ProgramState::Done => 2,
            _ if self.unseen_bell => 1,
            _ => 0,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct BlockActivityData {
    /// Hierarchical OSC 7501 status records keyed by record ID (`""` is root).
    records: BTreeMap<String, StatusRecord>,
    progress: Option<TerminalProgress>,
    process_name: Option<String>,
    cwd: Option<String>,
    title: Option<String>,
    shell_idle: bool,
    exited: bool,
    unseen_bell: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SeenRecord {
    updated_at: String,
    state: ProgramState,
}

/// Per-client activity store implementing Rex's hierarchical record-tree rollup and client-local
/// `(BlockId, RecordId)` unseen-`Done` tracking with optional TTL decay.
#[derive(Clone, Debug)]
pub struct ActivityStore {
    blocks: HashMap<String, BlockActivityData>,
    /// Client-local seen completion map keyed by `(block_id, record_id)`.
    seen_done: HashMap<(String, String), SeenRecord>,
    done_ttl: Option<Duration>,
}

impl ActivityStore {
    pub fn new(done_badge_ttl_secs: u64) -> Self {
        Self {
            blocks: HashMap::new(),
            seen_done: HashMap::new(),
            done_ttl: (done_badge_ttl_secs > 0).then(|| Duration::from_secs(done_badge_ttl_secs)),
        }
    }

    pub fn hydrate_status(
        &mut self,
        block_id: &str,
        records: &[(String, StatusRecord)],
    ) {
        let entry = self.blocks.entry(block_id.to_owned()).or_default();
        entry.records.clear();
        for (id, rec) in records {
            let mut r = rec.clone();
            r.live = false;
            // Read-back Done records start neutral (already seen) so reattaching does not flood
            // the sidebar with stale completions.
            if r.state == ProgramState::Done {
                self.seen_done.insert(
                    (block_id.to_owned(), id.clone()),
                    SeenRecord {
                        updated_at: r.updated_at.clone(),
                        state: r.state,
                    },
                );
            }
            entry.records.insert(id.clone(), r);
        }
    }

    pub fn hydrate_process(&mut self, block_id: &str, proc_info: ProcessInfo) {
        let entry = self.blocks.entry(block_id.to_owned()).or_default();
        entry.process_name = proc_info.name;
        if proc_info.cwd.is_some() {
            entry.cwd = proc_info.cwd;
        }
        entry.shell_idle = proc_info.shell_idle;
        entry.exited = proc_info.exited;
    }

    pub fn hydrate_title(&mut self, block_id: &str, title: String) {
        let entry = self.blocks.entry(block_id.to_owned()).or_default();
        entry.title = (!title.is_empty()).then_some(title);
    }

    pub fn hydrate_pwd(&mut self, block_id: &str, pwd: Option<String>) {
        let entry = self.blocks.entry(block_id.to_owned()).or_default();
        if let Some(p) = pwd.filter(|s| !s.trim().is_empty()) {
            entry.cwd = Some(normalize_pwd(&p));
        }
    }

    /// Apply a live `BlockEvent`. Returns `Some((title, body))` when a `desktop_notification`
    /// arrives and should be forwarded to the outer terminal.
    pub fn apply_event(
        &mut self,
        block_id: &str,
        event: BlockEvent,
        is_focused: bool,
    ) -> Option<(String, String)> {
        let entry = self.blocks.entry(block_id.to_owned()).or_default();
        match event {
            BlockEvent::StatusChanged { id, record } => {
                if record.state == ProgramState::Done && is_focused {
                    self.seen_done.insert(
                        (block_id.to_owned(), id.clone()),
                        SeenRecord {
                            updated_at: record.updated_at.clone(),
                            state: record.state,
                        },
                    );
                } else if record.state != ProgramState::Done {
                    // Leaving Done clears any prior seen record so the next completion is fresh.
                    self.seen_done.remove(&(block_id.to_owned(), id.clone()));
                }
                entry.records.insert(id, record);
            }
            BlockEvent::StatusRemoved { ids } => {
                for id in ids {
                    entry.records.remove(&id);
                    self.seen_done.remove(&(block_id.to_owned(), id));
                }
            }
            BlockEvent::Process(proc_info) => {
                entry.process_name = proc_info.name;
                if proc_info.cwd.is_some() {
                    entry.cwd = proc_info.cwd;
                }
                entry.shell_idle = proc_info.shell_idle;
                entry.exited = proc_info.exited;
            }
            BlockEvent::Title(title) => {
                entry.title = (!title.is_empty()).then_some(title);
            }
            BlockEvent::Progress(prog) => {
                entry.progress = prog;
            }
            BlockEvent::Bell => {
                if !is_focused {
                    entry.unseen_bell = true;
                }
            }
            BlockEvent::Notification { title, body } => {
                return Some((title, body));
            }
        }
        None
    }

    /// Mark all current `Done` records and any unseen bell on `block_id` as seen in THIS client.
    pub fn mark_block_seen(&mut self, block_id: &str) {
        let Some(entry) = self.blocks.get_mut(block_id) else {
            return;
        };
        entry.unseen_bell = false;
        for (id, rec) in &entry.records {
            if rec.state == ProgramState::Done {
                self.seen_done.insert(
                    (block_id.to_owned(), id.clone()),
                    SeenRecord {
                        updated_at: rec.updated_at.clone(),
                        state: rec.state,
                    },
                );
            }
        }
    }

    pub fn remove_block(&mut self, block_id: &str) {
        self.blocks.remove(block_id);
        self.seen_done.retain(|(bid, _), _| bid != block_id);
    }

    /// Compute the hierarchical record-tree rollup for `block_id`:
    /// - Any record (root or child) in `Blocked` or `Error` escalates the block (`Blocked > Error`).
    /// - Otherwise, if root or any descendant is `Working`, the block is `Working`.
    /// - The block rolls up to `Done` ONLY when the root record (`""`) reports `done` and is
    ///   unseen (and within `done_ttl`). A finished subagent (`build/test`) never marks a
    ///   still-working or idle root `Done`.
    pub fn summary(&self, block_id: &str, now: Instant) -> BlockActivitySummary {
        let Some(entry) = self.blocks.get(block_id) else {
            return BlockActivitySummary::default();
        };

        let mut blocked_rec: Option<&StatusRecord> = None;
        let mut error_rec: Option<&StatusRecord> = None;
        let mut working_rec: Option<&StatusRecord> = None;
        let mut any_app: Option<&str> = None;

        for rec in entry.records.values() {
            if any_app.is_none()
                && let Some(a) = rec.app.as_deref()
            {
                any_app = Some(a);
            }
            match rec.state {
                ProgramState::Blocked => {
                    if blocked_rec.is_none() {
                        blocked_rec = Some(rec);
                    }
                }
                ProgramState::Error => {
                    if error_rec.is_none() {
                        error_rec = Some(rec);
                    }
                }
                ProgramState::Working => {
                    if working_rec.is_none() {
                        working_rec = Some(rec);
                    }
                }
                ProgramState::Done | ProgramState::Idle => {}
            }
        }

        let root = entry.records.get("");
        let (state, blocked_kind, primary_rec) = if let Some(r) = blocked_rec {
            (ProgramState::Blocked, r.kind, Some(r))
        } else if let Some(r) = error_rec {
            (ProgramState::Error, None, Some(r))
        } else if let Some(r) = working_rec {
            (ProgramState::Working, None, Some(r))
        } else if let Some(r) = root
            && r.state == ProgramState::Done
            && self.is_done_unseen(block_id, "", r, now)
        {
            (ProgramState::Done, None, Some(r))
        } else {
            (ProgramState::Idle, None, root)
        };

        let app_name = primary_rec
            .and_then(|r| r.app.clone())
            .or_else(|| root.and_then(|r| r.app.clone()))
            .or_else(|| any_app.map(str::to_owned));
        let status_msg = primary_rec
            .and_then(|r| r.msg.clone().or_else(|| r.title.clone()));

        // Combine OSC 9;4 progress with OSC 7501 record progress if OSC 9;4 is absent.
        let progress = entry.progress.or_else(|| {
            primary_rec
                .and_then(|r| r.progress)
                .map(|p| TerminalProgress::Set(Some(p)))
        });

        BlockActivitySummary {
            state,
            blocked_kind,
            app_name,
            status_msg,
            process_name: entry.process_name.clone(),
            title: entry.title.clone(),
            cwd: entry.cwd.clone(),
            progress,
            unseen_bell: entry.unseen_bell,
            shell_idle: entry.shell_idle,
            exited: entry.exited,
        }
    }

    fn is_done_unseen(
        &self,
        block_id: &str,
        record_id: &str,
        rec: &StatusRecord,
        now: Instant,
    ) -> bool {
        if !rec.live {
            return false;
        }
        if let Some(ttl) = self.done_ttl
            && now.saturating_duration_since(rec.observed_at) >= ttl
        {
            return false;
        }
        match self.seen_done.get(&(block_id.to_owned(), record_id.to_owned())) {
            Some(seen) => seen.state != ProgramState::Done || seen.updated_at != rec.updated_at,
            None => true,
        }
    }
}

/// Rolled-up window/session status across a collection of block summaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupRollup {
    pub state: ProgramState,
    pub blocked_kind: Option<BlockedKind>,
    pub progress: Option<TerminalProgress>,
    pub unseen_bell: bool,
    pub attention_count: usize,
}

pub fn rollup_group<'a>(summaries: impl IntoIterator<Item = &'a BlockActivitySummary>) -> GroupRollup {
    let mut out = GroupRollup::default();
    for s in summaries {
        if s.needs_attention() {
            out.attention_count += 1;
        }
        out.unseen_bell |= s.unseen_bell;
        out.progress = TerminalProgress::merge(out.progress, s.progress);
        if s.state > out.state {
            out.state = s.state;
            out.blocked_kind = s.blocked_kind;
        } else if s.state == ProgramState::Blocked
            && out.state == ProgramState::Blocked
            && out.blocked_kind.is_none()
        {
            out.blocked_kind = s.blocked_kind;
        }
    }
    out
}

/// State quick-filter in the Goto picker (`prefix+g`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum GotoFilter {
    #[default]
    All,
    Blocked,
    Error,
    Working,
    Done,
    Idle,
}

impl GotoFilter {
    pub fn matches(self, state: ProgramState) -> bool {
        match self {
            Self::All => true,
            Self::Blocked => state == ProgramState::Blocked,
            Self::Error => state == ProgramState::Error,
            Self::Working => state == ProgramState::Working,
            Self::Done => state == ProgramState::Done,
            Self::Idle => state == ProgramState::Idle,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Blocked => "blocked",
            Self::Error => "error",
            Self::Working => "working",
            Self::Done => "done",
            Self::Idle => "idle",
        }
    }
}

/// Flattened block row for the Goto picker (`prefix+g`) and `prefix+a` attention queue.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GotoEntry {
    pub session_id: String,
    pub session_label: String,
    pub window_id: String,
    pub window_label: String,
    pub block_id: String,
    pub block_label: String,
    pub app_name: Option<String>,
    pub process_name: Option<String>,
    pub title: Option<String>,
    pub cwd: Option<String>,
    pub state: ProgramState,
    pub blocked_kind: Option<BlockedKind>,
    pub status_msg: Option<String>,
    pub unseen_bell: bool,
    pub is_active: bool,
}

impl GotoEntry {
    pub fn matches_query(&self, query: &str) -> bool {
        let q = query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return true;
        }
        // Space-separated terms must each fuzzy/substring-match across any searchable field.
        let haystack = format!(
            "{} {} {} {} {} {} {}",
            self.session_label,
            self.window_label,
            self.block_label,
            self.app_name.as_deref().unwrap_or(""),
            self.process_name.as_deref().unwrap_or(""),
            self.title.as_deref().unwrap_or(""),
            self.cwd.as_deref().unwrap_or(""),
        )
        .to_ascii_lowercase();
        q.split_whitespace().all(|term| fuzzy_contains(&haystack, term))
    }

    pub fn attention_priority(&self) -> u8 {
        match self.state {
            ProgramState::Blocked => 4,
            ProgramState::Error => 3,
            ProgramState::Done => 2,
            _ if self.unseen_bell => 1,
            _ => 0,
        }
    }
}

fn fuzzy_contains(haystack: &str, needle: &str) -> bool {
    if haystack.contains(needle) {
        return true;
    }
    let mut chars = needle.chars();
    let Some(mut target) = chars.next() else {
        return true;
    };
    for h in haystack.chars() {
        if h == target {
            match chars.next() {
                Some(next) => target = next,
                None => return true,
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn record_tree_rollup_prevents_finished_subagent_from_marking_working_root_done() {
        let now = Instant::now();
        let mut store = ActivityStore::new(3600);
        // Root working, child build/test finishes -> block must stay Working.
        store.apply_event(
            "b1",
            BlockEvent::StatusChanged {
                id: String::new(),
                record: StatusRecord::parse(
                    &json!({"state":"working","app":"claude","updated_at":"t1"}),
                    true,
                    now,
                ),
            },
            false,
        );
        store.apply_event(
            "b1",
            BlockEvent::StatusChanged {
                id: "build/test".into(),
                record: StatusRecord::parse(
                    &json!({"state":"done","effective_app":"cargo","updated_at":"t2"}),
                    true,
                    now,
                ),
            },
            false,
        );
        assert_eq!(store.summary("b1", now).state, ProgramState::Working);

        // Child escalates to Blocked(permission) -> block escalates to Blocked!
        store.apply_event(
            "b1",
            BlockEvent::StatusChanged {
                id: "build/test".into(),
                record: StatusRecord::parse(
                    &json!({"state":"blocked","kind":"permission","updated_at":"t3"}),
                    true,
                    now,
                ),
            },
            false,
        );
        let s = store.summary("b1", now);
        assert_eq!(s.state, ProgramState::Blocked);
        assert_eq!(s.blocked_kind, Some(BlockedKind::Permission));
    }

    #[test]
    fn unseen_done_is_neutral_on_hydration_live_when_unfocused_and_clears_on_focus_or_ttl() {
        let t0 = Instant::now();
        let mut store = ActivityStore::new(60);

        // Read-back hydration with Done stays Idle (neutral).
        let hydrated = StatusRecord::parse(
            &json!({"state":"done","app":"codex","updated_at":"u1"}),
            false,
            t0,
        );
        store.hydrate_status("b1", &[(String::new(), hydrated)]);
        assert_eq!(store.summary("b1", t0).state, ProgramState::Idle);

        // Live transition to Done while unfocused -> Done badge lights up.
        store.apply_event(
            "b1",
            BlockEvent::StatusChanged {
                id: String::new(),
                record: StatusRecord::parse(
                    &json!({"state":"done","app":"codex","updated_at":"u2"}),
                    true,
                    t0,
                ),
            },
            false,
        );
        assert_eq!(store.summary("b1", t0).state, ProgramState::Done);
        // Decays after TTL.
        assert_eq!(
            store.summary("b1", t0 + Duration::from_secs(61)).state,
            ProgramState::Idle
        );

        // Focusing clears Done locally.
        store.mark_block_seen("b1");
        assert_eq!(store.summary("b1", t0).state, ProgramState::Idle);
    }

    #[test]
    fn parses_real_rex_block_event_envelopes_and_ranks_progress() {
        let now = Instant::now();
        let ev = parse_block_event(
            &json!({
                "creator_name": "com.superlogical.terminal",
                "block_id": "block:1",
                "name": "program_status_changed",
                "payload": {
                    "record": {
                        "state": "blocked",
                        "kind": "question",
                        "app": "node",
                        "effective_app": "claude",
                        "msg": "Allow bash?",
                        "progress": 45,
                        "updated_at": "2026-12-13T00:00:00Z"
                    }
                }
            }),
            now,
        )
        .unwrap();
        assert_eq!(ev.0, "block:1");
        match ev.1 {
            BlockEvent::StatusChanged { id, record } => {
                assert_eq!(id, "");
                assert_eq!(record.state, ProgramState::Blocked);
                assert_eq!(record.kind, Some(BlockedKind::Question));
                assert_eq!(record.app.as_deref(), Some("claude"));
                assert_eq!(record.progress, Some(45));
            }
            other => panic!("unexpected event {other:?}"),
        }

        // Progress rollup precedence: Error > Paused > Set > Indeterminate.
        let p = TerminalProgress::merge(
            Some(TerminalProgress::Set(Some(50))),
            Some(TerminalProgress::Paused(Some(20))),
        );
        assert_eq!(p, Some(TerminalProgress::Paused(Some(20))));
        let p2 = TerminalProgress::merge(p, Some(TerminalProgress::Error(None)));
        assert_eq!(p2, Some(TerminalProgress::Error(None)));
    }
}
