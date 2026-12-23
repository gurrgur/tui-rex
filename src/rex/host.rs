use crate::{
    clipboard,
    config::Config,
    rex::{
        activity::{
            BlockEvent, GotoEntry, ProgramState, StatusRecord, parse_block_event,
            parse_process_body,
        },
        input_queue::InputQueue,
        preview::{MIN_FORMAT_AREA_API, PanePreview, PreviewLoader},
        prompt::{MIN_PROMPT_API, RexPrompt, RexPromptAnswer, parse_prompt_requested},
        state::{
            ActiveTarget, DropRecovery, FloatingLayerInfo, HostState, PaneInfo, SessionItem,
            TERMINAL_CREATOR, WindowTab, classify_event_dropped,
        },
        terminal::{Frame, FrameExtractor, TerminalStream, install_thread_local_kitty_decoder},
        transport::{self, ControlClient},
        wire::{self, DataClosed, HandshakeRejected, TERMINAL_DATA_PROTOCOL, Welcome},
    },
};
use anyhow::Context;
use futures_util::SinkExt;
use rexrs::api::{
    BlockMethod, Direction as SplitDirection, Layout, Side,
    block::Close as BlockClose,
    client::{Keymap, Reply, ReplyError, UndoClose},
    data::Connect as DataConnect,
    focus_history::Reverse as FocusHistoryReverseReq,
    hosts::List as HostsList,
    server::Status as ServerStatus,
    session::{
        Attach, Bootstrap, BootstrapDataTicket, Bounds, CloseWindow, Create, CreateInitialWindow,
        DescribeBlock, Destroy, DisownBlock, FloatBlock, FocusBlock, List as SessionList,
        Move as SessionMove, MoveBlock, MoveWindow, NewSplit, NewWindow, OwnBlock, RaiseLayer,
        ResizeLayer, ResizePane, SetLabel, SetLayerState, SetWindowLabel, SwapBlocks,
        TransferWindow, View as SessionView, ViewLayoutNode, ZoomBlock,
    },
    terminal::{
        Area as TerminalArea, BlobRead as TerminalBlobRead, ClipboardRead as TerminalClipboardRead,
        Format as TerminalFormat, Process as TerminalProcess,
        ProgramStatus as TerminalProgramStatus, Pwd as TerminalPwd, Resize as TerminalResize,
        SetTheme, Size as TerminalSize, Title as TerminalTitle,
    },
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::LocalSet,
};
use tokio_tungstenite::tungstenite::{
    Message,
    protocol::{CloseFrame, frame::coding::CloseCode},
};

const FRAME_BUDGET: Duration = Duration::from_millis(16);
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(20);
const MAX_BACKOFF: Duration = Duration::from_secs(10);
const RPC_TIMEOUT: Duration = Duration::from_secs(10);
const UNDO_HOLD_SECS: i64 = 600;
const NOTICE_TTL: Duration = Duration::from_secs(4);
const MAX_RECENT_NOTIFICATIONS: usize = 16;
const MAX_RECENT_CLIPBOARD: usize = 8;
const MAX_BLOB_READ_BYTES: usize = 4 * 1024 * 1024;
const MAX_INNER_CLIPBOARD_BYTES: usize = 8 * 1024 * 1024;
const BLOB_CHUNK_MAX_BYTES: i64 = 983_040;
const CLIPBOARD_EXPIRY: Duration = Duration::from_secs(12);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScrollAction {
    Delta(isize),
    Top,
    Bottom,
    Prompt(isize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum YankScope {
    Selection,
    Line(u16),
    Screen,
    Scrollback,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connecting,
    Connected,
    Stale,
    Reconnecting(String),
    AccessDenied(String),
    NoServer(String),
}

/// Remote host entry discovered via `hosts.list` on the primary Rex server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveredHost {
    pub id: String,
    pub label: String,
    pub endpoints: Vec<String>,
    pub host_id: Option<String>,
}

/// Sidebar host group item (populated by `HostManager` in multi-host mode or single-entry in
/// single-host mode).
#[derive(Clone, Debug)]
pub struct HostGroupItem {
    pub host_id: String,
    pub label: String,
    pub endpoint: String,
    pub status: ConnectionStatus,
    pub active: bool,
    pub collapsed: bool,
    pub sessions: Vec<SessionItem>,
    pub state: ProgramState,
    pub attention_count: usize,
}

/// Owned snapshot delivered from the per-host `LocalSet` thread to the Render OS thread over a
/// latest-wins watch channel. Frames are wrapped in `Arc` to avoid deep-cloning cell grids.
#[derive(Clone, Debug)]
pub struct HostSnapshot {
    pub host_id: String,
    pub host_label: String,
    pub endpoint: String,
    pub server_host_id: Option<String>,
    pub status: ConnectionStatus,
    pub discovered_hosts: Vec<DiscoveredHost>,
    /// True only once `hosts.list` has succeeded on the current connection (prevents H1 reconnect
    /// races from tearing down remote hosts before discovery completes).
    pub discovered_loaded: bool,
    pub host_groups: Vec<HostGroupItem>,
    pub sessions: Vec<SessionItem>,
    pub windows: Vec<WindowTab>,
    pub layout_root: Option<ViewLayoutNode>,
    /// Tiled layout of every window in the active session (drag peeking draws other tabs).
    pub window_layouts: HashMap<String, ViewLayoutNode>,
    /// Blocks-per-window limit learned from a `conflict` reply (the API doesn't expose it).
    pub block_limit: Option<usize>,
    pub zoomed_block_id: Option<String>,
    pub floating_zoomed_block_id: Option<String>,
    pub floating_layers: Vec<FloatingLayerInfo>,
    pub panes: HashMap<String, PaneInfo>,
    pub frames: HashMap<String, Arc<Frame>>,
    /// Timestamp when each not-yet-ready pane stream started loading (for delaying the
    /// "Restoring" placeholder so fast tab switches don't flicker).
    pub restoring_since: HashMap<String, Instant>,
    pub target: Option<ActiveTarget>,
    pub active_session_label: Option<String>,
    pub active_session_raw_label: Option<String>,
    pub session_empty: bool,
    pub frame: Option<Arc<Frame>>,
    pub owned_by_self: bool,
    pub stream_error: Option<String>,
    pub input_stalled: bool,
    pub shadowed_bindings: Vec<String>,
    pub goto_entries: Vec<GotoEntry>,
    /// Reply to `HostCommand::Preview`, while one is wanted.
    pub preview: Option<Arc<PanePreview>>,
    /// Bounded queue of recent desktop notifications `(seq, raw_message, received_at)` so bursts
    /// between render ticks are never dropped and stale entries after SIGCONT can be skipped.
    pub recent_notifications: VecDeque<(u64, String, Instant)>,
    /// Bounded queue of `(seq, text, created_at)` OSC 52 clipboard writes to emit from the Render
    /// thread so concurrent yanks are never lost and large payloads are never deep-cloned per frame.
    pub recent_clipboard: VecDeque<(u64, Arc<str>, Instant)>,
    /// Active interactive `rex.ui` server prompt offer (API >= 17), if any.
    pub active_prompt: Option<RexPrompt>,
    pub notice: Option<String>,
    pub view_revision: u64,
    pub frame_seq: u64,
}

impl HostSnapshot {
    /// Viewing a host other than the primary one, so there is somewhere to go back to.
    pub fn on_remote_host(&self) -> bool {
        self.host_groups.len() > 1 && self.host_id != "local"
    }

    /// No workspace to type into because there is no connection (yet): the UI shows why, and plain
    /// keys (`r` retry, `q` quit) act on that instead of going to a pane.
    pub fn no_workspace(&self) -> bool {
        match self.status {
            ConnectionStatus::NoServer(_) | ConnectionStatus::AccessDenied(_) => true,
            ConnectionStatus::Connecting | ConnectionStatus::Reconnecting(_) => {
                self.panes.is_empty()
            }
            _ => false,
        }
    }

    pub fn initial(endpoint: String) -> Self {
        Self::initial_for_host("local".to_owned(), "local".to_owned(), endpoint)
    }

    pub fn initial_for_host(host_id: String, host_label: String, endpoint: String) -> Self {
        Self {
            host_id,
            host_label,
            endpoint,
            server_host_id: None,
            status: ConnectionStatus::Connecting,
            discovered_hosts: Vec::new(),
            discovered_loaded: false,
            host_groups: Vec::new(),
            sessions: Vec::new(),
            windows: Vec::new(),
            layout_root: None,
            window_layouts: HashMap::new(),
            block_limit: None,
            zoomed_block_id: None,
            floating_zoomed_block_id: None,
            floating_layers: Vec::new(),
            panes: HashMap::new(),
            frames: HashMap::new(),
            restoring_since: HashMap::new(),
            target: None,
            active_session_label: None,
            active_session_raw_label: None,
            session_empty: false,
            frame: None,
            owned_by_self: false,
            stream_error: None,
            input_stalled: false,
            shadowed_bindings: Vec::new(),
            goto_entries: Vec::new(),
            preview: None,
            recent_notifications: VecDeque::new(),
            recent_clipboard: VecDeque::new(),
            active_prompt: None,
            notice: None,
            view_revision: 0,
            frame_seq: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub enum HostCommand {
    /// Look at `HostSettings` again. Unlike `Retry`, leaves a host alone that is waiting to
    /// reconnect.
    SettingsChanged,
    /// Keep `HostSnapshot::preview` showing `(session, block)`; `None` stops.
    Preview(Option<(String, String)>),
    /// Forward a logical key payload through pipelined `client.key` to the focused block.
    Key(Value),
    /// Forward a logical key payload to a specific block without claiming focus (e.g. ALT_SCROLL).
    KeyTo {
        block_id: String,
        payload: Value,
    },
    /// Forward bracketed paste through `block.event(type="paste")`.
    Paste(String),
    /// Forward mouse or wheel event (`block.event`) to a specific block.
    MouseEvent {
        block_id: String,
        event_type: &'static str,
        payload: Value,
        claim_focus: bool,
    },
    /// Scroll a block's local `ghostty_vt` viewport (`Delta`, `Top`, `Bottom`, or OSC 133 `Prompt`).
    ScrollBlock {
        block_id: String,
        action: ScrollAction,
    },
    /// Pin a tracked selection anchor at viewport `(x, y)` (follows text across scroll/output).
    StartSelection {
        block_id: String,
        start: (u16, u16),
        linewise: bool,
        rectangular: bool,
    },
    /// Extend the active tracked selection anchor to viewport `(x, y)`.
    UpdateSelection {
        block_id: String,
        end: (u16, u16),
        linewise: bool,
        rectangular: bool,
    },
    /// Update local `ghostty_vt` selection in viewport coordinates (fallback when untracked).
    SetSelection {
        block_id: String,
        start: (u16, u16),
        end: (u16, u16),
        rectangular: bool,
    },
    /// Clear any active local selection on a block.
    ClearSelection {
        block_id: String,
    },
    /// Start or clear local `ghostty_vt::search::Search` on a block.
    SearchSet {
        block_id: String,
        needle: Option<String>,
        backward: bool,
    },
    /// Step local search to the next (`older = true`) or previous match.
    SearchStep {
        block_id: String,
        older: bool,
    },
    /// Yank selection, line, visible screen, or full scrollback via `terminal.format` + `blob_read`
    /// (with local `ghostty_vt` fallback) and dispatch to OSC 52 / native clipboard.
    Yank {
        block_id: String,
        scope: YankScope,
    },
    /// Legacy single-pane viewport resize (also used by single-pane tests).
    ViewportResized {
        cols: u16,
        rows: u16,
        cell_px: Option<(u16, u16)>,
    },
    /// Per-block computed content viewport dimensions for the active window.
    PaneViewports {
        rects: HashMap<String, (u16, u16)>,
        cell_px: Option<(u16, u16)>,
    },
    /// Client-local session / window / block selection.
    SelectSession(String),
    SelectWindow(String),
    SelectWindowIndex(usize),
    NextWindow,
    PrevWindow,
    LastWindow,
    FocusBlock {
        block_id: String,
        take_ownership: bool,
    },
    /// Jump straight to `(session_id, window_id, block_id)` from the palette's goto view.
    JumpTo {
        session_id: String,
        window_id: String,
        block_id: String,
    },
    /// Jump to highest-priority pane needing attention (`pane.next_attention`: Blocked > Error > unseen Done > Bell).
    JumpNextAttention,
    /// Trigger lazy full hydration (`process`/`title`/`pwd`) for background sessions when Goto opens.
    HydrateAllForGoto,
    /// Step backward through Rex server focus history (`pane.focus_back`, API >= 19).
    FocusHistoryReverse,
    /// Upgrade a passive background remote host into full active mode (attach + open streams).
    Activate,
    /// Layout & resource mutations.
    NewWindow,
    NewWindowInSession {
        session_id: String,
    },
    MoveWindow {
        window_id: String,
        before_window_id: Option<String>,
    },
    TransferWindow {
        window_id: String,
        to_session_id: String,
    },
    CloseWindow {
        window_id: Option<String>,
    },
    RenameWindow {
        window_id: Option<String>,
        label: String,
    },
    Split {
        direction: SplitDirection,
        side: Side,
        anchor_block_id: Option<String>,
    },
    SwapBlocks {
        block_id: String,
        other_block_id: String,
    },
    /// `session.move`: reorder `session_id` before `before_session_id` (`None` = last), for all
    /// clients.
    MoveSession {
        session_id: String,
        before_session_id: Option<String>,
    },
    /// `session.move_block`: place `block_id` beside `anchor_block_id` (any window of the session).
    MoveBlock {
        block_id: String,
        anchor_block_id: String,
        direction: SplitDirection,
        side: Side,
    },
    ToggleZoom {
        block_id: Option<String>,
    },
    DisownBlock {
        block_id: String,
    },
    /// Floating layer manipulation (Rex API >= 13).
    FloatBlock {
        block_id: String,
    },
    RaiseLayer {
        layer_id: String,
    },
    ResizeLayer {
        layer_id: String,
        bounds: [f64; 4],
    },
    SetLayerState {
        layer_id: String,
        minimized: bool,
        focus: bool,
    },
    /// Reply to an active `rex.ui` server prompt (`client.reply`, API >= 17).
    ReplyPrompt {
        call_id: String,
        answer: RexPromptAnswer,
    },
    CloseBlock {
        block_id: Option<String>,
    },
    UndoClose,
    CreateSession {
        label: Option<String>,
    },
    RenameSession {
        session_id: String,
        label: String,
    },
    DestroySession {
        session_id: String,
    },
    ResizePane {
        direction: SplitDirection,
        before_block_id: String,
        after_block_id: String,
        ratio: f64,
    },
    /// Retry connecting when in `NoServer` or stream error state.
    Retry,
    /// Clean shutdown (detach).
    Shutdown,
}

/// Settings every host thread reads when it needs them, so changes apply at once.
#[derive(Debug)]
pub struct HostSettings {
    /// Start a missing local server (only where `HostConfig::autostart` allows it).
    pub autostart: AtomicBool,
    pub done_badge_ttl_secs: Arc<AtomicU64>,
    pub osc52_clipboard: AtomicBool,
    pub osc52_max_bytes: AtomicUsize,
    /// What to tell programs in panes about colours; `None` = nothing.
    pub pane_colors: Mutex<Option<PaneColors>>,
}

/// Default colours of a pane, as `#rrggbb`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneColors {
    pub background: String,
    pub foreground: String,
    /// `light` or `dark`.
    pub scheme: &'static str,
}

impl HostSettings {
    pub fn new(cfg: &Config) -> Arc<Self> {
        let out = Self {
            autostart: AtomicBool::default(),
            done_badge_ttl_secs: Arc::default(),
            osc52_clipboard: AtomicBool::default(),
            osc52_max_bytes: AtomicUsize::default(),
            pane_colors: Mutex::default(),
        };
        out.update(cfg);
        Arc::new(out)
    }

    pub fn update(&self, cfg: &Config) {
        self.autostart.store(cfg.connection.autostart, Relaxed);
        self.done_badge_ttl_secs
            .store(cfg.ui.done_badge_ttl_secs, Relaxed);
        self.osc52_clipboard.store(cfg.ui.osc52_clipboard, Relaxed);
        self.osc52_max_bytes.store(cfg.ui.osc52_max_bytes, Relaxed);
    }
}

#[derive(Clone, Debug)]
pub struct HostConfig {
    pub host_id: String,
    pub host_label: String,
    pub endpoint: String,
    pub autostart: bool,
    pub discover_hosts: bool,
    /// When `true` (newly discovered remote hosts), connect in passive mode: list sessions and
    /// read views for sidebar/Goto without creating sessions, attaching, or opening terminal data
    /// streams until the user selects or jumps to the host.
    pub passive: bool,
    /// Session ID or label to open, else the server's choice.
    pub preferred_session: Option<String>,
    /// The user named `preferred_session` (`--session`), so say so when it doesn't exist.
    pub session_requested: bool,
    pub preferred_window: Option<String>,
    /// Every chord tui-rex intercepts (checked against the server keymap for shadowed bindings).
    pub shortcut_specs: Vec<String>,
    /// One-time status notice shown on start (config warnings, legacy-terminal limits).
    pub startup_notice: Option<String>,
    pub settings: Arc<HostSettings>,
    pub client_label: String,
}

/// Handle owned by the UI/input thread to communicate with a single host's `LocalSet` OS thread.
pub struct HostHandle {
    cmd_tx: mpsc::UnboundedSender<HostCommand>,
    snapshot_rx: watch::Receiver<HostSnapshot>,
    join: Option<thread::JoinHandle<()>>,
}

impl HostHandle {
    pub fn spawn(config: HostConfig) -> Self {
        Self::spawn_with_wake(config, None)
    }

    pub fn spawn_with_wake(
        config: HostConfig,
        wake_tx: Option<mpsc::UnboundedSender<String>>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshot_rx) = watch::channel(HostSnapshot::initial_for_host(
            config.host_id.clone(),
            config.host_label.clone(),
            config.endpoint.clone(),
        ));

        let thread_name = format!(
            "tui-rex-host-{}",
            config.host_label.chars().take(12).collect::<String>()
        );
        let join = thread::Builder::new()
            .name(thread_name)
            .spawn(move || {
                if let Err(err) = install_thread_local_kitty_decoder() {
                    let mut snap = snapshot_tx.borrow().clone();
                    snap.status =
                        ConnectionStatus::NoServer(format!("Kitty decoder init failed: {err:#}"));
                    let _ = snapshot_tx.send(snap);
                    if let Some(ref w) = wake_tx {
                        let _ = w.send(config.host_id.clone());
                    }
                    return;
                }
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let mut snap = snapshot_tx.borrow().clone();
                        snap.status =
                            ConnectionStatus::NoServer(format!("tokio runtime failed: {err:#}"));
                        let _ = snapshot_tx.send(snap);
                        if let Some(ref w) = wake_tx {
                            let _ = w.send(config.host_id.clone());
                        }
                        return;
                    }
                };
                let local = LocalSet::new();
                rt.block_on(local.run_until(run_host_loop(config, cmd_rx, snapshot_tx, wake_tx)));
            })
            .expect("failed to spawn tui-rex-host thread");

        Self {
            cmd_tx,
            snapshot_rx,
            join: Some(join),
        }
    }

    pub fn send(&self, cmd: HostCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn cmd_sender_clone(&self) -> mpsc::UnboundedSender<HostCommand> {
        self.cmd_tx.clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<HostSnapshot> {
        self.snapshot_rx.clone()
    }

    pub fn latest(&self) -> HostSnapshot {
        self.snapshot_rx.borrow().clone()
    }

    /// Signal the host thread to shut down and detach its `JoinHandle` without blocking the caller.
    pub fn into_shutdown_handle(mut self) -> Option<thread::JoinHandle<()>> {
        let _ = self.cmd_tx.send(HostCommand::Shutdown);
        self.join.take()
    }

    pub fn shutdown_with_timeout(&mut self, timeout: Duration) {
        let _ = self.cmd_tx.send(HostCommand::Shutdown);
        let Some(join) = self.join.take() else {
            return;
        };
        let deadline = Instant::now() + timeout;
        while !join.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if join.is_finished() {
            let _ = join.join();
        }
    }

    pub fn shutdown(&mut self) {
        self.shutdown_with_timeout(Duration::from_secs(2));
    }
}

impl Drop for HostHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// `!Send` state shared between the control task and each active data stream task on `LocalSet`.
struct StreamShared {
    stream: Option<TerminalStream>,
    extractor: FrameExtractor,
    dirty: bool,
    last_published_frame: Option<Arc<Frame>>,
}

enum StreamSignal {
    BytesReady {
        block_id: String,
    },
    Error {
        block_id: String,
        message: String,
    },
    NeedFreshTicket {
        session_id: String,
        block_id: String,
    },
}

struct ActiveStreamTask {
    session_id: String,
    started_at: Instant,
    shared: Rc<RefCell<StreamShared>>,
    cancel_tx: Option<oneshot::Sender<()>>,
    abort: tokio::task::AbortHandle,
    ticket_tx: mpsc::UnboundedSender<Result<String, String>>,
}

impl ActiveStreamTask {
    fn stop(mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        } else {
            self.abort.abort();
        }
    }
}

/// What the UI wants to see, kept across reconnects.
#[derive(Clone, Debug, Default)]
struct DesiredViewports {
    /// Explicit per-block content dimensions computed by the UI layout engine.
    per_block: HashMap<String, (u16, u16)>,
    /// Fallback single-pane dimensions when caller sends `ViewportResized`.
    fallback: Option<(u16, u16)>,
    cell_px: Option<(u16, u16)>,
    /// `(session, block)` selected in "Go to Pane".
    preview: Option<(String, String)>,
}

impl DesiredViewports {
    fn size_for(&self, block_id: &str) -> Option<(u16, u16)> {
        self.per_block
            .get(block_id)
            .copied()
            .or(self.fallback)
            .filter(|&(c, r)| c > 0 && r > 0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BorderKey {
    direction: String,
    before_block_id: String,
    after_block_id: String,
}

struct PendingBorderResize {
    direction: SplitDirection,
    before_block_id: String,
    after_block_id: String,
    ratio: f64,
}

/// Make the next connection reopen what `snap` last showed rather than the startup preference, and
/// drop the one-time startup messages. No-op until a connection has shown a session.
fn resume_where_left_off(config: &mut HostConfig, snap: &HostSnapshot) {
    let (session, window) = match &snap.target {
        Some(t) => (t.session_id.clone(), Some(t.window_id.clone())),
        None => match snap.sessions.iter().find(|s| s.active) {
            Some(s) => (s.session_id.clone(), None),
            None => return,
        },
    };
    config.preferred_session = Some(session);
    config.preferred_window = window;
    config.session_requested = false;
    config.startup_notice = None;
}

async fn run_host_loop(
    mut config: HostConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<HostCommand>,
    snapshot_tx: watch::Sender<HostSnapshot>,
    wake_tx: Option<mpsc::UnboundedSender<String>>,
) {
    let mut backoff = Duration::from_millis(250);
    let mut reconnect_token: Option<String> = None;
    let mut desired_viewports = DesiredViewports::default();
    let mut frame_seq: u64 = 0;
    // Monotonic across reconnects so the Render thread never drops post-reconnect notifications/yanks.
    let mut notification_seq: u64 = 0;
    let mut clipboard_seq: u64 = 0;
    // Persisted across reconnects so primary reconnect never tears down remote hosts (H1).
    let mut persisted_server_host_id: Option<String> = None;
    let mut persisted_discovered_hosts: Vec<DiscoveredHost> = Vec::new();
    let mut is_passive = config.passive;
    // Only announce the first attempt and explicit retries: automatic retries keep showing why the
    // last attempt failed instead of flickering between the two.
    let mut announce_connecting = true;

    loop {
        if std::mem::take(&mut announce_connecting) {
            publish_status(
                &snapshot_tx,
                &config.host_id,
                &config.endpoint,
                ConnectionStatus::Connecting,
                &mut frame_seq,
                wake_tx.as_ref(),
            );
        }

        if let Err(err) = transport::ensure_local_server(
            &config.endpoint,
            config.autostart && config.settings.autostart.load(Relaxed),
        )
        .await
        {
            publish_status(
                &snapshot_tx,
                &config.host_id,
                &config.endpoint,
                ConnectionStatus::NoServer(format!("{err:#}")),
                &mut frame_seq,
                wake_tx.as_ref(),
            );
            loop {
                match cmd_rx.recv().await {
                    Some(HostCommand::Retry) => {
                        announce_connecting = true;
                        break;
                    }
                    Some(HostCommand::Activate) => is_passive = false,
                    Some(HostCommand::Preview(target)) => desired_viewports.preview = target,
                    Some(HostCommand::ViewportResized {
                        cols,
                        rows,
                        cell_px,
                    }) => {
                        desired_viewports.fallback = Some((cols, rows));
                        desired_viewports.cell_px = cell_px;
                    }
                    Some(HostCommand::PaneViewports { rects, cell_px }) => {
                        desired_viewports.per_block = rects;
                        desired_viewports.cell_px = cell_px;
                    }
                    Some(HostCommand::Shutdown) | None => return,
                    Some(_) => {}
                }
            }
            continue;
        }

        match transport::connect_control(
            &config.endpoint,
            &config.client_label,
            reconnect_token.as_deref(),
        )
        .await
        {
            Ok(client) => {
                backoff = Duration::from_millis(250);
                reconnect_token = client
                    .welcome()
                    .client
                    .as_ref()
                    .map(|c| c.reconnect_token.clone());
                let should_exit = run_connected_session(
                    &config,
                    client,
                    &mut cmd_rx,
                    &snapshot_tx,
                    wake_tx.as_ref(),
                    &mut desired_viewports,
                    &mut frame_seq,
                    &mut notification_seq,
                    &mut clipboard_seq,
                    &mut persisted_server_host_id,
                    &mut persisted_discovered_hosts,
                    &mut is_passive,
                )
                .await;
                if should_exit {
                    return;
                }
                resume_where_left_off(&mut config, &snapshot_tx.borrow());
            }
            Err(err) => {
                let status = if transport::is_access_denied(&err) {
                    ConnectionStatus::AccessDenied(format!("{err:#}"))
                } else {
                    ConnectionStatus::Reconnecting(format!("{err:#}"))
                };
                publish_status(
                    &snapshot_tx,
                    &config.host_id,
                    &config.endpoint,
                    status,
                    &mut frame_seq,
                    wake_tx.as_ref(),
                );
            }
        }

        let sleep = tokio::time::sleep(backoff);
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = &mut sleep => break,
                cmd = cmd_rx.recv() => match cmd {
                    Some(HostCommand::Shutdown) | None => return,
                    Some(HostCommand::Retry) => {
                        announce_connecting = true;
                        break;
                    }
                    Some(HostCommand::Activate) => is_passive = false,
                    Some(HostCommand::Preview(target)) => desired_viewports.preview = target,
                    Some(HostCommand::ViewportResized { cols, rows, cell_px }) => {
                        desired_viewports.fallback = Some((cols, rows));
                        desired_viewports.cell_px = cell_px;
                    }
                    Some(HostCommand::PaneViewports { rects, cell_px }) => {
                        desired_viewports.per_block = rects;
                        desired_viewports.cell_px = cell_px;
                    }
                    Some(_) => {}
                }
            }
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
}

fn publish_status(
    snapshot_tx: &watch::Sender<HostSnapshot>,
    host_id: &str,
    endpoint: &str,
    status: ConnectionStatus,
    frame_seq: &mut u64,
    wake_tx: Option<&mpsc::UnboundedSender<String>>,
) {
    *frame_seq += 1;
    let mut snap = snapshot_tx.borrow().clone();
    snap.endpoint = endpoint.to_owned();
    snap.status = status;
    snap.frame_seq = *frame_seq;
    let _ = snapshot_tx.send(snap);
    if let Some(w) = wake_tx {
        let _ = w.send(host_id.to_owned());
    }
}

async fn call_timed<M: rexrs::api::Method>(
    client: &mut ControlClient,
    req: M,
) -> anyhow::Result<M::Response> {
    tokio::time::timeout(RPC_TIMEOUT, client.call(req))
        .await
        .context("Rex RPC timed out")?
        .map_err(Into::into)
}

async fn call_with_seq_timed<M: rexrs::api::Method>(
    client: &mut ControlClient,
    req: M,
) -> anyhow::Result<rexrs::Reply<M::Response>> {
    tokio::time::timeout(RPC_TIMEOUT, client.call_with_seq(req))
        .await
        .context("Rex RPC timed out")?
        .map_err(Into::into)
}

struct SideChannels {
    host_id: String,
    host_label: String,
    server_host_id: Option<String>,
    discovered_hosts: Vec<DiscoveredHost>,
    discovered_loaded: bool,
    wake_tx: Option<mpsc::UnboundedSender<String>>,
    notifications: VecDeque<(u64, String, Instant)>,
    clipboard: VecDeque<(u64, Arc<str>, Instant)>,
    active_prompt: Option<RexPrompt>,
    preview: Option<Arc<PanePreview>>,
}

#[allow(clippy::too_many_arguments)]
async fn run_connected_session(
    config: &HostConfig,
    mut client: ControlClient,
    cmd_rx: &mut mpsc::UnboundedReceiver<HostCommand>,
    snapshot_tx: &watch::Sender<HostSnapshot>,
    wake_tx: Option<&mpsc::UnboundedSender<String>>,
    desired_viewports: &mut DesiredViewports,
    frame_seq: &mut u64,
    notification_seq: &mut u64,
    clipboard_seq: &mut u64,
    persisted_server_host_id: &mut Option<String>,
    persisted_discovered_hosts: &mut Vec<DiscoveredHost>,
    is_passive: &mut bool,
) -> bool {
    let api_revision = client.welcome().api_revision;
    let mut state = HostState::sharing_ttl(Arc::clone(&config.settings.done_badge_ttl_secs));
    let mut input_queue = InputQueue::new();
    let mut bootstrap_tickets: HashMap<String, String> = HashMap::new();
    let mut active_streams: HashMap<String, ActiveStreamTask> = HashMap::new();
    let mut stream_errors: HashMap<String, String> = HashMap::new();
    let (stream_sig_tx, mut stream_sig_rx) = mpsc::unbounded_channel::<StreamSignal>();
    let mut last_sent_resize: HashMap<String, (u16, u16)> = HashMap::new();
    let mut pending_resize_at: Option<Instant> = None;
    let mut next_frame_at: Option<Instant> = None;
    let mut is_stale = false;
    let mut shadowed_bindings: Vec<String> = Vec::new();
    let mut notice: Option<(String, Instant)> = None;
    if let Some(msg) = &config.startup_notice {
        set_notice(&mut notice, msg.clone());
    }
    let mut channels = SideChannels {
        host_id: config.host_id.clone(),
        host_label: config.host_label.clone(),
        server_host_id: persisted_server_host_id.clone(),
        discovered_hosts: persisted_discovered_hosts.clone(),
        discovered_loaded: false,
        wake_tx: wake_tx.cloned(),
        notifications: VecDeque::new(),
        clipboard: VecDeque::new(),
        active_prompt: None,
        preview: None,
    };
    let mut told_colors: HashMap<String, PaneColors> = HashMap::new();
    let mut preview = PreviewLoader::default();
    preview.set_target(desired_viewports.preview.clone());
    let mut pending_border_resizes: HashMap<BorderKey, PendingBorderResize> = HashMap::new();
    let mut border_resize_at: Option<Instant> = None;
    let mut pending_layer_resizes: HashMap<String, [f64; 4]> = HashMap::new();
    let mut layer_resize_at: Option<Instant> = None;
    let mut pending_mouse_motion: HashMap<String, Value> = HashMap::new();
    let mut motion_flush_at: Option<Instant> = None;
    // Incremental background hydration queue (non-blocking: fetched via `SessionView` without
    // attaching to the user's background sessions, paced across loop ticks so input never stalls).
    let mut bg_view_queue: VecDeque<String> = VecDeque::new();
    let mut hydrate_all_requested = false;

    // 1. Bootstrap control connection with event_scope = "all" and terminal data_tickets.
    let mut ticket_req = BootstrapDataTicket::new(TERMINAL_CREATOR, "terminal");
    ticket_req.subprotocol = Some(TERMINAL_DATA_PROTOCOL.to_owned());

    let mut boot_req = Bootstrap::new("all");
    if let Some(pref) = config.preferred_session.as_deref()
        && pref.starts_with("session:")
    {
        boot_req.preferred_session_id = Some(pref.to_owned());
    }
    boot_req.data_tickets = vec![ticket_req];

    let boot_reply = match call_with_seq_timed(&mut client, boot_req).await {
        Ok(r) => r,
        Err(err) => {
            publish_status(
                snapshot_tx,
                &config.host_id,
                &config.endpoint,
                ConnectionStatus::Reconnecting(format!("bootstrap failed: {err:#}")),
                frame_seq,
                wake_tx,
            );
            return false;
        }
    };
    let boot_seq = boot_reply.seq;
    let boot = boot_reply.value;
    state.client_id = boot.client_id;
    state.sessions = boot.attach_all.sessions;

    for ticket in boot.data_tickets {
        bootstrap_tickets.insert(ticket.block_id, ticket.ticket);
    }
    for attached in boot.attached_sessions {
        let sid = attached.session.session_id.clone();
        state.attached_sessions.insert(sid.clone());
        state.apply_view(&sid, attached.view, boot_seq);
    }
    if let Some(selected) = boot.selected_session {
        let sid = selected.session.session_id.clone();
        state.attached_sessions.insert(sid.clone());
        state.apply_view(&sid, selected.view, boot_seq);
    }

    // Match preferred session by label if provided.
    if let Some(pref) = config.preferred_session.as_deref()
        && let Some(matched) = state
            .sessions
            .iter()
            .find(|s| s.session_id == pref || s.label == pref)
    {
        let sid = matched.session_id.clone();
        if !state.attached_sessions.contains(&sid)
            && let Ok(reply) = call_with_seq_timed(&mut client, Attach::new(&sid)).await
        {
            state.attached_sessions.insert(sid.clone());
            state.apply_view(&sid, reply.value.view, reply.seq);
        }
        state.active_session_id = Some(sid);
        state.active_window_id = None;
        state.active_block_id = None;
        state.reconcile_selection();
    } else if config.session_requested
        && let Some(pref) = &config.preferred_session
    {
        let missing = format!("session `{pref}` not found");
        let msg = match &config.startup_notice {
            Some(first) => format!("{missing} · {first}"),
            None => missing,
        };
        set_notice(&mut notice, msg);
    }

    // Restore preferred window from state.json if it exists in the active session.
    if let Some(pref_win) = config.preferred_window.as_deref() {
        let _ = state.select_local_window(pref_win.to_owned());
    }

    // If the server has no sessions yet, create one ONLY when active (never create sessions
    // automatically on passive background remote hosts, H3).
    if state.sessions.is_empty() && !*is_passive {
        let mut create = Create::new();
        create.initial_windows = vec![CreateInitialWindow::new().layout(Layout::shell())];
        if let Ok(created) = call_timed(&mut client, create).await {
            let sid = created.session_id;
            if let Ok(reply) = call_with_seq_timed(&mut client, Attach::new(&sid)).await {
                state.attached_sessions.insert(sid.clone());
                state.apply_view(&sid, reply.value.view, reply.seq);
                state.active_session_id = Some(sid);
                state.reconcile_selection();
            }
        }
    }

    // Start active window streams (only when non-passive) and publish the first snapshot
    // IMMEDIATELY before hydrating background sessions so the user never stares at "CONNECTING".
    if !*is_passive {
        state.mark_visible_blocks_seen();
        sync_active_window_resources(
            config,
            &mut client,
            &mut state,
            &mut bootstrap_tickets,
            &mut active_streams,
            &mut stream_errors,
            &stream_sig_tx,
        )
        .await;
        if !desired_viewports.per_block.is_empty() || desired_viewports.fallback.is_some() {
            pending_resize_at = Some(Instant::now());
        }
    }

    publish_snapshot(
        snapshot_tx,
        &config.endpoint,
        ConnectionStatus::Connected,
        &state,
        &active_streams,
        &stream_errors,
        input_queue.is_stalled(),
        &shadowed_bindings,
        &channels,
        current_notice(&mut notice, Instant::now()),
        frame_seq,
    );

    // Fetch server keymap, server.status (for local host_id deduplication), hosts.list (when
    // multi-host discovery is enabled), and queue background `SessionView` fetches (NEVER `Attach`
    // background sessions, keeping tui-rex out of their ownership handoff queue).
    refresh_shadowed_bindings(&mut client, &config.shortcut_specs, &mut shadowed_bindings).await;
    if let Ok(st) = call_timed(&mut client, ServerStatus::new()).await {
        channels.server_host_id = st.host_id.clone();
        *persisted_server_host_id = st.host_id;
    }
    if config.discover_hosts
        && refresh_discovered_hosts(&mut client, &mut channels.discovered_hosts).await
    {
        channels.discovered_loaded = true;
        *persisted_discovered_hosts = channels.discovered_hosts.clone();
        publish_snapshot(
            snapshot_tx,
            &config.endpoint,
            ConnectionStatus::Connected,
            &state,
            &active_streams,
            &stream_errors,
            input_queue.is_stalled(),
            &shadowed_bindings,
            &channels,
            current_notice(&mut notice, Instant::now()),
            frame_seq,
        );
    }
    for s in &state.sessions {
        if !state.views.contains_key(&s.session_id) {
            bg_view_queue.push_back(s.session_id.clone());
        }
    }
    let mut bg_hydrate_at: Option<Instant> = Some(Instant::now());
    let mut focus_history_cursor: Option<u64> = None;

    loop {
        if !*is_passive {
            let wanted = config
                .settings
                .pane_colors
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            tell_pane_colors(&mut client, &state, wanted.as_ref(), &mut told_colors).await;
        }
        let stall_sleep = async {
            match input_queue.next_deadline() {
                Some(dl) => tokio::time::sleep_until(tokio::time::Instant::from_std(dl)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let resize_sleep = async {
            match pending_resize_at {
                Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let border_sleep = async {
            match border_resize_at {
                Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let layer_sleep = async {
            match layer_resize_at {
                Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let motion_sleep = async {
            match motion_flush_at {
                Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let frame_sleep = async {
            match next_frame_at {
                Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let notice_sleep = async {
            match notice.as_ref() {
                Some((_, exp)) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(*exp)).await
                }
                None => std::future::pending::<()>().await,
            }
        };
        let bg_hydrate_sleep = async {
            match bg_hydrate_at {
                Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                None => std::future::pending::<()>().await,
            }
        };
        let prompt_sleep = async {
            match channels.active_prompt.as_ref() {
                Some(p) => {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(p.deadline)).await
                }
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            event_res = client.next_event() => {
                match event_res {
                    Ok(ev) => {
                        let prev_visible: HashSet<String> =
                            state.visible_terminal_block_ids().into_iter().collect();
                        let now = Instant::now();
                        let prev_owners: HashMap<String, Option<String>> = state
                            .active_window_panes(&stream_errors, now)
                            .into_iter()
                            .map(|(id, p)| (id, p.owner))
                            .collect();

                        handle_control_event(
                            config,
                            &mut client,
                            api_revision,
                            &mut state,
                            &mut is_stale,
                            &config.shortcut_specs,
                            &mut shadowed_bindings,
                            notification_seq,
                            clipboard_seq,
                            &mut channels,
                            persisted_discovered_hosts,
                            &mut notice,
                            &mut bg_view_queue,
                            *is_passive,
                            ev,
                        ).await;

                        // Schedule incremental hydration instead of blocking the hot loop.
                        if !bg_view_queue.is_empty()
                            || !state.unhydrated_full_blocks(hydrate_all_requested).is_empty()
                            || !state.unhydrated_background_status_blocks().is_empty()
                        {
                            bg_hydrate_at.get_or_insert_with(Instant::now);
                        }
                        state.mark_visible_blocks_seen();

                        let now = Instant::now();
                        let new_visible: HashSet<String> =
                            state.visible_terminal_block_ids().into_iter().collect();
                        let new_owners: HashMap<String, Option<String>> = state
                            .active_window_panes(&stream_errors, now)
                            .into_iter()
                            .map(|(id, p)| (id, p.owner))
                            .collect();

                        for (bid, new_owner) in &new_owners {
                            if prev_owners.get(bid) != Some(new_owner) {
                                last_sent_resize.remove(bid);
                            }
                        }

                        if !*is_passive && new_visible != prev_visible {
                            for bid in &prev_visible {
                                if !new_visible.contains(bid) {
                                    last_sent_resize.remove(bid);
                                    stream_errors.remove(bid);
                                }
                            }
                            sync_active_window_resources(
                                config,
                                &mut client,
                                &mut state,
                                &mut bootstrap_tickets,
                                &mut active_streams,
                                &mut stream_errors,
                                &stream_sig_tx,
                            ).await;
                        } else if !*is_passive {
                            describe_missing_non_terminals(&mut client, &mut state).await;
                        }

                        if !desired_viewports.per_block.is_empty() || desired_viewports.fallback.is_some() {
                            pending_resize_at.get_or_insert_with(Instant::now);
                        }
                        publish_snapshot(
                            snapshot_tx,
                            &config.endpoint,
                            if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                            &state,
                            &active_streams,
                            &stream_errors,
                            input_queue.is_stalled(),
                            &shadowed_bindings,
                            &channels,
                            current_notice(&mut notice, Instant::now()),
                            frame_seq,
                        );
                    }
                    Err(err) => {
                        stop_all_streams(&mut active_streams);
                        input_queue.clear_on_disconnect();
                        publish_status(
                            snapshot_tx,
                            &config.host_id,
                            &config.endpoint,
                            ConnectionStatus::Reconnecting(format!("{err:#}")),
                            frame_seq,
                            wake_tx,
                        );
                        return false;
                    }
                }
            }

            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else {
                    stop_all_streams(&mut active_streams);
                    let _ = tokio::time::timeout(Duration::from_millis(500), client.close()).await;
                    return true;
                };
                // Reset focus-history walk cursor on any user action other than stepping back,
                // passive viewport/hover updates, or Goto background hydration.
                if !matches!(
                    cmd,
                    HostCommand::FocusHistoryReverse
                        | HostCommand::PaneViewports { .. }
                        | HostCommand::Preview(_)
                        | HostCommand::SettingsChanged
                        | HostCommand::ViewportResized { .. }
                        | HostCommand::MouseEvent { .. }
                        | HostCommand::HydrateAllForGoto
                ) {
                    focus_history_cursor = None;
                }
                match cmd {
                    HostCommand::Activate => {
                        if *is_passive {
                            *is_passive = false;
                            if let Some(sid) = state.active_session_id.clone()
                                && !state.attached_sessions.contains(&sid)
                                && let Ok(reply) = call_with_seq_timed(&mut client, Attach::new(&sid)).await
                            {
                                state.attached_sessions.insert(sid.clone());
                                state.apply_view(&sid, reply.value.view, reply.seq);
                                state.reconcile_selection();
                            }
                            sync_active_window_resources(
                                config,
                                &mut client,
                                &mut state,
                                &mut bootstrap_tickets,
                                &mut active_streams,
                                &mut stream_errors,
                                &stream_sig_tx,
                            )
                            .await;
                            pending_resize_at = Some(Instant::now());
                        }
                    }
                    HostCommand::Shutdown => {
                        stop_all_streams(&mut active_streams);
                        let _ = tokio::time::timeout(Duration::from_millis(500), client.close()).await;
                        return true;
                    }
                    HostCommand::Key(key_payload) => {
                        if let Some(target) = state.active_target()
                            && target.is_terminal
                        {
                            if target.owner.as_deref() != Some(state.client_id.as_str()) {
                                claim_focus_and_ownership(&mut client, &mut state, &target.session_id, &target.block_id).await;
                                last_sent_resize.remove(&target.block_id);
                                pending_resize_at = Some(Instant::now());
                            }
                            let now = Instant::now();
                            input_queue.poll_completions(now);
                            if !input_queue.can_accept() {
                                input_queue.mark_dropped(now);
                            } else {
                                let payload = json!({
                                    "session_id": target.session_id,
                                    "block_id": target.block_id,
                                    "key": key_payload,
                                });
                                match client.transport().detach("client.key", payload).await {
                                    Ok(rx) => {
                                        input_queue.push(rx, now);
                                    }
                                    Err(_) => {
                                        stop_all_streams(&mut active_streams);
                                        return false;
                                    }
                                }
                            }
                        }
                    }
                    HostCommand::KeyTo { block_id, payload } => {
                        if let Some(sid) = state.active_session_id.clone()
                            && state.has_block_in_active_window(&block_id)
                        {
                            let now = Instant::now();
                            input_queue.poll_completions(now);
                            if input_queue.can_accept() {
                                let wire = json!({
                                    "session_id": sid,
                                    "block_id": block_id,
                                    "key": payload,
                                });
                                if let Ok(rx) = client.transport().detach("client.key", wire).await {
                                    input_queue.push(rx, now);
                                }
                            }
                        }
                    }
                    HostCommand::Paste(text) => {
                        if let Some(target) = state.active_target()
                            && target.is_terminal
                        {
                            if target.owner.as_deref() != Some(state.client_id.as_str()) {
                                claim_focus_and_ownership(&mut client, &mut state, &target.session_id, &target.block_id).await;
                                last_sent_resize.remove(&target.block_id);
                            }
                            let now = Instant::now();
                            input_queue.poll_completions(now);
                            if !input_queue.can_accept() {
                                input_queue.mark_dropped(now);
                            } else {
                                let payload = json!({
                                    "session_id": target.session_id,
                                    "block_id": target.block_id,
                                    "event": {
                                        "type": "paste",
                                        "payload": { "text": text }
                                    }
                                });
                                match client.transport().detach("block.event", payload).await {
                                    Ok(rx) => {
                                        input_queue.push(rx, now);
                                    }
                                    Err(rexrs::Error::RequestTooLarge { .. }) => {
                                        input_queue.mark_dropped(now);
                                        set_notice(&mut notice, "Paste too large for Rex message limit");
                                    }
                                    Err(_) => {
                                        stop_all_streams(&mut active_streams);
                                        return false;
                                    }
                                }
                            }
                        }
                    }
                    HostCommand::MouseEvent {
                        block_id,
                        event_type,
                        payload,
                        claim_focus,
                    } => {
                        if let Some(sid) = state.active_session_id.clone()
                            && state.has_block_in_active_window(&block_id)
                        {
                            if claim_focus {
                                state.active_block_id = Some(block_id.clone());
                                state.mark_visible_blocks_seen();
                                let owned = state
                                    .active_window_panes(&stream_errors, Instant::now())
                                    .get(&block_id)
                                    .is_some_and(|p| p.owned_by_self);
                                if !owned {
                                    claim_focus_and_ownership(&mut client, &mut state, &sid, &block_id).await;
                                    last_sent_resize.remove(&block_id);
                                    pending_resize_at = Some(Instant::now());
                                } else {
                                    let _ = call_timed(&mut client, FocusBlock::new(&sid, &block_id)).await;
                                }
                            }
                            let is_motion = event_type == "mouse"
                                && payload["action"].as_str() == Some("motion");
                            if is_motion {
                                // Coalesce latest motion per block so moving the mouse never
                                // saturates the keyboard `InputQueue`.
                                pending_mouse_motion.insert(block_id, payload);
                                motion_flush_at.get_or_insert_with(|| Instant::now() + FRAME_BUDGET);
                            } else {
                                // Flush any pending motion for this block first so press/release
                                // ordering is preserved, then send press/release/wheel without
                                // letting InputQueue saturation drop a release.
                                if let Some(motion) = pending_mouse_motion.remove(&block_id) {
                                    let m_wire = json!({
                                        "session_id": sid,
                                        "block_id": block_id,
                                        "event": { "type": "mouse", "payload": motion }
                                    });
                                    let _ = client.transport().detach("block.event", m_wire).await;
                                }
                                let wire_payload = json!({
                                    "session_id": sid,
                                    "block_id": block_id,
                                    "event": {
                                        "type": event_type,
                                        "payload": payload,
                                    }
                                });
                                let _ = client.transport().detach("block.event", wire_payload).await;
                            }
                        }
                    }
                    HostCommand::ScrollBlock { block_id, action } => {
                        if let Some(task) = active_streams.get(&block_id) {
                            let mut shared = task.shared.borrow_mut();
                            if let Some(stream) = shared.stream.as_mut() {
                                let moved = match action {
                                    ScrollAction::Delta(d) => stream.scroll_viewport(d),
                                    ScrollAction::Top => stream.scroll_top(),
                                    ScrollAction::Bottom => stream.scroll_bottom(),
                                    ScrollAction::Prompt(d) => stream.scroll_prompt(d),
                                };
                                if moved {
                                    shared.dirty = true;
                                    next_frame_at.get_or_insert_with(Instant::now);
                                }
                            }
                        }
                    }
                    HostCommand::StartSelection {
                        block_id,
                        start,
                        linewise,
                        rectangular,
                    } => {
                        if let Some(task) = active_streams.get(&block_id) {
                            let mut shared = task.shared.borrow_mut();
                            if let Some(stream) = shared.stream.as_mut()
                                && stream.start_tracked_selection(start, linewise, rectangular)
                            {
                                shared.dirty = true;
                                next_frame_at.get_or_insert_with(Instant::now);
                            }
                        }
                    }
                    HostCommand::UpdateSelection {
                        block_id,
                        end,
                        linewise,
                        rectangular,
                    } => {
                        if let Some(task) = active_streams.get(&block_id) {
                            let mut shared = task.shared.borrow_mut();
                            if let Some(stream) = shared.stream.as_mut()
                                && stream.update_tracked_selection(end, linewise, rectangular)
                            {
                                shared.dirty = true;
                                next_frame_at.get_or_insert_with(Instant::now);
                            }
                        }
                    }
                    HostCommand::SetSelection {
                        block_id,
                        start,
                        end,
                        rectangular,
                    } => {
                        if let Some(task) = active_streams.get(&block_id) {
                            let mut shared = task.shared.borrow_mut();
                            if let Some(stream) = shared.stream.as_mut()
                                && stream.set_viewport_selection(start, end, rectangular)
                            {
                                shared.dirty = true;
                                next_frame_at.get_or_insert_with(Instant::now);
                            }
                        }
                    }
                    HostCommand::ClearSelection { block_id } => {
                        if let Some(task) = active_streams.get(&block_id) {
                            let mut shared = task.shared.borrow_mut();
                            if let Some(stream) = shared.stream.as_mut()
                                && stream.clear_selection()
                            {
                                shared.dirty = true;
                                next_frame_at.get_or_insert_with(Instant::now);
                            }
                        }
                    }
                    HostCommand::SearchSet {
                        block_id,
                        needle,
                        backward,
                    } => {
                        if let Some(task) = active_streams.get(&block_id) {
                            let mut shared = task.shared.borrow_mut();
                            if let Some(stream) = shared.stream.as_mut() {
                                let (total, _) = stream.search_set(needle.as_deref(), backward);
                                if needle.as_deref().is_some_and(|s| !s.is_empty()) && total == 0 {
                                    set_notice(&mut notice, "Pattern not found");
                                }
                                shared.dirty = true;
                                next_frame_at.get_or_insert_with(Instant::now);
                            }
                        }
                    }
                    HostCommand::SearchStep { block_id, older } => {
                        if let Some(task) = active_streams.get(&block_id) {
                            let mut shared = task.shared.borrow_mut();
                            if let Some(stream) = shared.stream.as_mut() {
                                let (total, _) = stream.search_step(older);
                                if total == 0 {
                                    set_notice(&mut notice, "No search matches");
                                }
                                shared.dirty = true;
                                next_frame_at.get_or_insert_with(Instant::now);
                            }
                        }
                    }
                    HostCommand::Yank { block_id, scope } => {
                        let text = yank_block_text(
                            &mut client,
                            api_revision,
                            &state,
                            &active_streams,
                            &block_id,
                            scope,
                        )
                        .await;
                        match text {
                            Ok((content, upstream_truncated)) => {
                                let outcome = clipboard::dispatch_clipboard(
                                    content,
                                    config.settings.osc52_clipboard.load(Relaxed),
                                    config.settings.osc52_max_bytes.load(Relaxed),
                                    upstream_truncated,
                                );
                                if let Some(osc52) = outcome.osc52_text {
                                    *clipboard_seq = clipboard_seq.saturating_add(1);
                                    if channels.clipboard.len() >= MAX_RECENT_CLIPBOARD {
                                        channels.clipboard.pop_front();
                                    }
                                    channels.clipboard.push_back((
                                        *clipboard_seq,
                                        osc52,
                                        Instant::now(),
                                    ));
                                }
                                set_notice(&mut notice, outcome.notice);
                            }
                            Err(msg) => set_notice(&mut notice, msg),
                        }
                    }
                    HostCommand::ViewportResized {
                        cols,
                        rows,
                        cell_px,
                    } => {
                        desired_viewports.fallback = Some((cols, rows));
                        desired_viewports.cell_px = cell_px;
                        pending_resize_at = Some(Instant::now() + RESIZE_DEBOUNCE);
                    }
                    HostCommand::PaneViewports { rects, cell_px } => {
                        if desired_viewports.per_block != rects
                            || desired_viewports.cell_px != cell_px
                        {
                            desired_viewports.per_block = rects;
                            desired_viewports.cell_px = cell_px;
                            pending_resize_at = Some(Instant::now() + RESIZE_DEBOUNCE);
                        }
                    }
                    HostCommand::SelectSession(sid) => {
                        *is_passive = false;
                        if !state.attached_sessions.contains(&sid) {
                            match call_with_seq_timed(&mut client, Attach::new(&sid)).await {
                                Ok(reply) => {
                                    state.attached_sessions.insert(sid.clone());
                                    state.apply_view(&sid, reply.value.view, reply.seq);
                                }
                                Err(err) => {
                                    set_notice(&mut notice, format!("Attach failed: {err:#}"));
                                }
                            }
                        }
                        if state.views.contains_key(&sid) {
                            state.active_session_id = Some(sid);
                            state.active_window_id = None;
                            state.active_block_id = None;
                            state.reconcile_selection();
                            last_sent_resize.clear();
                            sync_active_window_resources(
                                config,
                                &mut client,
                                &mut state,
                                &mut bootstrap_tickets,
                                &mut active_streams,
                                &mut stream_errors,
                                &stream_sig_tx,
                            ).await;
                            pending_resize_at = Some(Instant::now());
                        }
                    }
                    HostCommand::SelectWindow(wid) => {
                        if state.select_local_window(wid) {
                            last_sent_resize.clear();
                            sync_active_window_resources(
                                config,
                                &mut client,
                                &mut state,
                                &mut bootstrap_tickets,
                                &mut active_streams,
                                &mut stream_errors,
                                &stream_sig_tx,
                            ).await;
                            pending_resize_at = Some(Instant::now());
                        }
                    }
                    HostCommand::SelectWindowIndex(idx) => {
                        let tabs = state.window_tabs(Instant::now());
                        if let Some(tab) = tabs.get(idx)
                            && state.select_local_window(tab.window_id.clone())
                        {
                            last_sent_resize.clear();
                            sync_active_window_resources(
                                config,
                                &mut client,
                                &mut state,
                                &mut bootstrap_tickets,
                                &mut active_streams,
                                &mut stream_errors,
                                &stream_sig_tx,
                            ).await;
                            pending_resize_at = Some(Instant::now());
                        }
                    }
                    HostCommand::NextWindow => {
                        let tabs = state.window_tabs(Instant::now());
                        if tabs.len() > 1
                            && let Some(pos) = tabs.iter().position(|t| t.active)
                        {
                            let next = &tabs[(pos + 1) % tabs.len()];
                            if state.select_local_window(next.window_id.clone()) {
                                last_sent_resize.clear();
                                sync_active_window_resources(
                                    config,
                                    &mut client,
                                    &mut state,
                                    &mut bootstrap_tickets,
                                    &mut active_streams,
                                    &mut stream_errors,
                                    &stream_sig_tx,
                                ).await;
                                pending_resize_at = Some(Instant::now());
                            }
                        }
                    }
                    HostCommand::PrevWindow => {
                        let tabs = state.window_tabs(Instant::now());
                        if tabs.len() > 1
                            && let Some(pos) = tabs.iter().position(|t| t.active)
                        {
                            let prev = &tabs[(pos + tabs.len() - 1) % tabs.len()];
                            if state.select_local_window(prev.window_id.clone()) {
                                last_sent_resize.clear();
                                sync_active_window_resources(
                                    config,
                                    &mut client,
                                    &mut state,
                                    &mut bootstrap_tickets,
                                    &mut active_streams,
                                    &mut stream_errors,
                                    &stream_sig_tx,
                                ).await;
                                pending_resize_at = Some(Instant::now());
                            }
                        }
                    }
                    HostCommand::LastWindow => {
                        if state.select_last_window() {
                            last_sent_resize.clear();
                            sync_active_window_resources(
                                config,
                                &mut client,
                                &mut state,
                                &mut bootstrap_tickets,
                                &mut active_streams,
                                &mut stream_errors,
                                &stream_sig_tx,
                            ).await;
                            pending_resize_at = Some(Instant::now());
                        }
                    }
                    HostCommand::FocusBlock {
                        block_id,
                        take_ownership,
                    } => {
                        if let Some(sid) = state.active_session_id.clone()
                            && state.has_block_in_active_window(&block_id)
                        {
                            state.active_block_id = Some(block_id.clone());
                            state.mark_visible_blocks_seen();
                            if take_ownership {
                                claim_focus_and_ownership(&mut client, &mut state, &sid, &block_id).await;
                                last_sent_resize.remove(&block_id);
                                pending_resize_at = Some(Instant::now());
                            } else {
                                let _ = call_timed(&mut client, FocusBlock::new(&sid, &block_id)).await;
                            }
                        }
                    }
                    HostCommand::JumpTo {
                        session_id,
                        window_id,
                        block_id,
                    } => {
                        *is_passive = false;
                        if let Err(msg) = jump_to_target(
                            config,
                            &mut client,
                            &mut state,
                            &session_id,
                            &window_id,
                            &block_id,
                            true,
                            &mut bootstrap_tickets,
                            &mut active_streams,
                            &mut stream_errors,
                            &mut last_sent_resize,
                            &stream_sig_tx,
                        )
                        .await
                        {
                            set_notice(&mut notice, msg);
                        }
                        bg_hydrate_at.get_or_insert_with(Instant::now);
                        pending_resize_at = Some(Instant::now());
                    }
                    HostCommand::JumpNextAttention => {
                        *is_passive = false;
                        if let Some(entry) = state.next_attention_target(Instant::now()) {
                            if let Err(msg) = jump_to_target(
                                config,
                                &mut client,
                                &mut state,
                                &entry.session_id,
                                &entry.window_id,
                                &entry.block_id,
                                true,
                                &mut bootstrap_tickets,
                                &mut active_streams,
                                &mut stream_errors,
                                &mut last_sent_resize,
                                &stream_sig_tx,
                            )
                            .await
                            {
                                set_notice(&mut notice, msg);
                            }
                            bg_hydrate_at.get_or_insert_with(Instant::now);
                            pending_resize_at = Some(Instant::now());
                        } else {
                            set_notice(&mut notice, "No other panes need attention");
                        }
                    }
                    HostCommand::Preview(target) => {
                        preview.set_target(target.clone());
                        desired_viewports.preview = target;
                        channels.preview = None;
                    }
                    HostCommand::HydrateAllForGoto => {
                        hydrate_all_requested = true;
                        for s in &state.sessions {
                            if !state.views.contains_key(&s.session_id)
                                && !bg_view_queue.contains(&s.session_id)
                            {
                                bg_view_queue.push_back(s.session_id.clone());
                            }
                        }
                        bg_hydrate_at = Some(Instant::now());
                    }
                    HostCommand::FocusHistoryReverse => {
                        if api_revision < 19 {
                            set_notice(&mut notice, "Focus history requires Rex API >= 19");
                        } else {
                            let mut req = FocusHistoryReverseReq::new();
                            if let Some(cur) = focus_history_cursor {
                                req = req.cursor(cur);
                            }
                            match call_timed(&mut client, req).await {
                                Ok(resp) if resp.reversed => {
                                    focus_history_cursor = resp.cursor;
                                    if let (Some(sid), Some(wid), Some(bid)) =
                                        (resp.session_id, resp.window_id, resp.block_id)
                                    {
                                        // Do NOT call `focus_block` after `focus_history.reverse`
                                        // (server already moved focus; calling focus_block would
                                        // push a duplicate history entry).
                                        if let Err(msg) = jump_to_target(
                                            config,
                                            &mut client,
                                            &mut state,
                                            &sid,
                                            &wid,
                                            &bid,
                                            false,
                                            &mut bootstrap_tickets,
                                            &mut active_streams,
                                            &mut stream_errors,
                                            &mut last_sent_resize,
                                            &stream_sig_tx,
                                        )
                                        .await
                                        {
                                            set_notice(&mut notice, msg);
                                        }
                                        bg_hydrate_at.get_or_insert_with(Instant::now);
                                        pending_resize_at = Some(Instant::now());
                                    }
                                }
                                Ok(_) => {
                                    focus_history_cursor = None;
                                    set_notice(&mut notice, "Beginning of focus history");
                                }
                                Err(err) => {
                                    focus_history_cursor = None;
                                    set_notice(&mut notice, format!("Focus history failed: {err:#}"));
                                }
                            }
                        }
                    }
                    HostCommand::NewWindow => {
                        if let Some(sid) = state.active_session_id.clone() {
                            let inherited_cwd =
                                resolve_active_window_cwd(&mut client, &mut state, &sid).await;
                            let mut layout = Layout::shell();
                            if let Some(ref cwd) = inherited_cwd {
                                layout = layout.cwd(cwd);
                            }
                            let mut req = NewWindow::new(&sid);
                            req.layout = Some(layout);
                            req.focus = Some(true);
                            let res = match call_timed(&mut client, req).await {
                                Err(_) if inherited_cwd.is_some() => {
                                    let mut fallback = NewWindow::new(&sid);
                                    fallback.layout = Some(Layout::shell());
                                    fallback.focus = Some(true);
                                    call_timed(&mut client, fallback).await
                                }
                                other => other,
                            };
                            match res {
                                Ok(resp) => {
                                    if let Ok(view_reply) = call_with_seq_timed(&mut client, SessionView::new(&sid)).await {
                                        state.apply_view(&sid, view_reply.value, view_reply.seq);
                                    }
                                    if let Some(wid) = resp.window_id {
                                        let _ = state.select_local_window(wid);
                                    }
                                    last_sent_resize.clear();
                                    sync_active_window_resources(
                                        config,
                                        &mut client,
                                        &mut state,
                                        &mut bootstrap_tickets,
                                        &mut active_streams,
                                        &mut stream_errors,
                                        &stream_sig_tx,
                                    ).await;
                                    pending_resize_at = Some(Instant::now());
                                }
                                Err(err) => set_notice(&mut notice, format!("New tab failed: {err:#}")),
                            }
                        }
                    }
                    HostCommand::NewWindowInSession { session_id } => {
                        if !state.attached_sessions.contains(&session_id)
                            && let Ok(reply) =
                                call_with_seq_timed(&mut client, Attach::new(&session_id)).await
                        {
                            state.attached_sessions.insert(session_id.clone());
                            state.apply_view(&session_id, reply.value.view, reply.seq);
                        }
                        let inherited_cwd =
                            if state.active_session_id.as_deref() == Some(session_id.as_str()) {
                                resolve_active_window_cwd(&mut client, &mut state, &session_id).await
                            } else {
                                None
                            };
                        let mut layout = Layout::shell();
                        if let Some(ref cwd) = inherited_cwd {
                            layout = layout.cwd(cwd);
                        }
                        let mut req = NewWindow::new(&session_id);
                        req.layout = Some(layout);
                        req.focus = Some(true);
                        let res = match call_timed(&mut client, req).await {
                            Err(_) if inherited_cwd.is_some() => {
                                let mut fallback = NewWindow::new(&session_id);
                                fallback.layout = Some(Layout::shell());
                                fallback.focus = Some(true);
                                call_timed(&mut client, fallback).await
                            }
                            other => other,
                        };
                        match res {
                            Ok(resp) => {
                                if let Ok(view_reply) = call_with_seq_timed(
                                    &mut client,
                                    SessionView::new(&session_id),
                                )
                                .await
                                {
                                    state.apply_view(&session_id, view_reply.value, view_reply.seq);
                                }
                                state.active_session_id = Some(session_id);
                                if let Some(wid) = resp.window_id {
                                    state.select_local_window(wid);
                                } else {
                                    state.reconcile_selection();
                                }
                                last_sent_resize.clear();
                                sync_active_window_resources(
                                    config,
                                    &mut client,
                                    &mut state,
                                    &mut bootstrap_tickets,
                                    &mut active_streams,
                                    &mut stream_errors,
                                    &stream_sig_tx,
                                )
                                .await;
                                pending_resize_at = Some(Instant::now());
                            }
                            Err(err) => set_notice(&mut notice, format!("New tab failed: {err:#}")),
                        }
                    }
                    HostCommand::MoveWindow {
                        window_id,
                        before_window_id,
                    } => {
                        if let Some(sid) = state.active_session_id.clone() {
                            let mut req = MoveWindow::new(&sid, &window_id);
                            if let Some(before) = before_window_id {
                                req = req.before_window_id(before);
                            }
                            match call_timed(&mut client, req).await {
                                Ok(_) => {
                                    if let Ok(view_reply) =
                                        call_with_seq_timed(&mut client, SessionView::new(&sid))
                                            .await
                                    {
                                        state.apply_view(&sid, view_reply.value, view_reply.seq);
                                    }
                                }
                                Err(err) => {
                                    set_notice(&mut notice, format!("Move tab failed: {err:#}"));
                                }
                            }
                        }
                    }
                    HostCommand::TransferWindow {
                        window_id,
                        to_session_id,
                    } => {
                        if let Some(sid) = state.active_session_id.clone()
                            && sid != to_session_id
                        {
                            if !state.attached_sessions.contains(&to_session_id)
                                && let Ok(reply) = call_with_seq_timed(
                                    &mut client,
                                    Attach::new(&to_session_id),
                                )
                                .await
                            {
                                state.attached_sessions.insert(to_session_id.clone());
                                state.apply_view(&to_session_id, reply.value.view, reply.seq);
                            }
                            let req = TransferWindow::new(&sid, &window_id, &to_session_id)
                                .focus(true);
                            match call_timed(&mut client, req).await {
                                Ok(_) => {
                                    if let Ok(v1) =
                                        call_with_seq_timed(&mut client, SessionView::new(&sid))
                                            .await
                                    {
                                        state.apply_view(&sid, v1.value, v1.seq);
                                    }
                                    if let Ok(v2) = call_with_seq_timed(
                                        &mut client,
                                        SessionView::new(&to_session_id),
                                    )
                                    .await
                                    {
                                        state.apply_view(&to_session_id, v2.value, v2.seq);
                                    }
                                    state.active_session_id = Some(to_session_id);
                                    state.select_local_window(window_id);
                                    last_sent_resize.clear();
                                    sync_active_window_resources(
                                        config,
                                        &mut client,
                                        &mut state,
                                        &mut bootstrap_tickets,
                                        &mut active_streams,
                                        &mut stream_errors,
                                        &stream_sig_tx,
                                    )
                                    .await;
                                    pending_resize_at = Some(Instant::now());
                                }
                                Err(err) => {
                                    set_notice(&mut notice, format!("Transfer tab failed: {err:#}"));
                                }
                            }
                        }
                    }
                    HostCommand::DisownBlock { block_id } => {
                        if let Some(sid) = state.active_session_id.clone() {
                            let req = DisownBlock::new(&sid).block_ids([Some(block_id.clone())]);
                            match call_timed(&mut client, req).await {
                                Ok(_) => {
                                    last_sent_resize.remove(&block_id);
                                    set_notice(&mut notice, "Disowned pane");
                                }
                                Err(err) => {
                                    set_notice(&mut notice, format!("Disown failed: {err:#}"));
                                }
                            }
                        }
                    }
                    HostCommand::FloatBlock { block_id } => {
                        if api_revision < 13 {
                            set_notice(&mut notice, "Floating layers require Rex API >= 13");
                        } else if let Some(sid) = state.active_session_id.clone() {
                            let req = FloatBlock::new(
                                &sid,
                                &block_id,
                                Bounds::new(0.12, 0.10, 0.76, 0.78),
                            );
                            match call_timed(&mut client, req).await {
                                Ok(_) => {
                                    if let Ok(reply) = call_with_seq_timed(&mut client, SessionView::new(&sid)).await {
                                        state.apply_view(&sid, reply.value, reply.seq);
                                        state.active_block_id = Some(block_id);
                                        state.reconcile_selection();
                                    }
                                    last_sent_resize.clear();
                                    sync_active_window_resources(
                                        config,
                                        &mut client,
                                        &mut state,
                                        &mut bootstrap_tickets,
                                        &mut active_streams,
                                        &mut stream_errors,
                                        &stream_sig_tx,
                                    )
                                    .await;
                                    pending_resize_at = Some(Instant::now());
                                }
                                Err(err) => {
                                    set_notice(&mut notice, format!("Float failed: {err:#}"));
                                }
                            }
                        }
                    }
                    HostCommand::RaiseLayer { layer_id } => {
                        if api_revision >= 13
                            && let Some(sid) = state.active_session_id.clone()
                        {
                            let req = RaiseLayer::new(&sid, &layer_id);
                            if call_timed(&mut client, req).await.is_ok()
                                && let Ok(reply) = call_with_seq_timed(&mut client, SessionView::new(&sid)).await
                            {
                                state.apply_view(&sid, reply.value, reply.seq);
                            }
                        }
                    }
                    HostCommand::ResizeLayer { layer_id, bounds } => {
                        if api_revision >= 13 {
                            // Coalesce rapid drag-move / drag-resize events per layer at FRAME_BUDGET.
                            let w = bounds[2].clamp(0.15, 1.0);
                            let h = bounds[3].clamp(0.15, 1.0);
                            let x = bounds[0].clamp(0.0, (1.0 - w).max(0.0));
                            let y = bounds[1].clamp(0.0, (1.0 - h).max(0.0));
                            pending_layer_resizes.insert(layer_id, [x, y, w, h]);
                            layer_resize_at.get_or_insert_with(|| Instant::now() + FRAME_BUDGET);
                        }
                    }
                    HostCommand::SetLayerState {
                        layer_id,
                        minimized,
                        focus,
                    } => {
                        if api_revision >= 13
                            && let Some(sid) = state.active_session_id.clone()
                        {
                            let mut req = SetLayerState::new(
                                &sid,
                                &layer_id,
                                if minimized { "minimized" } else { "normal" },
                            );
                            if !minimized && focus {
                                req = req.focus(true);
                            }
                            match call_timed(&mut client, req).await {
                                Ok(_) => {
                                    if let Ok(reply) = call_with_seq_timed(&mut client, SessionView::new(&sid)).await {
                                        state.apply_view(&sid, reply.value, reply.seq);
                                        state.reconcile_selection();
                                    }
                                    last_sent_resize.clear();
                                    sync_active_window_resources(
                                        config,
                                        &mut client,
                                        &mut state,
                                        &mut bootstrap_tickets,
                                        &mut active_streams,
                                        &mut stream_errors,
                                        &stream_sig_tx,
                                    )
                                    .await;
                                    pending_resize_at = Some(Instant::now());
                                }
                                Err(err) => {
                                    set_notice(&mut notice, format!("Layer state failed: {err:#}"));
                                }
                            }
                        }
                    }
                    HostCommand::ReplyPrompt { call_id, answer } => {
                        let mut reply = Reply::new(&call_id);
                        reply.result = Some(answer.to_reply_result());
                        match call_timed(&mut client, reply).await {
                            Ok(_) => {
                                if channels
                                    .active_prompt
                                    .as_ref()
                                    .is_some_and(|p| p.call_id == call_id)
                                {
                                    channels.active_prompt = None;
                                }
                            }
                            Err(err) => {
                                let is_not_found = matches!(
                                    err.downcast_ref::<rexrs::Error>().and_then(rexrs::Error::api),
                                    Some(rexrs::ApiError::NotFound { .. })
                                );
                                if is_not_found {
                                    if channels
                                        .active_prompt
                                        .as_ref()
                                        .is_some_and(|p| p.call_id == call_id)
                                    {
                                        channels.active_prompt = None;
                                    }
                                } else {
                                    let msg = format!("{err:#}");
                                    if let Some(p) = channels.active_prompt.as_mut()
                                        && p.call_id == call_id
                                    {
                                        p.rejection = Some(msg.clone());
                                    }
                                    set_notice(&mut notice, format!("Prompt reply rejected: {msg}"));
                                }
                            }
                        }
                    }
                    HostCommand::CloseWindow { window_id } => {
                        if let Some(sid) = state.active_session_id.clone() {
                            let wid = window_id.or_else(|| state.active_window_id.clone());
                            match close_window_undoable(&mut client, api_revision, &sid, wid.as_deref()).await {
                                Ok(_) => {
                                    if let Ok(view_reply) = call_with_seq_timed(&mut client, SessionView::new(&sid)).await {
                                        state.apply_view(&sid, view_reply.value, view_reply.seq);
                                    }
                                    set_notice(&mut notice, format!("Closed tab · {} to undo", undo_hint()));
                                    sync_active_window_resources(
                                        config,
                                        &mut client,
                                        &mut state,
                                        &mut bootstrap_tickets,
                                        &mut active_streams,
                                        &mut stream_errors,
                                        &stream_sig_tx,
                                    ).await;
                                    pending_resize_at = Some(Instant::now());
                                }
                                Err(err) => set_notice(&mut notice, format!("Close tab failed: {err:#}")),
                            }
                        }
                    }
                    HostCommand::RenameWindow { window_id, label } => {
                        if let Some(sid) = state.active_session_id.clone()
                            && let Some(wid) = window_id.or_else(|| state.active_window_id.clone())
                        {
                            let mut req = SetWindowLabel::new(&sid, &wid);
                            req.label = Some(label);
                            match call_timed(&mut client, req).await {
                                Ok(_) => {
                                    if let Ok(view_reply) = call_with_seq_timed(&mut client, SessionView::new(&sid)).await {
                                        state.apply_view(&sid, view_reply.value, view_reply.seq);
                                    }
                                }
                                Err(err) => set_notice(&mut notice, format!("Rename tab failed: {err:#}")),
                            }
                        }
                    }
                    HostCommand::Split {
                        direction,
                        side,
                        anchor_block_id,
                    } => {
                        if let Some(target) = state.active_target() {
                            let anchor = anchor_block_id.unwrap_or(target.block_id.clone());
                            let inherited_cwd =
                                resolve_block_cwd(&mut client, &mut state, &target.session_id, &anchor)
                                    .await
                                    .or_else(|| state.active_window_cwd(Instant::now()));
                            let mut layout = Layout::shell();
                            if let Some(ref cwd) = inherited_cwd {
                                layout = layout.cwd(cwd);
                            }
                            let mut req = NewSplit::new(&target.session_id, direction, side, layout);
                            req.anchor_id = Some(anchor.clone());
                            req.focus = Some(true);
                            let res = match call_timed(&mut client, req).await {
                                Err(_) if inherited_cwd.is_some() => {
                                    let mut fallback = NewSplit::new(
                                        &target.session_id,
                                        direction,
                                        side,
                                        Layout::shell(),
                                    );
                                    fallback.anchor_id = Some(anchor.clone());
                                    fallback.focus = Some(true);
                                    call_timed(&mut client, fallback).await
                                }
                                other => other,
                            };
                            match res {
                                Ok(resp) => {
                                    if let Ok(view_reply) = call_with_seq_timed(&mut client, SessionView::new(&target.session_id)).await {
                                        state.apply_view(&target.session_id, view_reply.value, view_reply.seq);
                                    }
                                    let new_bid = resp
                                        .block_ids
                                        .into_iter()
                                        .flatten()
                                        .next()
                                        .or_else(|| state.active_window().and_then(|w| w.focused_block_id.clone()));
                                    if let Some(new_bid) = new_bid {
                                        state.active_block_id = Some(new_bid.clone());
                                        claim_focus_and_ownership(&mut client, &mut state, &target.session_id, &new_bid).await;
                                    }
                                    last_sent_resize.clear();
                                    sync_active_window_resources(
                                        config,
                                        &mut client,
                                        &mut state,
                                        &mut bootstrap_tickets,
                                        &mut active_streams,
                                        &mut stream_errors,
                                        &stream_sig_tx,
                                    ).await;
                                    pending_resize_at = Some(Instant::now());
                                }
                                Err(err) => {
                                    learn_block_limit(&mut state, &err, &anchor);
                                    set_notice(&mut notice, format!("Split failed: {err:#}"));
                                }
                            }
                        }
                    }
                    HostCommand::SwapBlocks { block_id, other_block_id } => {
                        if let Some(target) = state.active_target()
                            && block_id != other_block_id
                        {
                            let req = SwapBlocks::new(&target.session_id, &block_id, &other_block_id);
                            match call_timed(&mut client, req).await {
                                Ok(_) => {
                                    if let Ok(view_reply) = call_with_seq_timed(&mut client, SessionView::new(&target.session_id)).await {
                                        state.apply_view(&target.session_id, view_reply.value, view_reply.seq);
                                    }
                                    last_sent_resize.clear();
                                    pending_resize_at = Some(Instant::now());
                                }
                                Err(err) => set_notice(&mut notice, format!("Swap failed: {err:#}")),
                            }
                        }
                    }
                    HostCommand::MoveBlock { block_id, anchor_block_id, direction, side } => {
                        if let Some(sid) = state.active_session_id.clone() {
                            let mut req = MoveBlock::new(&sid, &block_id, &anchor_block_id).direction(direction);
                            req.side = Some(side);
                            match call_timed(&mut client, req).await {
                                Ok(_) => {
                                    if let Ok(view_reply) = call_with_seq_timed(&mut client, SessionView::new(&sid)).await {
                                        state.apply_view(&sid, view_reply.value, view_reply.seq);
                                    }
                                    last_sent_resize.clear();
                                    sync_active_window_resources(
                                        config,
                                        &mut client,
                                        &mut state,
                                        &mut bootstrap_tickets,
                                        &mut active_streams,
                                        &mut stream_errors,
                                        &stream_sig_tx,
                                    ).await;
                                    pending_resize_at = Some(Instant::now());
                                }
                                Err(err) => {
                                    // Moving within one window adds no block: not a limit.
                                    if state.window_id_of(&block_id) != state.window_id_of(&anchor_block_id) {
                                        learn_block_limit(&mut state, &err, &anchor_block_id);
                                    }
                                    set_notice(&mut notice, format!("Move failed: {err:#}"));
                                }
                            }
                        }
                    }
                    HostCommand::ToggleZoom { block_id } => {
                        if let Some(target) = state.active_target() {
                            let bid = block_id.unwrap_or(target.block_id);
                            let mut req = ZoomBlock::new(&target.session_id);
                            req.block_id = Some(bid.clone());
                            match call_timed(&mut client, req).await {
                                Ok(_) => {
                                    state.active_block_id = Some(bid.clone());
                                    if let Ok(view_reply) = call_with_seq_timed(&mut client, SessionView::new(&target.session_id)).await {
                                        state.apply_view(&target.session_id, view_reply.value, view_reply.seq);
                                    }
                                    last_sent_resize.clear();
                                    sync_active_window_resources(
                                        config,
                                        &mut client,
                                        &mut state,
                                        &mut bootstrap_tickets,
                                        &mut active_streams,
                                        &mut stream_errors,
                                        &stream_sig_tx,
                                    ).await;
                                    pending_resize_at = Some(Instant::now());
                                }
                                Err(err) => set_notice(&mut notice, format!("Zoom failed: {err:#}")),
                            }
                        }
                    }
                    HostCommand::CloseBlock { block_id } => {
                        if let Some(target) = state.active_target() {
                            let bid = block_id.unwrap_or(target.block_id);
                            match close_block_undoable(&mut client, api_revision, &target.session_id, &bid).await {
                                Ok(_) => {
                                    if let Ok(view_reply) = call_with_seq_timed(&mut client, SessionView::new(&target.session_id)).await {
                                        state.apply_view(&target.session_id, view_reply.value, view_reply.seq);
                                    }
                                    set_notice(&mut notice, format!("Closed pane · {} to undo", undo_hint()));
                                    last_sent_resize.clear();
                                    sync_active_window_resources(
                                        config,
                                        &mut client,
                                        &mut state,
                                        &mut bootstrap_tickets,
                                        &mut active_streams,
                                        &mut stream_errors,
                                        &stream_sig_tx,
                                    ).await;
                                    pending_resize_at = Some(Instant::now());
                                }
                                Err(err) => set_notice(&mut notice, format!("Close pane failed: {err:#}")),
                            }
                        }
                    }
                    HostCommand::UndoClose => {
                        match call_timed(&mut client, UndoClose::new()).await {
                            Ok(resp) => {
                                let target_sid = resp
                                    .session_id
                                    .or_else(|| state.active_session_id.clone());
                                if let Ok(list) = call_timed(&mut client, SessionList::new()).await {
                                    state.sessions = list.sessions;
                                }
                                if let Some(sid) = target_sid {
                                    if !state.attached_sessions.contains(&sid) {
                                        if let Ok(reply) = call_with_seq_timed(&mut client, Attach::new(&sid)).await {
                                            state.attached_sessions.insert(sid.clone());
                                            state.apply_view(&sid, reply.value.view, reply.seq);
                                        }
                                    } else if let Ok(reply) = call_with_seq_timed(&mut client, SessionView::new(&sid)).await {
                                        state.apply_view(&sid, reply.value, reply.seq);
                                    }
                                    state.active_session_id = Some(sid);
                                    if let Some(wid) = resp.window_id {
                                        let _ = state.select_local_window(wid);
                                    }
                                    if let Some(bid) = resp.block_id {
                                        state.active_block_id = Some(bid);
                                    }
                                    state.reconcile_selection();
                                }
                                set_notice(&mut notice, "Restored closed item");
                                last_sent_resize.clear();
                                sync_active_window_resources(
                                    config,
                                    &mut client,
                                    &mut state,
                                    &mut bootstrap_tickets,
                                    &mut active_streams,
                                    &mut stream_errors,
                                    &stream_sig_tx,
                                ).await;
                                pending_resize_at = Some(Instant::now());
                            }
                            Err(err) => set_notice(&mut notice, format!("Undo unavailable: {err:#}")),
                        }
                    }
                    HostCommand::CreateSession { label } => {
                        let mut req = Create::new();
                        if let Some(l) = label.filter(|s| !s.trim().is_empty()) {
                            req.label = Some(l);
                        }
                        req.initial_windows = vec![CreateInitialWindow::new().layout(Layout::shell())];
                        match call_timed(&mut client, req).await {
                            Ok(created) => {
                                let sid = created.session_id;
                                if let Ok(list) = call_timed(&mut client, SessionList::new()).await {
                                    state.sessions = list.sessions;
                                }
                                if let Ok(reply) = call_with_seq_timed(&mut client, Attach::new(&sid)).await {
                                    state.attached_sessions.insert(sid.clone());
                                    state.apply_view(&sid, reply.value.view, reply.seq);
                                    state.active_session_id = Some(sid);
                                    state.active_window_id = None;
                                    state.active_block_id = None;
                                    state.reconcile_selection();
                                }
                                last_sent_resize.clear();
                                sync_active_window_resources(
                                    config,
                                    &mut client,
                                    &mut state,
                                    &mut bootstrap_tickets,
                                    &mut active_streams,
                                    &mut stream_errors,
                                    &stream_sig_tx,
                                ).await;
                                pending_resize_at = Some(Instant::now());
                            }
                            Err(err) => set_notice(&mut notice, format!("New session failed: {err:#}")),
                        }
                    }
                    HostCommand::MoveSession { session_id, before_session_id } => {
                        // `session.move` requires the mover to be attached (`conflict` otherwise).
                        if !state.attached_sessions.contains(&session_id)
                            && let Ok(reply) = call_with_seq_timed(&mut client, Attach::new(&session_id)).await
                        {
                            state.attached_sessions.insert(session_id.clone());
                            state.apply_view(&session_id, reply.value.view, reply.seq);
                        }
                        let mut req = SessionMove::new(&session_id);
                        req.before_session_id = before_session_id;
                        match call_timed(&mut client, req).await {
                            Ok(_) => {
                                if let Ok(list) = call_timed(&mut client, SessionList::new()).await {
                                    state.sessions = list.sessions;
                                }
                            }
                            Err(err) => set_notice(&mut notice, format!("Move session failed: {err:#}")),
                        }
                    }
                    HostCommand::RenameSession { session_id, label } => {
                        let mut req = SetLabel::new(&session_id);
                        req.label = Some(label);
                        match call_timed(&mut client, req).await {
                            Ok(_) => {
                                if let Ok(list) = call_timed(&mut client, SessionList::new()).await {
                                    state.sessions = list.sessions;
                                }
                                if state.attached_sessions.contains(&session_id)
                                    && let Ok(reply) = call_with_seq_timed(&mut client, SessionView::new(&session_id)).await
                                {
                                    state.apply_view(&session_id, reply.value, reply.seq);
                                }
                            }
                            Err(err) => set_notice(&mut notice, format!("Rename session failed: {err:#}")),
                        }
                    }
                    HostCommand::DestroySession { session_id } => {
                        match destroy_session_undoable(&mut client, api_revision, &session_id).await {
                            Ok(_) => {
                                state.remove_session(&session_id);
                                if state.active_session_id.is_none()
                                    && let Some(fallback_id) = state.sessions.first().map(|s| s.session_id.clone())
                                    && let Ok(reply) = call_with_seq_timed(&mut client, Attach::new(&fallback_id)).await
                                {
                                    state.attached_sessions.insert(fallback_id.clone());
                                    state.apply_view(&fallback_id, reply.value.view, reply.seq);
                                    state.active_session_id = Some(fallback_id);
                                    state.reconcile_selection();
                                }
                                set_notice(&mut notice, format!("Destroyed session · {} to undo", undo_hint()));
                                last_sent_resize.clear();
                                sync_active_window_resources(
                                    config,
                                    &mut client,
                                    &mut state,
                                    &mut bootstrap_tickets,
                                    &mut active_streams,
                                    &mut stream_errors,
                                    &stream_sig_tx,
                                ).await;
                                pending_resize_at = Some(Instant::now());
                            }
                            Err(err) => set_notice(&mut notice, format!("Destroy session failed: {err:#}")),
                        }
                    }
                    HostCommand::ResizePane {
                        direction,
                        before_block_id,
                        after_block_id,
                        ratio,
                    } => {
                        let key = BorderKey {
                            direction: format!("{direction:?}"),
                            before_block_id: before_block_id.clone(),
                            after_block_id: after_block_id.clone(),
                        };
                        pending_border_resizes.insert(
                            key,
                            PendingBorderResize {
                                direction,
                                before_block_id,
                                after_block_id,
                                ratio: ratio.clamp(0.05, 0.95),
                            },
                        );
                        border_resize_at.get_or_insert_with(|| Instant::now() + FRAME_BUDGET);
                    }
                    // Every turn of the loop reads them, and publishes a snapshot below.
                    HostCommand::SettingsChanged => {}
                    HostCommand::Retry => {
                        // Only restart streams that failed; keep healthy panes uninterrupted.
                        let errored_ids: Vec<String> = stream_errors.keys().cloned().collect();
                        for bid in errored_ids {
                            stream_errors.remove(&bid);
                            if let Some(old) = active_streams.remove(&bid) {
                                old.stop();
                            }
                        }
                        sync_active_window_resources(
                            config,
                            &mut client,
                            &mut state,
                            &mut bootstrap_tickets,
                            &mut active_streams,
                            &mut stream_errors,
                            &stream_sig_tx,
                        ).await;
                    }
                }

                state.mark_visible_blocks_seen();
                if !state.unhydrated_full_blocks(false).is_empty() {
                    bg_hydrate_at.get_or_insert_with(Instant::now);
                }
                publish_snapshot(
                    snapshot_tx,
                    &config.endpoint,
                    if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                    &state,
                    &active_streams,
                    &stream_errors,
                    input_queue.is_stalled(),
                    &shadowed_bindings,
                    &channels,
                    current_notice(&mut notice, Instant::now()),
                    frame_seq,
                );
            }

            sig = stream_sig_rx.recv() => {
                if let Some(sig) = sig {
                    match sig {
                        StreamSignal::BytesReady { block_id } => {
                            if active_streams.contains_key(&block_id) {
                                stream_errors.remove(&block_id);
                                next_frame_at.get_or_insert_with(|| Instant::now() + FRAME_BUDGET);
                            }
                        }
                        StreamSignal::Error { block_id, message } => {
                            if active_streams.contains_key(&block_id) {
                                stream_errors.insert(block_id, message);
                                publish_snapshot(
                                    snapshot_tx,
                                    &config.endpoint,
                                    if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                                    &state,
                                    &active_streams,
                                    &stream_errors,
                                    input_queue.is_stalled(),
                                    &shadowed_bindings,
                                    &channels,
                                    current_notice(&mut notice, Instant::now()),
                                    frame_seq,
                                );
                            }
                        }
                        StreamSignal::NeedFreshTicket { session_id, block_id } => {
                            if let Some(task) = active_streams.get(&block_id)
                                && task.session_id == session_id
                            {
                                let mut req = DataConnect::new(&session_id, &block_id, "terminal");
                                req.subprotocol = Some(TERMINAL_DATA_PROTOCOL.to_owned());
                                match call_timed(&mut client, req).await {
                                    Ok(reply) => {
                                        let _ = task.ticket_tx.send(Ok(reply.ticket));
                                    }
                                    Err(err) => {
                                        let msg = format!("data.connect failed: {err:#}");
                                        let _ = task.ticket_tx.send(Err(msg.clone()));
                                        stream_errors.insert(block_id, msg);
                                        publish_snapshot(
                                            snapshot_tx,
                                            &config.endpoint,
                                            if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                                            &state,
                                            &active_streams,
                                            &stream_errors,
                                            input_queue.is_stalled(),
                                            &shadowed_bindings,
                                            &channels,
                                            current_notice(&mut notice, Instant::now()),
                                            frame_seq,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }

            _ = motion_sleep => {
                motion_flush_at = None;
                if let Some(sid) = state.active_session_id.clone() {
                    for (bid, payload) in pending_mouse_motion.drain() {
                        if state.has_block_in_active_window(&bid) {
                            let wire = json!({
                                "session_id": sid,
                                "block_id": bid,
                                "event": { "type": "mouse", "payload": payload }
                            });
                            let _ = client.transport().detach("block.event", wire).await;
                        }
                    }
                } else {
                    pending_mouse_motion.clear();
                }
            }

            _ = border_sleep => {
                border_resize_at = None;
                if let Some(sid) = state.active_session_id.clone() {
                    let pending = std::mem::take(&mut pending_border_resizes);
                    let mut changed = false;
                    for (_, r) in pending {
                        let req = ResizePane::new(
                            &sid,
                            r.direction,
                            &r.before_block_id,
                            &r.after_block_id,
                            r.ratio,
                        );
                        if call_timed(&mut client, req).await.is_ok() {
                            changed = true;
                        }
                    }
                    if changed
                        && let Ok(view_reply) = call_with_seq_timed(&mut client, SessionView::new(&sid)).await
                    {
                        state.apply_view(&sid, view_reply.value, view_reply.seq);
                        pending_resize_at = Some(Instant::now() + RESIZE_DEBOUNCE);
                        publish_snapshot(
                            snapshot_tx,
                            &config.endpoint,
                            if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                            &state,
                            &active_streams,
                            &stream_errors,
                            input_queue.is_stalled(),
                            &shadowed_bindings,
                            &channels,
                            current_notice(&mut notice, Instant::now()),
                            frame_seq,
                        );
                    }
                }
            }

            _ = layer_sleep => {
                layer_resize_at = None;
                if let Some(sid) = state.active_session_id.clone() {
                    let pending = std::mem::take(&mut pending_layer_resizes);
                    let mut changed = false;
                    for (lid, [x, y, w, h]) in pending {
                        let req = ResizeLayer::new(&sid, &lid, Bounds::new(x, y, w, h));
                        if call_timed(&mut client, req).await.is_ok() {
                            changed = true;
                        }
                    }
                    if changed
                        && let Ok(view_reply) = call_with_seq_timed(&mut client, SessionView::new(&sid)).await
                    {
                        state.apply_view(&sid, view_reply.value, view_reply.seq);
                        pending_resize_at = Some(Instant::now() + RESIZE_DEBOUNCE);
                        publish_snapshot(
                            snapshot_tx,
                            &config.endpoint,
                            if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                            &state,
                            &active_streams,
                            &stream_errors,
                            input_queue.is_stalled(),
                            &shadowed_bindings,
                            &channels,
                            current_notice(&mut notice, Instant::now()),
                            frame_seq,
                        );
                    }
                }
            }

            _ = resize_sleep => {
                pending_resize_at = None;
                if let Some(sid) = state.active_session_id.clone() {
                    let panes = state.active_window_panes(&stream_errors, Instant::now());
                    for (bid, pane) in panes {
                        if !pane.is_terminal || !pane.owned_by_self {
                            continue;
                        }
                        let Some((cols, rows)) = desired_viewports.size_for(&bid) else {
                            continue;
                        };
                        if last_sent_resize.get(&bid) == Some(&(cols, rows)) {
                            continue;
                        }
                        let mut req = TerminalResize::new(u64::from(cols), u64::from(rows));
                        let server_px = active_streams.get(&bid).and_then(|s| {
                            s.shared
                                .borrow()
                                .stream
                                .as_ref()
                                .and_then(|ts| ts.last_resize_px)
                        });
                        let px = server_px.or_else(|| {
                            desired_viewports.cell_px.and_then(|(w, h)| {
                                (w > 0 && h > 0).then_some((u32::from(w), u32::from(h)))
                            })
                        });
                        if let Some((cw, ch)) = px
                            && (1..=65535).contains(&cw)
                            && (1..=65535).contains(&ch)
                        {
                            req.cell_width_px = Some(u64::from(cw));
                            req.cell_height_px = Some(u64::from(ch));
                        }
                        if call_timed(&mut client, req.on(&sid, &bid)).await.is_ok() {
                            last_sent_resize.insert(bid, (cols, rows));
                        }
                    }
                }
            }

            _ = stall_sleep => {
                if input_queue.poll_completions(Instant::now()) {
                    publish_snapshot(
                        snapshot_tx,
                        &config.endpoint,
                        if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                        &state,
                        &active_streams,
                        &stream_errors,
                        input_queue.is_stalled(),
                        &shadowed_bindings,
                        &channels,
                        current_notice(&mut notice, Instant::now()),
                        frame_seq,
                    );
                }
            }

            _ = notice_sleep => {
                notice = None;
                publish_snapshot(
                    snapshot_tx,
                    &config.endpoint,
                    if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                    &state,
                    &active_streams,
                    &stream_errors,
                    input_queue.is_stalled(),
                    &shadowed_bindings,
                    &channels,
                    None,
                    frame_seq,
                );
            }

            _ = prompt_sleep => {
                channels.active_prompt = None;
                set_notice(&mut notice, "Server prompt timed out");
                publish_snapshot(
                    snapshot_tx,
                    &config.endpoint,
                    if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                    &state,
                    &active_streams,
                    &stream_errors,
                    input_queue.is_stalled(),
                    &shadowed_bindings,
                    &channels,
                    current_notice(&mut notice, Instant::now()),
                    frame_seq,
                );
            }

            event = preview.next() => {
                if let Some(loaded) = preview.advance(event, &mut client, api_revision).await
                    && channels.preview.as_deref() != Some(&loaded)
                {
                    channels.preview = Some(Arc::new(loaded));
                    publish_snapshot(
                        snapshot_tx,
                        &config.endpoint,
                        if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                        &state,
                        &active_streams,
                        &stream_errors,
                        input_queue.is_stalled(),
                        &shadowed_bindings,
                        &channels,
                        current_notice(&mut notice, Instant::now()),
                        frame_seq,
                    );
                }
            }

            _ = bg_hydrate_sleep => {
                bg_hydrate_at = None;
                let mut progressed = false;

                // Priority 1: full hydration of active session blocks (1 block per tick so input stays crisp).
                if let Some((sid, bid)) = state.unhydrated_full_blocks(false).into_iter().next() {
                    if hydrate_one_block(&mut client, &mut state, &sid, &bid, None, false).await {
                        state.status_hydrated_blocks.insert(bid.clone());
                        state.full_hydrated_blocks.insert(bid);
                    }
                    progressed = true;
                } else if let Some(sid) = bg_view_queue.pop_front() {
                    // Priority 2: read background session view via `SessionView` WITHOUT attaching.
                    if !state.views.contains_key(&sid)
                        && let Ok(reply) = call_with_seq_timed(&mut client, SessionView::new(&sid)).await
                    {
                        state.apply_view(&sid, reply.value, reply.seq);
                    }
                    progressed = true;
                } else if let Some((sid, bid)) = state.unhydrated_background_status_blocks().into_iter().next() {
                    // Priority 3: lightweight `program_status`-only hydration for background sessions.
                    if hydrate_one_block(&mut client, &mut state, &sid, &bid, None, true).await {
                        state.status_hydrated_blocks.insert(bid);
                    }
                    progressed = true;
                } else if hydrate_all_requested
                    && let Some((sid, bid)) = state.unhydrated_full_blocks(true).into_iter().next()
                {
                    // Priority 4: full background hydration requested by the palette.
                    if hydrate_one_block(&mut client, &mut state, &sid, &bid, None, false).await {
                        state.status_hydrated_blocks.insert(bid.clone());
                        state.full_hydrated_blocks.insert(bid);
                    }
                    progressed = true;
                }

                if progressed {
                    let more_work = !bg_view_queue.is_empty()
                        || !state.unhydrated_full_blocks(hydrate_all_requested).is_empty()
                        || !state.unhydrated_background_status_blocks().is_empty();
                    if more_work {
                        bg_hydrate_at = Some(Instant::now() + Duration::from_millis(5));
                    }
                    publish_snapshot(
                        snapshot_tx,
                        &config.endpoint,
                        if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                        &state,
                        &active_streams,
                        &stream_errors,
                        input_queue.is_stalled(),
                        &shadowed_bindings,
                        &channels,
                        current_notice(&mut notice, Instant::now()),
                        frame_seq,
                    );
                }
            }

            _ = frame_sleep => {
                next_frame_at = None;
                let stall_changed = input_queue.poll_completions(Instant::now());
                let now = Instant::now();
                let mut frame_updated = false;
                let mut any_held = false;

                for task in active_streams.values() {
                    let mut shared = task.shared.borrow_mut();
                    if !shared.dirty {
                        continue;
                    }
                    let held = shared
                        .stream
                        .as_mut()
                        .and_then(|s| s.render_held(now).ok())
                        .unwrap_or(false);
                    if held {
                        any_held = true;
                        continue;
                    }
                    let extracted = {
                        let StreamShared {
                            stream, extractor, ..
                        } = &mut *shared;
                        stream
                            .as_ref()
                            .and_then(|s| extractor.extract(s).ok().flatten())
                    };
                    if let Some(frame) = extracted {
                        shared.last_published_frame = Some(Arc::new(frame));
                        shared.dirty = false;
                        frame_updated = true;
                    }
                }
                if any_held {
                    next_frame_at = Some(Instant::now() + FRAME_BUDGET);
                }
                if frame_updated || stall_changed {
                    publish_snapshot(
                        snapshot_tx,
                        &config.endpoint,
                        if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                        &state,
                        &active_streams,
                        &stream_errors,
                        input_queue.is_stalled(),
                        &shadowed_bindings,
                        &channels,
                        current_notice(&mut notice, now),
                        frame_seq,
                    );
                }
            }
        }
    }
}

async fn close_block_undoable(
    client: &mut ControlClient,
    api_revision: u32,
    session_id: &str,
    block_id: &str,
) -> anyhow::Result<()> {
    if api_revision >= 33 {
        let mut req = BlockClose::new(session_id);
        req.block_id = Some(block_id.to_owned());
        req.undoable_for_secs = Some(UNDO_HOLD_SECS);
        call_timed(client, req).await?;
    } else {
        tokio::time::timeout(
            RPC_TIMEOUT,
            client.call_raw(
                "block.close",
                json!({ "session_id": session_id, "block_id": block_id, "undoable": true }),
            ),
        )
        .await
        .context("Rex RPC timed out")??;
    }
    Ok(())
}

async fn close_window_undoable(
    client: &mut ControlClient,
    api_revision: u32,
    session_id: &str,
    window_id: Option<&str>,
) -> anyhow::Result<()> {
    if api_revision >= 33 {
        let mut req = CloseWindow::new(session_id);
        req.window_id = window_id.map(str::to_owned);
        req.undoable_for_secs = Some(UNDO_HOLD_SECS);
        call_timed(client, req).await?;
    } else {
        let mut payload = json!({ "session_id": session_id, "undoable": true });
        if let Some(wid) = window_id {
            payload["window_id"] = json!(wid);
        }
        tokio::time::timeout(
            RPC_TIMEOUT,
            client.call_raw("session.close_window", payload),
        )
        .await
        .context("Rex RPC timed out")??;
    }
    Ok(())
}

async fn destroy_session_undoable(
    client: &mut ControlClient,
    api_revision: u32,
    session_id: &str,
) -> anyhow::Result<()> {
    if api_revision >= 33 {
        let mut req = Destroy::new(session_id);
        req.undoable_for_secs = Some(UNDO_HOLD_SECS);
        call_timed(client, req).await?;
    } else {
        tokio::time::timeout(
            RPC_TIMEOUT,
            client.call_raw(
                "session.destroy",
                json!({ "session_id": session_id, "undoable": true }),
            ),
        )
        .await
        .context("Rex RPC timed out")??;
    }
    Ok(())
}

fn set_notice(slot: &mut Option<(String, Instant)>, msg: impl Into<String>) {
    *slot = Some((msg.into(), Instant::now() + NOTICE_TTL));
}

fn current_notice(slot: &mut Option<(String, Instant)>, now: Instant) -> Option<String> {
    if let Some((msg, exp)) = slot.as_ref() {
        if now < *exp {
            return Some(msg.clone());
        }
        *slot = None;
    }
    None
}

fn stop_all_streams(streams: &mut HashMap<String, ActiveStreamTask>) {
    for (_, task) in streams.drain() {
        task.stop();
    }
}

/// Bring every terminal pane that was told something else up to date with `wanted`. Rex applies it
/// at once, or once this client controls the pane. Doesn't wait for replies.
async fn tell_pane_colors(
    client: &mut ControlClient,
    state: &HostState,
    wanted: Option<&PaneColors>,
    told: &mut HashMap<String, PaneColors>,
) {
    let open = state.terminal_blocks().count();
    if told.len() > open {
        let ids: HashSet<&str> = state.terminal_blocks().map(|(_, b)| b).collect();
        told.retain(|id, _| ids.contains(id.as_str()));
    }
    for (session_id, block_id) in state.terminal_blocks() {
        if told.get(block_id) == wanted {
            continue;
        }
        // Without arguments it goes back to Rex's own colours.
        let mut req = SetTheme::new();
        match wanted {
            Some(colors) => {
                req.background = Some(colors.background.clone());
                req.foreground = Some(colors.foreground.clone());
                req.scheme = Some(colors.scheme.to_owned());
                told.insert(block_id.to_owned(), colors.clone());
            }
            None => {
                told.remove(block_id);
            }
        }
        let req = req.on(session_id, block_id);
        // A send only fails when the connection does, which the caller notices itself.
        let _ = client.transport().detach(SetTheme::NAME, req).await;
    }
}

async fn sync_active_window_resources(
    config: &HostConfig,
    client: &mut ControlClient,
    state: &mut HostState,
    bootstrap_tickets: &mut HashMap<String, String>,
    active_streams: &mut HashMap<String, ActiveStreamTask>,
    stream_errors: &mut HashMap<String, String>,
    stream_sig_tx: &mpsc::UnboundedSender<StreamSignal>,
) {
    request_ownership_and_sizes(client, state).await;
    describe_missing_non_terminals(client, state).await;
    ensure_active_streams(
        config,
        client,
        state,
        bootstrap_tickets,
        active_streams,
        stream_errors,
        stream_sig_tx,
    )
    .await;
}

async fn describe_missing_non_terminals(client: &mut ControlClient, state: &mut HostState) {
    let Some(sid) = state.active_session_id.clone() else {
        return;
    };
    let non_terms = state.visible_non_terminal_block_ids();
    for bid in non_terms {
        if state.block_descriptions.contains_key(&bid) {
            continue;
        }
        let req = DescribeBlock::new(&sid, &bid);
        if let Ok(resp) = call_timed(client, req).await {
            let mut parts = Vec::new();
            if let Some(flavor) = resp.block.flavor.filter(|s| !s.is_empty()) {
                parts.push(flavor);
            }
            if let Some(api) = resp.api.as_ref()
                && !api.methods.is_empty()
            {
                parts.push(format!("{} methods", api.methods.len()));
            }
            state.block_descriptions.insert(bid, parts.join(" · "));
        }
    }
}

async fn request_ownership_and_sizes(client: &mut ControlClient, state: &mut HostState) {
    let Some(sid) = state.active_session_id.clone() else {
        return;
    };
    let block_ids = state.visible_terminal_block_ids();
    if block_ids.is_empty() {
        return;
    }
    let mut own_req = OwnBlock::new(&sid);
    own_req.block_ids = block_ids.iter().cloned().map(Some).collect();
    own_req.mode = Some("request".to_owned());
    if let Ok(reply) = call_timed(client, own_req).await {
        for b in reply.blocks {
            if let Some(bid) = b.block_id {
                state.update_block_owner(&sid, &bid, b.owner);
            }
        }
    }
    for bid in block_ids {
        if let Ok(sz) = call_timed(client, TerminalSize::new().on(&sid, &bid)).await {
            state.update_block_owner(&sid, &bid, sz.owner);
        }
    }
}

async fn claim_focus_and_ownership(
    client: &mut ControlClient,
    state: &mut HostState,
    session_id: &str,
    block_id: &str,
) {
    state.pending_self_focus = Some(block_id.to_owned());
    let mut own = OwnBlock::new(session_id);
    own.block_ids = vec![Some(block_id.to_owned())];
    own.mode = Some("take".to_owned());
    if let Ok(reply) = call_timed(client, own).await {
        for b in reply.blocks {
            if let Some(bid) = b.block_id {
                state.update_block_owner(session_id, &bid, b.owner);
            }
        }
    }
    let _ = call_timed(client, FocusBlock::new(session_id, block_id)).await;
}

#[allow(clippy::too_many_arguments)]
async fn jump_to_target(
    config: &HostConfig,
    client: &mut ControlClient,
    state: &mut HostState,
    session_id: &str,
    window_id: &str,
    block_id: &str,
    claim_focus: bool,
    bootstrap_tickets: &mut HashMap<String, String>,
    active_streams: &mut HashMap<String, ActiveStreamTask>,
    stream_errors: &mut HashMap<String, String>,
    last_sent_resize: &mut HashMap<String, (u16, u16)>,
    stream_sig_tx: &mpsc::UnboundedSender<StreamSignal>,
) -> Result<(), String> {
    if !state.attached_sessions.contains(session_id) {
        match call_with_seq_timed(client, Attach::new(session_id)).await {
            Ok(reply) => {
                state.attached_sessions.insert(session_id.to_owned());
                state.apply_view(session_id, reply.value.view, reply.seq);
            }
            Err(_) => {
                return Err("Target session no longer exists".to_owned());
            }
        }
    }
    if !state.views.contains_key(session_id) {
        return Err("Target session no longer exists".to_owned());
    }

    // Locate the block across the session's windows (handles blocks moved between windows).
    let resolved_wid = state
        .find_window_for_block(session_id, block_id)
        .unwrap_or_else(|| window_id.to_owned());

    let session_changed = state.active_session_id.as_deref() != Some(session_id);
    if session_changed {
        state.active_session_id = Some(session_id.to_owned());
        state.active_window_id = None;
        state.active_block_id = None;
    }
    if !state.select_local_window(resolved_wid) {
        state.reconcile_selection();
        return Err("Target tab no longer exists".to_owned());
    }

    // If the target block lives in a minimized floating layer, restore & focus that layer first.
    if let Some(layer_id) = state.minimized_layer_for_block(session_id, block_id) {
        let req = SetLayerState::new(session_id, &layer_id, "normal").focus(true);
        if call_timed(client, req).await.is_ok()
            && let Ok(reply) = call_with_seq_timed(client, SessionView::new(session_id)).await
        {
            state.apply_view(session_id, reply.value, reply.seq);
        }
    }

    // If the target window is zoomed on a different block, unzoom so the jumped-to pane is visible.
    if let Some(zoomed) = state
        .active_floating_zoomed_block_id()
        .or_else(|| state.active_zoomed_block_id())
        && zoomed != block_id
    {
        let mut unzoom = ZoomBlock::new(session_id);
        unzoom.block_id = Some(zoomed);
        unzoom.zoom = Some(false);
        if call_timed(client, unzoom).await.is_ok()
            && let Ok(reply) = call_with_seq_timed(client, SessionView::new(session_id)).await
        {
            state.apply_view(session_id, reply.value, reply.seq);
        }
    }

    if !state.has_block_in_active_window(block_id) {
        state.reconcile_selection();
        return Err("Target pane no longer exists".to_owned());
    }

    state.active_block_id = Some(block_id.to_owned());
    if claim_focus {
        claim_focus_and_ownership(client, state, session_id, block_id).await;
    }
    state.mark_visible_blocks_seen();
    last_sent_resize.clear();
    sync_active_window_resources(
        config,
        client,
        state,
        bootstrap_tickets,
        active_streams,
        stream_errors,
        stream_sig_tx,
    )
    .await;
    Ok(())
}

/// Hydrate one block's activity. Returns `true` if all requested RPCs succeeded (so failed RPCs
/// are NOT marked hydrated and will be retried).
async fn hydrate_one_block(
    client: &mut ControlClient,
    state: &mut HostState,
    session_id: &str,
    block_id: &str,
    only_event: Option<&str>,
    status_only: bool,
) -> bool {
    let now = Instant::now();
    let want_status = status_only
        || only_event.is_none()
        || matches!(
            only_event,
            Some("program_status_changed" | "program_status_removed")
        );
    let want_process =
        !status_only && (only_event.is_none() || only_event == Some("process_changed"));
    let want_title = !status_only && (only_event.is_none() || only_event == Some("title_changed"));
    let want_pwd = !status_only && only_event.is_none();

    let mut all_ok = true;

    if want_status {
        match call_with_seq_timed(
            client,
            TerminalProgramStatus::new().on(session_id, block_id),
        )
        .await
        {
            Ok(reply) => {
                if state
                    .seq_floors
                    .accept_block_read(block_id, "status", reply.seq)
                {
                    let mut parsed = Vec::with_capacity(reply.value.records.len());
                    for rec in reply.value.records {
                        let id = rec.id.clone().unwrap_or_default();
                        if let Ok(val) = serde_json::to_value(&rec) {
                            parsed.push((id, StatusRecord::parse(&val, false, now)));
                        }
                    }
                    state.activity.hydrate_status(block_id, &parsed);
                }
            }
            Err(_) => all_ok = false,
        }
    }

    if want_process {
        match call_with_seq_timed(client, TerminalProcess::new().on(session_id, block_id)).await {
            Ok(reply) => {
                if state
                    .seq_floors
                    .accept_block_read(block_id, "process", reply.seq)
                    && let Ok(val) = serde_json::to_value(&reply.value)
                {
                    state
                        .activity
                        .hydrate_process(block_id, parse_process_body(&val));
                }
            }
            Err(_) => all_ok = false,
        }
    }

    if want_title {
        match call_with_seq_timed(client, TerminalTitle::new().on(session_id, block_id)).await {
            Ok(reply) => {
                if state
                    .seq_floors
                    .accept_block_read(block_id, "title", reply.seq)
                {
                    state
                        .activity
                        .hydrate_title(block_id, reply.value.title.trim().to_owned());
                }
            }
            Err(_) => all_ok = false,
        }
    }

    if want_pwd {
        match call_with_seq_timed(client, TerminalPwd::new().on(session_id, block_id)).await {
            Ok(reply) => {
                if state
                    .seq_floors
                    .accept_block_read(block_id, "pwd", reply.seq)
                {
                    state.activity.hydrate_pwd(block_id, reply.value.pwd);
                }
            }
            Err(_) => all_ok = false,
        }
    }

    all_ok
}

/// Query the live working directory of a specific terminal block from Rex.
async fn resolve_block_cwd(
    client: &mut ControlClient,
    state: &mut HostState,
    session_id: &str,
    block_id: &str,
) -> Option<String> {
    if let Ok(reply) =
        call_with_seq_timed(client, TerminalProcess::new().on(session_id, block_id)).await
        && let Ok(val) = serde_json::to_value(&reply.value)
    {
        let info = parse_process_body(&val);
        let cwd = info.cwd.clone();
        if state
            .seq_floors
            .accept_block_read(block_id, "process", reply.seq)
        {
            state.activity.hydrate_process(block_id, info);
        }
        if let Some(cwd) = cwd.filter(|s| !s.trim().is_empty()) {
            return Some(cwd);
        }
    }
    if let Ok(reply) =
        call_with_seq_timed(client, TerminalPwd::new().on(session_id, block_id)).await
    {
        let pwd = reply.value.pwd.clone();
        if state
            .seq_floors
            .accept_block_read(block_id, "pwd", reply.seq)
        {
            state.activity.hydrate_pwd(block_id, pwd.clone());
        }
        if let Some(cwd) = pwd
            .as_deref()
            .map(crate::rex::activity::normalize_pwd)
            .filter(|s| !s.is_empty())
        {
            return Some(cwd);
        }
    }
    None
}

/// Query the live working directory of the active window's focused (or first visible) terminal
/// pane so new tabs inherit the current directory even after in-shell `cd` commands.
async fn resolve_active_window_cwd(
    client: &mut ControlClient,
    state: &mut HostState,
    session_id: &str,
) -> Option<String> {
    let mut candidates = state.visible_terminal_block_ids();
    if let Some(focused) = state.active_block_id.as_deref()
        && let Some(pos) = candidates.iter().position(|b| b == focused)
        && pos > 0
    {
        let bid = candidates.remove(pos);
        candidates.insert(0, bid);
    }
    for bid in candidates {
        if let Some(cwd) = resolve_block_cwd(client, state, session_id, &bid).await {
            return Some(cwd);
        }
    }
    state.active_window_cwd(Instant::now())
}

#[allow(clippy::too_many_arguments)]
async fn handle_control_event(
    config: &HostConfig,
    client: &mut ControlClient,
    api_revision: u32,
    state: &mut HostState,
    is_stale: &mut bool,
    shortcut_specs: &[String],
    shadowed_bindings: &mut Vec<String>,
    notification_seq: &mut u64,
    clipboard_seq: &mut u64,
    channels: &mut SideChannels,
    persisted_discovered_hosts: &mut Vec<DiscoveredHost>,
    notice: &mut Option<(String, Instant)>,
    bg_view_queue: &mut VecDeque<String>,
    is_passive: bool,
    ev: rexrs::Event,
) {
    match ev.name.as_str() {
        "keymap_changed" => {
            refresh_shadowed_bindings(client, shortcut_specs, shadowed_bindings).await;
        }
        "hosts_changed" => {
            if config.discover_hosts
                && refresh_discovered_hosts(client, &mut channels.discovered_hosts).await
            {
                channels.discovered_loaded = true;
                *persisted_discovered_hosts = channels.discovered_hosts.clone();
            }
        }
        "block_event" => {
            let now = Instant::now();
            // H9: Forward inner-pane OSC 52 (`clipboard_written` / `selection_copied`) strictly
            // from the focused, visible terminal block (matching rex-rune connection/clipboard.rs).
            if !is_passive
                && ev.payload["creator_name"].as_str() == Some(TERMINAL_CREATOR)
                && matches!(
                    ev.payload["name"].as_str(),
                    Some("clipboard_written" | "selection_copied")
                )
            {
                if let (Some(sid), Some(bid)) =
                    (ev.session_id.as_deref(), ev.payload["block_id"].as_str())
                    && state.active_session_id.as_deref() == Some(sid)
                    && state.active_block_id.as_deref() == Some(bid)
                    && state.is_block_visible(bid)
                    && let Ok(text) = read_inner_clipboard_event(client, sid, &ev.payload).await
                    && !text.is_empty()
                {
                    let outcome = clipboard::dispatch_clipboard(
                        text,
                        config.settings.osc52_clipboard.load(Relaxed),
                        config.settings.osc52_max_bytes.load(Relaxed),
                        false,
                    );
                    if let Some(osc52) = outcome.osc52_text {
                        *clipboard_seq = clipboard_seq.saturating_add(1);
                        if channels.clipboard.len() >= MAX_RECENT_CLIPBOARD {
                            channels.clipboard.pop_front();
                        }
                        channels.clipboard.push_back((*clipboard_seq, osc52, now));
                    }
                    set_notice(notice, outcome.notice);
                }
                return;
            }
            if let Some((block_id, block_ev)) = parse_block_event(&ev.payload, now) {
                // Ignore events for blocks in sessions whose views we already hold when the block
                // is no longer present (prevents unbounded growth for closed/floating blocks).
                if let Some(sid) = ev.session_id.as_deref()
                    && state.views.contains_key(sid)
                    && !state.block_exists_in_any_view(&block_id)
                {
                    return;
                }
                let floor_kind = match &block_ev {
                    BlockEvent::StatusChanged { .. } | BlockEvent::StatusRemoved { .. } => {
                        Some("status")
                    }
                    BlockEvent::Process(_) => Some("process"),
                    BlockEvent::Title(_) => Some("title"),
                    BlockEvent::Pwd(_) => Some("pwd"),
                    BlockEvent::Progress(_)
                    | BlockEvent::Bell
                    | BlockEvent::Notification { .. } => None,
                };
                if let Some(kind) = floor_kind
                    && !state
                        .seq_floors
                        .accept_block_report(&block_id, kind, ev.seq)
                {
                    return;
                }
                let is_visible = state.is_block_visible(&block_id);
                if let Some((title, body)) =
                    state.activity.apply_event(&block_id, block_ev, is_visible)
                {
                    let combined = match (title.trim(), body.trim()) {
                        ("", "") => String::new(),
                        (t, "") => t.to_owned(),
                        ("", b) => b.to_owned(),
                        (t, b) => format!("{t}: {b}"),
                    };
                    if !combined.is_empty() {
                        *notification_seq += 1;
                        channels
                            .notifications
                            .push_back((*notification_seq, combined, now));
                        while channels.notifications.len() > MAX_RECENT_NOTIFICATIONS {
                            channels.notifications.pop_front();
                        }
                    }
                }
            }
        }
        "client_prompt_requested" => {
            if api_revision >= MIN_PROMPT_API {
                let Some(call_id) = ev.payload["call_id"]
                    .as_str()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    return;
                };
                if let Some(mut prompt) = parse_prompt_requested(&ev.payload, Instant::now()) {
                    // H4: Never silently overwrite an active prompt (would strand the first
                    // caller until timeout). Refuse concurrent offers with `not_supported`.
                    if let Some(existing) = channels.active_prompt.as_ref()
                        && existing.call_id != prompt.call_id
                    {
                        let mut reply = Reply::new(call_id);
                        reply.error = Some(ReplyError::new(
                            "not_supported",
                            "Another prompt is already open",
                        ));
                        let _ = call_timed(client, reply).await;
                    } else {
                        prompt.host_id = channels.host_id.clone();
                        channels.active_prompt = Some(prompt);
                    }
                } else {
                    // Reply `not_supported` only for unsupported/malformed prompt schemas so
                    // another capable device can still answer without cancellation.
                    let mut reply = Reply::new(call_id);
                    reply.error = Some(ReplyError::new(
                        "not_supported",
                        "unsupported prompt schema",
                    ));
                    let _ = call_timed(client, reply).await;
                }
            }
        }
        "client_prompt_ended" => {
            if let Some(call_id) = ev.payload["call_id"].as_str()
                && channels
                    .active_prompt
                    .as_ref()
                    .is_some_and(|p| p.call_id == call_id)
            {
                channels.active_prompt = None;
                let reason = ev.payload["reason"].as_str().unwrap_or("ended");
                if reason != "answered" {
                    set_notice(notice, format!("Prompt {reason}"));
                }
            }
        }
        "session_view_changed" => {
            if let Some(sid) = ev.session_id.as_deref()
                && state.views.contains_key(sid)
                && state.seq_floors.accept_layout_event(sid, ev.seq)
            {
                let rev = ev.payload["revision"].as_u64().unwrap_or(u64::MAX);
                let current_rev = state.views.get(sid).map_or(0, |v| v.revision);
                if rev > current_rev
                    && let Ok(reply) = call_with_seq_timed(client, SessionView::new(sid)).await
                {
                    state.apply_view(sid, reply.value, reply.seq);
                }
            }
        }
        "block_owner_changed" => {
            if let (Some(sid), Some(bid)) =
                (ev.session_id.as_deref(), ev.payload["block_id"].as_str())
            {
                let owner = ev.payload["owner"].as_str().map(str::to_owned);
                state.update_block_owner(sid, bid, owner);
            }
        }
        "active_window_changed" => {
            state.pending_self_focus = None;
        }
        "session_destroyed" => {
            if let Some(sid) = ev.payload["session_id"]
                .as_str()
                .or(ev.session_id.as_deref())
            {
                state.remove_session(sid);
            }
            if state.active_session_id.is_none()
                && let Some(fallback_id) = state.sessions.first().map(|s| s.session_id.clone())
                && let Ok(reply) = call_with_seq_timed(client, Attach::new(&fallback_id)).await
            {
                state.attached_sessions.insert(fallback_id.clone());
                state.apply_view(&fallback_id, reply.value.view, reply.seq);
                state.active_session_id = Some(fallback_id);
                state.reconcile_selection();
            }
        }
        "session_created" => {
            if let Ok(list) = call_timed(client, SessionList::new()).await {
                state.sessions = list.sessions;
            }
            // Queue a lightweight `SessionView` read without attaching to background sessions.
            if let Some(sid) = ev.payload["session"]["session_id"]
                .as_str()
                .or(ev.session_id.as_deref())
                && !state.views.contains_key(sid)
                && !bg_view_queue.iter().any(|x| x == sid)
            {
                bg_view_queue.push_back(sid.to_owned());
            }
            state.reconcile_selection();
        }
        "session_label_changed" => {
            if let Ok(list) = call_timed(client, SessionList::new()).await {
                state.sessions = list.sessions;
                state.reconcile_selection();
            }
        }
        "event_dropped" => {
            *is_stale = true;
            let mut recovered = true;
            match classify_event_dropped(ev.session_id.as_deref(), &ev.payload) {
                DropRecovery::RefetchView { session_id } => {
                    if state.views.contains_key(&session_id) {
                        match call_with_seq_timed(client, SessionView::new(&session_id)).await {
                            Ok(reply) => {
                                state.apply_view(&session_id, reply.value, reply.seq);
                            }
                            Err(_) => recovered = false,
                        }
                    }
                }
                DropRecovery::RefetchBlockValue {
                    session_id,
                    block_id,
                    event_name,
                } => {
                    if event_name.as_deref() == Some("progress_report") {
                        // Rex has no read-back method for OSC 9;4 progress; clear stale bar.
                        state.activity.clear_progress(&block_id);
                    } else if state.views.contains_key(&session_id) {
                        let ok = hydrate_one_block(
                            client,
                            state,
                            &session_id,
                            &block_id,
                            event_name.as_deref(),
                            false,
                        )
                        .await;
                        if !ok {
                            recovered = false;
                        }
                    }
                }
                DropRecovery::RefetchSessionList => {
                    match call_timed(client, SessionList::new()).await {
                        Ok(list) => {
                            state.sessions = list.sessions;
                            state.reconcile_selection();
                        }
                        Err(_) => recovered = false,
                    }
                }
                DropRecovery::Ignore => {
                    if ev.payload["event_type"].as_str() == Some("hosts_changed")
                        && config.discover_hosts
                        && refresh_discovered_hosts(client, &mut channels.discovered_hosts).await
                    {
                        channels.discovered_loaded = true;
                        *persisted_discovered_hosts = channels.discovered_hosts.clone();
                    }
                }
            }
            if recovered {
                *is_stale = false;
            }
        }
        _ => {}
    }
}

async fn ensure_active_streams(
    config: &HostConfig,
    client: &mut ControlClient,
    state: &HostState,
    bootstrap_tickets: &mut HashMap<String, String>,
    active_streams: &mut HashMap<String, ActiveStreamTask>,
    stream_errors: &mut HashMap<String, String>,
    stream_sig_tx: &mpsc::UnboundedSender<StreamSignal>,
) {
    let Some(sid) = state.active_session_id.clone() else {
        stop_all_streams(active_streams);
        return;
    };
    let visible: Vec<String> = state.visible_terminal_block_ids();
    let visible_set: HashSet<&str> = visible.iter().map(String::as_str).collect();

    // Stop streams for blocks no longer visible in the active window (active-window-only v1).
    let stale_ids: Vec<String> = active_streams
        .iter()
        .filter(|(bid, task)| !visible_set.contains(bid.as_str()) || task.session_id != sid)
        .map(|(bid, _)| bid.clone())
        .collect();
    for bid in stale_ids {
        if let Some(old) = active_streams.remove(&bid) {
            old.stop();
        }
        stream_errors.remove(&bid);
    }

    for bid in visible {
        if active_streams.contains_key(&bid) {
            continue;
        }
        let initial_ticket = match bootstrap_tickets.remove(&bid) {
            Some(t) => t,
            None => {
                let mut req = DataConnect::new(&sid, &bid, "terminal");
                req.subprotocol = Some(TERMINAL_DATA_PROTOCOL.to_owned());
                match call_timed(client, req).await {
                    Ok(resp) => resp.ticket,
                    Err(err) => {
                        stream_errors.insert(bid, format!("data.connect failed: {err:#}"));
                        continue;
                    }
                }
            }
        };

        let extractor = match FrameExtractor::new() {
            Ok(e) => e,
            Err(err) => {
                stream_errors.insert(bid, format!("RenderState init failed: {err:#}"));
                continue;
            }
        };

        let shared = Rc::new(RefCell::new(StreamShared {
            stream: None,
            extractor,
            dirty: false,
            last_published_frame: None,
        }));

        let (ticket_tx, ticket_rx) = mpsc::unbounded_channel();
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let shared_clone = Rc::clone(&shared);
        let endpoint = config.endpoint.clone();
        let session_id = sid.clone();
        let block_id = bid.clone();
        let sig_tx = stream_sig_tx.clone();

        let handle = tokio::task::spawn_local(async move {
            run_block_stream(
                endpoint,
                session_id,
                block_id,
                initial_ticket,
                ticket_rx,
                cancel_rx,
                shared_clone,
                sig_tx,
            )
            .await;
        });

        active_streams.insert(
            bid,
            ActiveStreamTask {
                session_id: sid.clone(),
                started_at: Instant::now(),
                shared,
                cancel_tx: Some(cancel_tx),
                abort: handle.abort_handle(),
                ticket_tx,
            },
        );
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_block_stream(
    endpoint: String,
    session_id: String,
    block_id: String,
    initial_ticket: String,
    mut ticket_rx: mpsc::UnboundedReceiver<Result<String, String>>,
    mut cancel_rx: oneshot::Receiver<()>,
    shared: Rc<RefCell<StreamShared>>,
    sig_tx: mpsc::UnboundedSender<StreamSignal>,
) {
    let mut next_ticket: Option<String> = Some(initial_ticket);
    let mut resume_state: Option<(Welcome, Instant)> = None;
    let mut fresh_retry_attempted = false;

    loop {
        if cancel_rx.try_recv().is_ok() {
            return;
        }

        let mut try_resume = false;
        if let Some((welcome, dropped_at)) = resume_state {
            let within =
                dropped_at.elapsed() < Duration::from_millis(u64::from(welcome.retention_ms));
            let has_terminal = shared
                .borrow()
                .stream
                .as_ref()
                .is_some_and(TerminalStream::is_ready);
            if within && has_terminal {
                try_resume = true;
            }
        }

        let hello_ticket = if try_resume {
            None
        } else {
            match next_ticket.take() {
                Some(t) => Some(t),
                None => {
                    let _ = sig_tx.send(StreamSignal::NeedFreshTicket {
                        session_id: session_id.clone(),
                        block_id: block_id.clone(),
                    });
                    tokio::select! {
                        _ = &mut cancel_rx => return,
                        res = ticket_rx.recv() => match res {
                            Some(Ok(fresh)) => Some(fresh),
                            Some(Err(_)) | None => return,
                        }
                    }
                }
            }
        };

        let mut socket = match transport::open_socket(
            &endpoint,
            "/api/data",
            TERMINAL_DATA_PROTOCOL,
            None,
        )
        .await
        {
            Ok(s) => s,
            Err(err) => {
                let _ = sig_tx.send(StreamSignal::Error {
                    block_id: block_id.clone(),
                    message: format!("data connect failed: {err:#}"),
                });
                if let Some(t) = hello_ticket {
                    next_ticket = Some(t);
                }
                tokio::select! {
                    _ = &mut cancel_rx => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => continue,
                }
            }
        };

        let welcome_res = if try_resume {
            let (prev_welcome, _) = resume_state.unwrap();
            let offset = shared
                .borrow()
                .stream
                .as_ref()
                .map_or(0, |s| s.received_bytes);
            match wire::resume(&mut socket, &prev_welcome.token, offset).await {
                Ok(resumed) if resumed.nonce == prev_welcome.nonce => Ok(resumed),
                Ok(_) => Err(anyhow::anyhow!("Rex changed channel nonce during resume")),
                Err(e) => Err(e),
            }
        } else {
            wire::handshake(&mut socket, hello_ticket.as_deref().unwrap_or("")).await
        };

        let welcome = match welcome_res {
            Ok(w) => {
                fresh_retry_attempted = false;
                let mut guard = shared.borrow_mut();
                if !try_resume {
                    guard.stream = Some(TerminalStream::new(w.nonce));
                    guard.last_published_frame = None;
                }
                w
            }
            Err(err) => {
                let _ = close_socket_normal(&mut socket).await;
                if let Some(rej) = err.downcast_ref::<HandshakeRejected>()
                    && !rej.can_retry_with_fresh_ticket()
                {
                    let _ = sig_tx.send(StreamSignal::Error {
                        block_id: block_id.clone(),
                        message: rej.to_string(),
                    });
                    return;
                }
                if !try_resume && fresh_retry_attempted {
                    let _ = sig_tx.send(StreamSignal::Error {
                        block_id: block_id.clone(),
                        message: format!("data handshake failed after retry: {err:#}"),
                    });
                    return;
                }
                resume_state = None;
                if !try_resume {
                    fresh_retry_attempted = true;
                }
                let _ = sig_tx.send(StreamSignal::NeedFreshTicket {
                    session_id: session_id.clone(),
                    block_id: block_id.clone(),
                });
                tokio::select! {
                    _ = &mut cancel_rx => return,
                    res = ticket_rx.recv() => match res {
                        Some(Ok(fresh)) => {
                            next_ticket = Some(fresh);
                            continue;
                        }
                        Some(Err(_)) | None => return,
                    }
                }
            }
        };

        let mut bg_img_rx: Option<mpsc::UnboundedReceiver<BackgroundImageUpdate>> = None;
        let mut _bg_img_cancel: Option<CancelOnDrop> = None;

        loop {
            tokio::select! {
                biased;
                _ = &mut cancel_rx => {
                    _bg_img_cancel = None;
                    let _ = close_socket_normal(&mut socket).await;
                    return;
                }
                msg = wire::next_binary(&mut socket) => match msg {
                    Ok(bytes) => {
                        let feed_res = {
                            let mut guard = shared.borrow_mut();
                            let res = guard
                                .stream
                                .as_mut()
                                .context("stream missing after handshake")
                                .and_then(|s| s.feed(&bytes));
                            match res {
                                Ok(()) => {
                                    let job = guard
                                        .stream
                                        .as_mut()
                                        .and_then(TerminalStream::take_background_image_job);
                                    if guard.stream.as_ref().is_some_and(TerminalStream::is_ready) {
                                        guard.dirty = true;
                                        Ok((true, job))
                                    } else {
                                        Ok((false, job))
                                    }
                                }
                                Err(err) => Err(err),
                            }
                        };
                        match feed_res {
                            Ok((ready, job)) => {
                                if let Some(job) = job {
                                    let bg_source_id = welcome.nonce ^ (1u64 << 63);
                                    let (rx, cancel) =
                                        spawn_background_image_decoder(job, bg_source_id);
                                    bg_img_rx = Some(rx);
                                    _bg_img_cancel = Some(cancel);
                                }
                                if ready {
                                    let _ = sig_tx.send(StreamSignal::BytesReady {
                                        block_id: block_id.clone(),
                                    });
                                }
                            }
                            Err(err) => {
                                _bg_img_cancel = None;
                                let _ = close_socket_normal(&mut socket).await;
                                let _ = sig_tx.send(StreamSignal::Error {
                                    block_id: block_id.clone(),
                                    message: format!("terminal decode error: {err:#}"),
                                });
                                return;
                            }
                        }
                    }
                    Err(err) => {
                        _bg_img_cancel = None;
                        if let Some(closed) = err.downcast_ref::<DataClosed>()
                            && closed.is_terminal_ref_error()
                        {
                            let _ = sig_tx.send(StreamSignal::Error {
                                block_id: block_id.clone(),
                                message: format!("block has no terminal stream: {closed}"),
                            });
                            return;
                        }
                        resume_state = Some((welcome, Instant::now()));
                        break;
                    }
                },
                update = async { bg_img_rx.as_mut().unwrap().recv().await }, if bg_img_rx.is_some() => {
                    match update {
                        Some((placements, loading)) => {
                            let done = loading.is_none();
                            {
                                let mut guard = shared.borrow_mut();
                                if let Some(stream) = guard.stream.as_mut() {
                                    stream.set_background_images(placements, loading);
                                    guard.dirty = true;
                                }
                            }
                            if done {
                                bg_img_rx = None;
                                _bg_img_cancel = None;
                            }
                            let _ = sig_tx.send(StreamSignal::BytesReady {
                                block_id: block_id.clone(),
                            });
                        }
                        None => {
                            bg_img_rx = None;
                            _bg_img_cancel = None;
                            let mut guard = shared.borrow_mut();
                            if let Some(stream) = guard.stream.as_mut()
                                && stream.image_loading_progress().is_some()
                            {
                                stream.set_background_images(Vec::new(), None);
                                guard.dirty = true;
                                let _ = sig_tx.send(StreamSignal::BytesReady {
                                    block_id: block_id.clone(),
                                });
                            }
                        }
                    }
                }
            }
        }
        tokio::select! {
            _ = &mut cancel_rx => return,
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    }
}

/// Decoded placements plus the `(done, total)` image progress.
type BackgroundImageUpdate = (
    Vec<crate::rex::terminal::FramePlacement>,
    Option<(usize, usize)>,
);

struct CancelOnDrop(Arc<std::sync::atomic::AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Decode heavy Kitty image records from a snapshot on a dedicated OS thread so the host
/// `LocalSet` never blocks keyboard/mouse input or live VT updates.
fn spawn_background_image_decoder(
    job: crate::rex::wire::BackgroundImageJob,
    source_id: u64,
) -> (mpsc::UnboundedReceiver<BackgroundImageUpdate>, CancelOnDrop) {
    let (tx, rx) = mpsc::unbounded_channel();
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let cancel_bg = Arc::clone(&cancel);

    let _ = std::thread::Builder::new()
        .name("tui-rex-img".to_owned())
        .spawn(move || {
            use std::sync::atomic::Ordering;
            if install_thread_local_kitty_decoder().is_err() {
                return;
            }
            let Ok(mut decoder) =
                ghostty_vt::snapshot::Decoder::new(&job.snap_bytes[..job.expected_end])
            else {
                return;
            };
            let Ok(term) = decoder.ready() else {
                return;
            };
            if crate::rex::terminal::configure_kitty_limits(term).is_err() {
                return;
            }
            let Ok(mut placement_iter) = ghostty_vt::kitty::graphics::PlacementIterator::new()
            else {
                return;
            };
            let mut image_cache = HashMap::new();
            let mut decoded_images = 0usize;

            loop {
                if cancel_bg.load(Ordering::Relaxed) {
                    return;
                }
                let prev_gen = decoder
                    .terminal()
                    .and_then(|t| t.kitty_graphics().ok())
                    .and_then(|g| g.generation().ok())
                    .unwrap_or(0);
                match decoder.next_record() {
                    Ok(true) => {
                        let next_gen = decoder
                            .terminal()
                            .and_then(|t| t.kitty_graphics().ok())
                            .and_then(|g| g.generation().ok())
                            .unwrap_or(prev_gen);
                        if next_gen != prev_gen {
                            decoded_images = (decoded_images + 1).min(job.total_images);
                            let placements = decoder
                                .terminal()
                                .map(|t| {
                                    crate::rex::terminal::extract_placements_with_cache(
                                        t,
                                        source_id,
                                        &mut placement_iter,
                                        &mut image_cache,
                                    )
                                })
                                .unwrap_or_default();
                            if tx
                                .send((placements, Some((decoded_images, job.total_images))))
                                .is_err()
                            {
                                return;
                            }
                        }
                    }
                    Ok(false) => {
                        let placements = decoder
                            .terminal()
                            .map(|t| {
                                crate::rex::terminal::extract_placements_with_cache(
                                    t,
                                    source_id,
                                    &mut placement_iter,
                                    &mut image_cache,
                                )
                            })
                            .unwrap_or_default();
                        let _ = tx.send((placements, None));
                        return;
                    }
                    Err(_) => {
                        let _ = tx.send((Vec::new(), None));
                        return;
                    }
                }
            }
        });

    (rx, CancelOnDrop(cancel))
}

async fn close_socket_normal(socket: &mut transport::Socket) -> anyhow::Result<()> {
    let frame = CloseFrame {
        code: CloseCode::Normal,
        reason: Default::default(),
    };
    let _ = tokio::time::timeout(
        Duration::from_millis(250),
        socket.send(Message::Close(Some(frame))),
    )
    .await;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn publish_snapshot(
    snapshot_tx: &watch::Sender<HostSnapshot>,
    endpoint: &str,
    status: ConnectionStatus,
    state: &HostState,
    active_streams: &HashMap<String, ActiveStreamTask>,
    stream_errors: &HashMap<String, String>,
    input_stalled: bool,
    shadowed_bindings: &[String],
    channels: &SideChannels,
    notice: Option<String>,
    frame_seq: &mut u64,
) {
    *frame_seq += 1;
    let now = Instant::now();
    let target = state.active_target();
    let owned_by_self = target
        .as_ref()
        .is_some_and(|t| t.owner.as_deref() == Some(state.client_id.as_str()));

    let mut frames = HashMap::with_capacity(active_streams.len());
    let mut restoring_since = HashMap::new();
    for (bid, task) in active_streams {
        if let Some(frame) = task.shared.borrow().last_published_frame.clone() {
            frames.insert(bid.clone(), frame);
        } else {
            restoring_since.insert(bid.clone(), task.started_at);
        }
    }
    let focused_frame = target
        .as_ref()
        .and_then(|t| frames.get(&t.block_id).cloned());
    let err_for_target = target
        .as_ref()
        .and_then(|t| stream_errors.get(&t.block_id).cloned());

    let mut goto_entries = state.goto_entries(now);
    for entry in &mut goto_entries {
        entry.host_id = channels.host_id.clone();
        entry.host_label = channels.host_label.clone();
    }
    let sessions = state.session_items(now);
    let host_state = sessions
        .iter()
        .map(|s| s.state)
        .max()
        .unwrap_or(ProgramState::Idle);
    let host_attention: usize = sessions.iter().map(|s| s.attention_count).sum();
    let host_groups = vec![HostGroupItem {
        host_id: channels.host_id.clone(),
        label: channels.host_label.clone(),
        endpoint: endpoint.to_owned(),
        status: status.clone(),
        active: true,
        collapsed: false,
        sessions: sessions.clone(),
        state: host_state,
        attention_count: host_attention,
    }];

    // Drop stale clipboard payloads (> 12s) so sensitive copied text doesn't linger in snapshots.
    let recent_clipboard: VecDeque<(u64, Arc<str>, Instant)> = channels
        .clipboard
        .iter()
        .filter(|(_, _, at)| now.saturating_duration_since(*at) <= CLIPBOARD_EXPIRY)
        .cloned()
        .collect();

    let _ = snapshot_tx.send(HostSnapshot {
        host_id: channels.host_id.clone(),
        host_label: channels.host_label.clone(),
        endpoint: endpoint.to_owned(),
        server_host_id: channels.server_host_id.clone(),
        status,
        discovered_hosts: channels.discovered_hosts.clone(),
        discovered_loaded: channels.discovered_loaded,
        host_groups,
        sessions,
        windows: state.window_tabs(now),
        layout_root: state.active_layout_root(),
        window_layouts: state.window_layouts(),
        block_limit: effective_block_limit(state),
        zoomed_block_id: state.active_zoomed_block_id(),
        floating_zoomed_block_id: state.active_floating_zoomed_block_id(),
        floating_layers: state.active_floating_layers(),
        panes: state.active_window_panes(stream_errors, now),
        frames,
        restoring_since,
        target,
        active_session_label: state.active_session_label(),
        active_session_raw_label: state.active_session_raw_label(),
        session_empty: state.active_session_is_empty(),
        frame: focused_frame,
        owned_by_self,
        stream_error: err_for_target,
        input_stalled,
        shadowed_bindings: shadowed_bindings.to_vec(),
        goto_entries,
        preview: channels.preview.clone(),
        recent_notifications: channels.notifications.clone(),
        recent_clipboard,
        active_prompt: channels.active_prompt.clone(),
        notice,
        view_revision: state.active_view_revision(),
        frame_seq: *frame_seq,
    });
    if let Some(ref w) = channels.wake_tx {
        let _ = w.send(channels.host_id.clone());
    }
}

async fn refresh_discovered_hosts(
    client: &mut ControlClient,
    discovered: &mut Vec<DiscoveredHost>,
) -> bool {
    let Ok(resp) = call_timed(client, HostsList::new()).await else {
        return false;
    };
    *discovered = resp
        .hosts
        .into_iter()
        .filter_map(|h| {
            let label = h.label.trim().to_owned();
            if label.is_empty() || h.endpoints.is_empty() {
                return None;
            }
            let id =
                h.id.filter(|s| !s.is_empty())
                    .unwrap_or_else(|| format!("host:{}", label.to_ascii_lowercase()));
            Some(DiscoveredHost {
                id,
                label,
                endpoints: h.endpoints,
                host_id: h.host_id,
            })
        })
        .collect();
    true
}

/// Read an inner-pane `clipboard_written` (OSC 52) or `selection_copied` block event safely,
/// pinning `id`, validating `total` consistency, and capping at 8 MiB (matching `rex-rune`).
async fn read_inner_clipboard_event(
    client: &mut ControlClient,
    session_id: &str,
    payload: &Value,
) -> anyhow::Result<String> {
    let block_id = payload["block_id"]
        .as_str()
        .context("missing clipboard block_id")?;
    let body = &payload["payload"];
    if let Some(inline) = body["text"].as_str() {
        anyhow::ensure!(
            inline.len() <= MAX_INNER_CLIPBOARD_BYTES,
            "inner clipboard exceeds 8 MiB cap"
        );
        return Ok(inline.to_owned());
    }
    let id = body["id"]
        .as_u64()
        .filter(|&v| v != 0)
        .context("missing clipboard blob id")?;
    if let Some(bytes) = body["bytes"].as_u64() {
        anyhow::ensure!(
            bytes <= MAX_INNER_CLIPBOARD_BYTES as u64,
            "inner clipboard exceeds 8 MiB cap"
        );
    }
    let is_osc52 = payload["name"].as_str() == Some("clipboard_written");
    let mut out = String::new();
    let mut declared_total: Option<usize> = None;
    loop {
        let (part_id, data, total, eof) = if is_osc52 {
            let req = TerminalClipboardRead::new()
                .id(id)
                .offset(out.len() as i64)
                .max_bytes(49_152);
            let r = call_timed(client, req.on(session_id, block_id)).await?;
            (r.id, r.data, r.total, r.eof)
        } else {
            let req = TerminalBlobRead::new()
                .id(id)
                .offset(out.len() as i64)
                .max_bytes(49_152);
            let r = call_timed(client, req.on(session_id, block_id)).await?;
            (r.id, r.data, r.total, r.eof)
        };
        anyhow::ensure!(part_id == id, "clipboard id changed mid-read");
        anyhow::ensure!(
            total >= 0 && (total as u64) <= MAX_INNER_CLIPBOARD_BYTES as u64,
            "clipboard total exceeds 8 MiB cap"
        );
        let size = total as usize;
        anyhow::ensure!(
            declared_total.is_none_or(|prev| prev == size),
            "clipboard total changed mid-read"
        );
        declared_total = Some(size);
        anyhow::ensure!(
            out.len().saturating_add(data.len()) <= size,
            "clipboard chunk exceeded declared total"
        );
        if data.is_empty() && !eof {
            anyhow::bail!("clipboard read made no progress");
        }
        out.push_str(&data);
        if eof || out.len() >= size {
            break;
        }
    }
    Ok(out)
}

/// Extract text for a yank operation, using Rex `com.superlogical.terminal.format` (`area` on
/// API 37+) plus `blob_read` pagination when pulling screen/scrollback, and local `ghostty_vt`
/// for selections/lines, scrolled-back viewports, or older servers. Returns `(text, truncated)`.
async fn yank_block_text(
    client: &mut ControlClient,
    api_revision: u32,
    state: &HostState,
    active_streams: &HashMap<String, ActiveStreamTask>,
    block_id: &str,
    scope: YankScope,
) -> Result<(String, bool), String> {
    match scope {
        YankScope::Selection => active_streams
            .get(block_id)
            .and_then(|t| t.shared.borrow().stream.as_ref()?.format_selection())
            .filter(|s| !s.is_empty())
            .map(|s| (s, false))
            .ok_or_else(|| "No active selection".to_owned()),
        YankScope::Line(row) => active_streams
            .get(block_id)
            .and_then(|t| t.shared.borrow().stream.as_ref()?.format_viewport_line(row))
            .map(|s| (s, false))
            .ok_or_else(|| "Pane not ready".to_owned()),
        YankScope::Screen => {
            // If the pane is scrolled back, yank what's currently visible in the viewport instead
            // of the live active bottom so `Y` always matches what the user sees on screen.
            let scrolled_back = active_streams
                .get(block_id)
                .and_then(|t| {
                    t.shared
                        .borrow()
                        .last_published_frame
                        .as_ref()
                        .map(|f| f.scrollback_offset > 0)
                })
                .unwrap_or(false);
            if !scrolled_back
                && api_revision >= MIN_FORMAT_AREA_API
                && let Some(sid) = state.active_session_id.as_deref()
            {
                let mut req = TerminalFormat::new();
                req.format = Some("text".to_owned());
                req.trim = Some(true);
                req.unwrap = Some(true);
                req.max_bytes = Some(BLOB_CHUNK_MAX_BYTES);
                req.area =
                    Some(TerminalArea::new().from(json!({ "tag": "active", "x": 0, "y": 0 })));
                if let Ok(res) = fetch_formatted_blob(client, sid, block_id, req).await {
                    return Ok(res);
                }
            }
            active_streams
                .get(block_id)
                .and_then(|t| t.shared.borrow().stream.as_ref()?.format_viewport_screen())
                .map(|s| (s, false))
                .ok_or_else(|| "Pane not ready".to_owned())
        }
        YankScope::Scrollback => {
            if let Some(sid) = state.active_session_id.as_deref() {
                let mut req = TerminalFormat::new();
                req.format = Some("text".to_owned());
                req.trim = Some(true);
                req.unwrap = Some(true);
                req.max_bytes = Some(BLOB_CHUNK_MAX_BYTES);
                if let Ok(res) = fetch_formatted_blob(client, sid, block_id, req).await {
                    return Ok(res);
                }
            }
            active_streams
                .get(block_id)
                .and_then(|t| {
                    t.shared
                        .borrow()
                        .stream
                        .as_ref()?
                        .format_all_local(MAX_BLOB_READ_BYTES)
                })
                .ok_or_else(|| "Pane not ready".to_owned())
        }
    }
}

async fn fetch_formatted_blob(
    client: &mut ControlClient,
    session_id: &str,
    block_id: &str,
    req: TerminalFormat,
) -> anyhow::Result<(String, bool)> {
    let first = call_timed(client, req.on(session_id, block_id)).await?;
    let mut out = first.content;
    if out.len() > MAX_BLOB_READ_BYTES {
        let cut = clipboard::truncate_utf8_bytes(&out, MAX_BLOB_READ_BYTES).to_owned();
        return Ok((cut, true));
    }
    let Some(blob_id) = first.id else {
        return Ok((out, false));
    };
    let mut offset = out.len() as i64;
    let mut truncated = false;
    while out.len() < MAX_BLOB_READ_BYTES {
        let read_req = TerminalBlobRead::new()
            .id(blob_id)
            .offset(offset)
            .max_bytes(BLOB_CHUNK_MAX_BYTES);
        let chunk = call_timed(client, read_req.on(session_id, block_id)).await?;
        anyhow::ensure!(chunk.id == blob_id, "blob_read id changed mid-read");
        if chunk.data.is_empty() {
            if !chunk.eof {
                truncated = true;
            }
            break;
        }
        let remaining = MAX_BLOB_READ_BYTES.saturating_sub(out.len());
        if chunk.data.len() > remaining {
            out.push_str(clipboard::truncate_utf8_bytes(&chunk.data, remaining));
            truncated = true;
            break;
        }
        offset += chunk.data.len() as i64;
        out.push_str(&chunk.data);
        if chunk.eof {
            break;
        }
        if out.len() >= MAX_BLOB_READ_BYTES {
            truncated = true;
            break;
        }
    }
    Ok((out, truncated))
}

async fn refresh_shadowed_bindings(
    client: &mut ControlClient,
    shortcut_specs: &[String],
    shadowed_bindings: &mut Vec<String>,
) {
    shadowed_bindings.clear();
    let needles: Vec<_> = shortcut_specs
        .iter()
        .filter_map(|s| normalize_chord(s))
        .collect();
    if needles.is_empty() {
        return;
    }
    if let Ok(km) = call_timed(client, Keymap::new()).await {
        for b in km.bindings {
            if b.mode.is_none()
                && b.keys
                    .first()
                    .and_then(|k| normalize_chord(k))
                    .is_some_and(|c| needles.contains(&c))
            {
                let src = b.source.unwrap_or_else(|| "server".to_owned());
                shadowed_bindings.push(format!("{} -> {} ({src})", b.keys.join(" "), b.action));
            }
        }
    }
}

/// The API doesn't expose the blocks-per-window limit; a `conflict` while adding a block beside
/// `anchor` teaches it so drags can grey out full tabs. A guess: a window of
/// one block hitting `conflict` is something else, and any window seen above the limit
/// disproves it (`effective_block_limit`).
fn learn_block_limit(state: &mut HostState, err: &anyhow::Error, anchor: &str) {
    let conflict = err
        .downcast_ref::<rexrs::Error>()
        .and_then(|e| e.api())
        .is_some_and(|a| a.code() == "conflict");
    if conflict && let Some(count) = state.window_block_count_of(anchor).filter(|c| *c >= 2) {
        state.block_limit = Some(state.block_limit.map_or(count, |l| l.min(count)));
    }
}

/// The learned limit, ignored once any window holds more blocks than it (it was wrong).
fn effective_block_limit(state: &HostState) -> Option<usize> {
    let limit = state.block_limit?;
    let max = state
        .views
        .values()
        .flat_map(|v| v.windows.iter())
        .map(|w| w.layers.iter().map(|l| l.blocks.len()).sum::<usize>())
        .max()
        .unwrap_or(0);
    (max <= limit).then_some(limit)
}

/// How to undo a close, for notices ("ctrl+shift+u" or the palette).
fn undo_hint() -> String {
    crate::commands::chord_label(crate::commands::Command::PaneUndoClose)
        .unwrap_or_else(|| "Undo Close (palette)".to_owned())
}

/// Normalize a Rex or tui-rex key chord (e.g. `ctrl+b`, `Control+[KeyB]`, `alt+ctrl+a`) into a
/// canonical `(sorted_mods, key_token)` pair so shadow matching handles physical-key syntax and
/// modifier aliases/reordering.
fn normalize_chord(spec: &str) -> Option<(Vec<&'static str>, String)> {
    let raw = spec.trim();
    if raw.is_empty() {
        return None;
    }
    let parts: Vec<&str> = raw.split('+').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return None;
    }
    let mut mods = std::collections::BTreeSet::new();
    for &m in &parts[..parts.len() - 1] {
        match m.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => {
                mods.insert("ctrl");
            }
            "alt" | "opt" | "option" | "meta" => {
                mods.insert("alt");
            }
            "shift" => {
                mods.insert("shift");
            }
            "cmd" | "super" | "command" | "win" => {
                mods.insert("super");
            }
            _ => return None,
        }
    }
    let key_raw = parts[parts.len() - 1].trim();
    let key_norm = if let Some(inner) = key_raw.strip_prefix('[').and_then(|s| s.strip_suffix(']'))
    {
        let low = inner.to_ascii_lowercase();
        if let Some(ch) = low.strip_prefix("key").filter(|s| s.len() == 1) {
            ch.to_owned()
        } else if let Some(d) = low.strip_prefix("digit").filter(|s| s.len() == 1) {
            d.to_owned()
        } else {
            low
        }
    } else {
        key_raw.to_ascii_lowercase()
    };
    Some((mods.into_iter().collect(), key_norm))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_keys_reach_panes_unless_there_is_no_workspace() {
        let mut snap = HostSnapshot::initial("ws://nowhere:1".into());
        for (status, without_panes, with_panes) in [
            (ConnectionStatus::Connecting, true, false),
            (ConnectionStatus::Reconnecting("x".into()), true, false),
            (ConnectionStatus::NoServer("x".into()), true, true),
            (ConnectionStatus::Connected, false, false),
        ] {
            snap.status = status;
            snap.panes.clear();
            assert_eq!(snap.no_workspace(), without_panes, "{:?}", snap.status);
            snap.panes.insert("b".into(), PaneInfo::default());
            assert_eq!(snap.no_workspace(), with_panes, "{:?}", snap.status);
        }
    }

    /// Automatic retries keep the failure on screen; an explicit retry announces itself.
    #[tokio::test]
    async fn only_explicit_retries_announce_connecting() {
        // Drops every connection. While one is open, the status is that of the attempt in progress.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let config = HostConfig {
            host_id: "local".into(),
            host_label: "local".into(),
            endpoint: format!("ws://127.0.0.1:{port}"),
            autostart: false,
            discover_hosts: false,
            passive: false,
            preferred_session: None,
            session_requested: false,
            preferred_window: None,
            shortcut_specs: vec![],
            startup_notice: None,
            settings: HostSettings::new(&Config::default()),
            client_label: "test".into(),
        };
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (snap_tx, snap_rx) = watch::channel(HostSnapshot::initial(config.endpoint.clone()));
        let run = run_host_loop(config, cmd_rx, snap_tx, None);
        let check = async {
            let announced = || snap_rx.borrow().status == ConnectionStatus::Connecting;
            let first = listener.accept().await.unwrap();
            assert!(announced());
            drop(first);
            let automatic = listener.accept().await.unwrap();
            assert!(!announced());
            drop(automatic);
            cmd_tx.send(HostCommand::Retry).unwrap();
            let _explicit = listener.accept().await.unwrap();
            assert!(announced());
        };
        tokio::select! {
            () = run => unreachable!("host loop ended"),
            () = check => {}
        }
    }

    #[test]
    fn normalizes_rex_keymap_chord_variants() {
        assert_eq!(normalize_chord("ctrl+b"), normalize_chord("Control+[KeyB]"));
        assert_eq!(
            normalize_chord("alt+ctrl+a"),
            normalize_chord("ctrl+opt+[KeyA]")
        );
        assert_ne!(normalize_chord("ctrl+b"), normalize_chord("ctrl+a"));
    }
}
