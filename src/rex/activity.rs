use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

pub const TERMINAL_CREATOR: &str = "com.superlogical.terminal";

const KNOWN_SHELLS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "nu",
    "nushell",
    "ash",
    "dash",
    "ksh",
    "mksh",
    "tcsh",
    "csh",
    "elvish",
    "xonsh",
    "pwsh",
    "powershell",
    "cmd",
    "cmd.exe",
];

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
            Self::Set(None) | Self::Indeterminate => "...".to_owned(),
            Self::Paused(Some(p)) => format!("||{p}%"),
            Self::Paused(None) => "||".to_owned(),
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
            .then(|| {
                value["progress"]
                    .as_u64()
                    .filter(|p| *p <= 100)
                    .map(|p| p as u8)
            })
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
    pub foreground_pid: Option<i64>,
    pub foreground_is_known_shell: bool,
    /// Shell PID discovered from `child` or `ancestors` (skipping macOS `login`), when known.
    pub discovered_shell_pid: Option<i64>,
    pub has_ancestors: bool,
    /// `Some(true)` if `last_exit` is present, `Some(false)` if explicitly null (full reply),
    /// `None` if omitted (live `process_changed` event).
    pub exited: Option<bool>,
}

/// Parsed terminal `block_event` variants from Rex's control stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BlockEvent {
    StatusChanged { id: String, record: StatusRecord },
    StatusRemoved { ids: Vec<String> },
    Process(ProcessInfo),
    Title(String),
    Pwd(Option<String>),
    Progress(Option<TerminalProgress>),
    Notification { title: String, body: String },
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
        "pwd_changed" => {
            let pwd = body["pwd"]
                .as_str()
                .map(normalize_pwd)
                .filter(|s| !s.is_empty());
            BlockEvent::Pwd(pwd)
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
    let exited = body
        .as_object()
        .and_then(|o| o.get("last_exit"))
        .map(|v| !v.is_null());

    let fg = &body["foreground"];
    let child = &body["child"];
    let ancestors = body["ancestors"].as_array();
    let has_ancestors = ancestors.is_some_and(|a| !a.is_empty());

    let fg_pid = fg["pid"].as_i64();
    let fg_name = extract_process_name(fg);
    let foreground_is_known_shell = fg_name.as_deref().is_some_and(is_known_shell);

    // Resolve the terminal's own shell PID from `child` (if not `login`) or the deepest non-`login`
    // ancestor, requiring its basename to be a known shell so direct `claude`/`vim` layouts are
    // never misclassified as an idle shell.
    let mut discovered_shell_pid = None;
    if let Some(pid) = child["pid"].as_i64()
        && let Some(cname) = extract_process_name(child)
        && is_known_shell(&cname)
    {
        discovered_shell_pid = Some(pid);
    }
    if discovered_shell_pid.is_none()
        && let Some(chain) = ancestors
    {
        for proc_obj in chain.iter().rev() {
            if let Some(pid) = proc_obj["pid"].as_i64()
                && let Some(pname) = extract_process_name(proc_obj)
                && !pname.eq_ignore_ascii_case("login")
                && is_known_shell(&pname)
            {
                discovered_shell_pid = Some(pid);
                break;
            }
        }
    }
    // If foreground itself is a known shell with no ancestors and `child` wasn't sent (event),
    // treat fg_pid as the shell PID only if child wasn't explicitly a non-shell.
    if discovered_shell_pid.is_none()
        && child.is_null()
        && !has_ancestors
        && foreground_is_known_shell
    {
        discovered_shell_pid = fg_pid;
    }

    let name = fg_name.or_else(|| extract_process_name(child));

    // Walk foreground -> ancestors -> child for an absolute CWD (leading '/').
    let cwd = std::iter::once(fg)
        .chain(ancestors.into_iter().flatten())
        .chain(std::iter::once(child))
        .find_map(|p| {
            p["cwd"]
                .as_str()
                .map(str::trim)
                .filter(|s| s.starts_with('/'))
                .map(str::to_owned)
        });

    ProcessInfo {
        name,
        cwd,
        foreground_pid: fg_pid,
        foreground_is_known_shell,
        discovered_shell_pid,
        has_ancestors,
        exited,
    }
}

fn is_known_shell(name: &str) -> bool {
    let base = basename(name.trim_start_matches('-')).to_ascii_lowercase();
    KNOWN_SHELLS.contains(&base.as_str())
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

    /// Highest state that specifically demands user attention (used by sidebar badge counts so
    /// `"2 working"` never appears when 2 Done panes sit beside 1 Working pane).
    pub fn attention_state(&self) -> Option<ProgramState> {
        match self.state {
            ProgramState::Blocked | ProgramState::Error | ProgramState::Done => Some(self.state),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct BlockActivityData {
    records: BTreeMap<String, StatusRecord>,
    ever_status_hydrated: bool,
    progress: Option<TerminalProgress>,
    process_name: Option<String>,
    /// Separate OSC 7 `pwd` vs live foreground `proc_cwd`.
    osc7_pwd: Option<String>,
    proc_cwd: Option<String>,
    title: Option<String>,
    known_shell_pid: Option<i64>,
    foreground_pid: Option<i64>,
    foreground_is_known_shell: bool,
    has_ancestors: bool,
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
    seen_done: HashMap<(String, String), SeenRecord>,
    /// Seconds until an unseen `Done` fades; 0 = never. Shared with the live settings.
    pub done_ttl_secs: Arc<AtomicU64>,
}

impl ActivityStore {
    pub fn new(done_badge_ttl_secs: u64) -> Self {
        Self {
            blocks: HashMap::new(),
            seen_done: HashMap::new(),
            done_ttl_secs: Arc::new(AtomicU64::new(done_badge_ttl_secs)),
        }
    }

    /// Hydrate `program_status` records for `block_id`.
    ///
    /// On a block's FIRST hydration, read-back `Done` records are pre-seeded as seen so attaching
    /// never floods the sidebar with stale completions. On subsequent resyncs (e.g., after
    /// `event_dropped`), existing matching `(updated_at, state)` records preserve their `live`,
    /// `observed_at`, and unseen state so resyncs never erase active `Done` badges.
    pub fn hydrate_status(&mut self, block_id: &str, records: &[(String, StatusRecord)]) {
        let entry = self.blocks.entry(block_id.to_owned()).or_default();
        let is_first = !entry.ever_status_hydrated;
        let prev_records = std::mem::take(&mut entry.records);

        for (id, rec) in records {
            let merged = if let Some(prev) = prev_records.get(id)
                && prev.updated_at == rec.updated_at
                && prev.state == rec.state
            {
                prev.clone()
            } else {
                let mut r = rec.clone();
                if is_first {
                    r.live = false;
                    if r.state == ProgramState::Done {
                        self.seen_done.insert(
                            (block_id.to_owned(), id.clone()),
                            SeenRecord {
                                updated_at: r.updated_at.clone(),
                                state: r.state,
                            },
                        );
                    }
                } else {
                    // Resync discovered a brand-new Done transition whose live event was dropped.
                    r.live = true;
                }
                r
            };
            entry.records.insert(id.clone(), merged);
        }
        entry.ever_status_hydrated = true;
    }

    pub fn hydrate_process(&mut self, block_id: &str, proc_info: ProcessInfo) {
        let entry = self.blocks.entry(block_id.to_owned()).or_default();
        apply_process_info(entry, proc_info);
    }

    pub fn hydrate_title(&mut self, block_id: &str, title: String) {
        let entry = self.blocks.entry(block_id.to_owned()).or_default();
        entry.title = (!title.is_empty()).then_some(title);
    }

    pub fn hydrate_pwd(&mut self, block_id: &str, pwd: Option<String>) {
        let entry = self.blocks.entry(block_id.to_owned()).or_default();
        if let Some(p) = pwd.filter(|s| !s.trim().is_empty()) {
            entry.osc7_pwd = Some(normalize_pwd(&p));
        }
    }

    pub fn clear_progress(&mut self, block_id: &str) {
        if let Some(entry) = self.blocks.get_mut(block_id) {
            entry.progress = None;
        }
    }

    /// Apply a live `BlockEvent`. `is_visible` should be true whenever the block is currently
    /// shown on screen in this client (focused OR visible in an active split pane).
    /// Returns `Some((title, body))` when a `desktop_notification` arrives.
    pub fn apply_event(
        &mut self,
        block_id: &str,
        event: BlockEvent,
        is_visible: bool,
    ) -> Option<(String, String)> {
        let entry = self.blocks.entry(block_id.to_owned()).or_default();
        match event {
            BlockEvent::StatusChanged { id, record } => {
                if record.state == ProgramState::Done && is_visible {
                    self.seen_done.insert(
                        (block_id.to_owned(), id.clone()),
                        SeenRecord {
                            updated_at: record.updated_at.clone(),
                            state: record.state,
                        },
                    );
                } else if record.state != ProgramState::Done {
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
                apply_process_info(entry, proc_info);
            }
            BlockEvent::Title(title) => {
                entry.title = (!title.is_empty()).then_some(title);
            }
            BlockEvent::Pwd(pwd) => {
                if pwd.is_some() {
                    // A live OSC 7 pwd update is fresher than any earlier hydrated proc_cwd.
                    entry.proc_cwd = None;
                }
                entry.osc7_pwd = pwd;
            }
            BlockEvent::Progress(prog) => {
                entry.progress = prog;
            }
            BlockEvent::Bell => {
                if !is_visible {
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

    pub fn retain_blocks(&mut self, live: &std::collections::HashSet<String>) {
        self.blocks.retain(|bid, _| live.contains(bid));
        self.seen_done.retain(|(bid, _), _| live.contains(bid));
    }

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
        // Only show status_msg while the pane has an active non-Idle state.
        let status_msg = if state != ProgramState::Idle {
            primary_rec.and_then(|r| r.msg.clone().or_else(|| r.title.clone()))
        } else {
            None
        };

        let progress = entry.progress.or_else(|| {
            primary_rec
                .and_then(|r| r.progress)
                .map(|p| TerminalProgress::Set(Some(p)))
        });

        // A pane is an idle shell only if: not exited, foreground matches the known shell PID
        // (and is a known shell with no ancestors), AND no OSC 7501 record reports Working/Blocked.
        let shell_idle = !entry.exited
            && !entry.has_ancestors
            && entry.foreground_is_known_shell
            && entry.known_shell_pid.is_some()
            && entry.foreground_pid == entry.known_shell_pid
            && !matches!(state, ProgramState::Working | ProgramState::Blocked);

        // Prefer live foreground process CWD, falling back to OSC 7 shell pwd.
        let cwd = entry.proc_cwd.clone().or_else(|| entry.osc7_pwd.clone());

        BlockActivitySummary {
            state,
            blocked_kind,
            app_name,
            status_msg,
            process_name: entry.process_name.clone(),
            title: entry.title.clone(),
            cwd,
            progress,
            unseen_bell: entry.unseen_bell,
            shell_idle,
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
        let ttl = self.done_ttl_secs.load(Ordering::Relaxed);
        if ttl > 0 && now.saturating_duration_since(rec.observed_at) >= Duration::from_secs(ttl) {
            return false;
        }
        match self
            .seen_done
            .get(&(block_id.to_owned(), record_id.to_owned()))
        {
            Some(seen) => seen.state != ProgramState::Done || seen.updated_at != rec.updated_at,
            None => true,
        }
    }
}

fn apply_process_info(entry: &mut BlockActivityData, info: ProcessInfo) {
    entry.process_name = info.name;
    if info.cwd.is_some() {
        entry.proc_cwd = info.cwd;
    }
    if info.discovered_shell_pid.is_some() {
        entry.known_shell_pid = info.discovered_shell_pid;
    }
    entry.foreground_pid = info.foreground_pid;
    entry.foreground_is_known_shell = info.foreground_is_known_shell;
    entry.has_ancestors = info.has_ancestors;
    if let Some(ex) = info.exited {
        entry.exited = ex;
    } else if info.foreground_pid.is_some() {
        entry.exited = false;
    }
}

/// Rolled-up window/session status across a collection of block summaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GroupRollup {
    pub state: ProgramState,
    pub attention_state: Option<ProgramState>,
    pub blocked_kind: Option<BlockedKind>,
    pub progress: Option<TerminalProgress>,
    pub unseen_bell: bool,
    pub attention_count: usize,
}

pub fn rollup_group<'a>(
    summaries: impl IntoIterator<Item = &'a BlockActivitySummary>,
) -> GroupRollup {
    let mut out = GroupRollup::default();
    for s in summaries {
        if s.needs_attention() {
            out.attention_count += 1;
        }
        if let Some(att) = s.attention_state()
            && out.attention_state.is_none_or(|cur| att > cur)
        {
            out.attention_state = Some(att);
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

/// State quick-filter in the palette's goto view.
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
    /// Cycle order for the palette's Tab key.
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Blocked,
            Self::Blocked => Self::Error,
            Self::Error => Self::Working,
            Self::Working => Self::Done,
            Self::Done => Self::Idle,
            Self::Idle => Self::All,
        }
    }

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

/// Flattened block row for the palette's goto view and the `pane.next_attention` queue.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GotoEntry {
    pub host_id: String,
    pub host_label: String,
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
    /// Score a Goto query against individual fields (never matching across field boundaries),
    /// returning `Some(rank)` where lower rank = better match (0 = substring, 1 = subsequence).
    pub fn match_score(&self, query: &str) -> Option<u8> {
        fields_match_score(
            &[
                &self.host_label,
                &self.session_label,
                &self.window_label,
                &self.block_label,
                self.app_name.as_deref().unwrap_or(""),
                self.process_name.as_deref().unwrap_or(""),
                self.title.as_deref().unwrap_or(""),
                self.cwd.as_deref().unwrap_or(""),
            ],
            query,
        )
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

/// Score `query` against `fields` (never matching across field boundaries): every whitespace
/// term must match some field; `Some(0)` = all substrings, `Some(1)` = some subsequence.
pub fn fields_match_score(fields: &[&str], query: &str) -> Option<u8> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Some(0);
    }
    let fields: Vec<String> = fields.iter().map(|f| f.to_lowercase()).collect();
    let mut worst_rank = 0u8;
    for term in q.split_whitespace() {
        if fields.iter().any(|f| f.contains(term)) {
            continue;
        }
        if fields.iter().any(|f| subsequence_match(f, term)) {
            worst_rank = worst_rank.max(1);
            continue;
        }
        return None;
    }
    Some(worst_rank)
}

fn subsequence_match(haystack: &str, needle: &str) -> bool {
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
    fn shell_idle_distinguishes_direct_app_from_shell_and_survives_live_events() {
        let now = Instant::now();
        let mut store = ActivityStore::new(3600);

        // Direct `vim` pane: foreground == child, NOT a known shell -> NOT idle!
        store.hydrate_process(
            "vim_pane",
            parse_process_body(&json!({
                "last_exit": null,
                "child": { "pid": 100, "name": "vim" },
                "foreground": { "pid": 100, "name": "vim", "cwd": "/repo" },
                "ancestors": []
            })),
        );
        assert!(!store.summary("vim_pane", now).shell_idle);

        // Fish shell pane: hydrated with child=fish, then live `process_changed` omits `child`.
        store.hydrate_process(
            "sh_pane",
            parse_process_body(&json!({
                "last_exit": null,
                "child": { "pid": 200, "name": "fish" },
                "foreground": { "pid": 200, "name": "fish", "cwd": "/repo" },
                "ancestors": []
            })),
        );
        assert!(store.summary("sh_pane", now).shell_idle);

        // Running cargo inside fish -> not idle.
        store.apply_event(
            "sh_pane",
            BlockEvent::Process(parse_process_body(&json!({
                "foreground": { "pid": 205, "name": "cargo", "cwd": "/repo" },
                "ancestors": [{ "pid": 200, "name": "fish" }]
            }))),
            true,
        );
        assert!(!store.summary("sh_pane", now).shell_idle);

        // Back to fish prompt (event omits `child`) -> known_shell_pid preserved, idle again!
        store.apply_event(
            "sh_pane",
            BlockEvent::Process(parse_process_body(&json!({
                "foreground": { "pid": 200, "name": "fish", "cwd": "/repo" },
                "ancestors": []
            }))),
            true,
        );
        assert!(store.summary("sh_pane", now).shell_idle);
    }

    #[test]
    fn native_pi_status_tracks_work_and_unseen_completion() {
        let now = Instant::now();
        let mut store = ActivityStore::new(60);
        for (wire_state, state, visible) in [
            ("working", ProgramState::Working, true),
            ("done", ProgramState::Done, false),
        ] {
            store.apply_event(
                "pi-pane",
                BlockEvent::StatusChanged {
                    id: String::new(),
                    record: StatusRecord::parse(
                        &json!({"state": wire_state, "app": "pi"}),
                        true,
                        now,
                    ),
                },
                visible,
            );
            let summary = store.summary("pi-pane", now);
            assert_eq!(summary.app_name.as_deref(), Some("pi"));
            assert_eq!(summary.state, state);
        }
    }

    #[test]
    fn resync_hydrate_preserves_unseen_done_badge() {
        let t0 = Instant::now();
        let mut store = ActivityStore::new(60);

        // First hydration: empty.
        store.hydrate_status("b1", &[]);
        // Live Done while unfocused -> unseen Done.
        let done_rec = StatusRecord::parse(
            &json!({"state":"done","app":"codex","updated_at":"u2"}),
            true,
            t0,
        );
        store.apply_event(
            "b1",
            BlockEvent::StatusChanged {
                id: String::new(),
                record: done_rec.clone(),
            },
            false,
        );
        assert_eq!(store.summary("b1", t0).state, ProgramState::Done);

        // Subsequent resync after `event_dropped` must NOT wipe out the unseen Done!
        store.hydrate_status("b1", &[(String::new(), done_rec)]);
        assert_eq!(store.summary("b1", t0).state, ProgramState::Done);
    }

    #[test]
    fn goto_match_score_does_not_match_across_field_boundaries() {
        let entry = GotoEntry {
            host_id: "local".into(),
            host_label: "local".into(),
            session_id: "s1".into(),
            session_label: "alpha".into(),
            window_id: "w1".into(),
            window_label: "beta".into(),
            block_id: "b1".into(),
            block_label: "claude".into(),
            app_name: Some("claude".into()),
            process_name: None,
            title: None,
            cwd: Some("/repo".into()),
            state: ProgramState::Idle,
            blocked_kind: None,
            status_msg: None,
            unseen_bell: false,
            is_active: false,
        };
        assert_eq!(entry.match_score("claud"), Some(0)); // substring
        assert_eq!(entry.match_score("cld"), Some(1)); // subsequence within field
        assert_eq!(entry.match_score("cr"), None); // would only match across "claude" + "/repo"
    }
}
