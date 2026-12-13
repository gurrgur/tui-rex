use crate::rex::{
    input_queue::InputQueue,
    state::{ActiveTarget, DropRecovery, HostState, TERMINAL_CREATOR, classify_event_dropped},
    terminal::{Frame, FrameExtractor, TerminalStream, install_thread_local_kitty_decoder},
    transport::{self, ControlClient},
    wire::{self, DataClosed, HandshakeRejected, TERMINAL_DATA_PROTOCOL, Welcome},
};
use anyhow::Context;
use futures_util::SinkExt;
use rexrs::api::{
    BlockMethod, Layout,
    client::{Reply, ReplyError},
    data::Connect as DataConnect,
    session::{
        Attach, Bootstrap, BootstrapDataTicket, Create, CreateInitialWindow, FocusBlock,
        List as SessionList, OwnBlock, View as SessionView,
    },
    terminal::{Resize as TerminalResize, Size as TerminalSize},
};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::Arc,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connecting,
    Connected,
    Stale,
    Reconnecting(String),
    NoServer(String),
}

/// Owned snapshot delivered from the per-host `LocalSet` thread to the Render OS thread over a
/// latest-wins watch channel. `Frame` is wrapped in `Arc` to avoid deep-cloning cell grids.
#[derive(Clone, Debug)]
pub struct HostSnapshot {
    pub endpoint: String,
    pub status: ConnectionStatus,
    pub target: Option<ActiveTarget>,
    pub active_session_label: Option<String>,
    pub session_empty: bool,
    pub frame: Option<Arc<Frame>>,
    pub owned_by_self: bool,
    pub stream_error: Option<String>,
    pub input_stalled: bool,
    pub frame_seq: u64,
}

impl HostSnapshot {
    pub fn initial(endpoint: String) -> Self {
        Self {
            endpoint,
            status: ConnectionStatus::Connecting,
            target: None,
            active_session_label: None,
            session_empty: false,
            frame: None,
            owned_by_self: false,
            stream_error: None,
            input_stalled: false,
            frame_seq: 0,
        }
    }
}

#[derive(Clone, Debug)]
pub enum HostCommand {
    /// Forward a logical key payload through pipelined `client.key`.
    Key(Value),
    /// Forward bracketed paste through `block.event(type="paste")`.
    Paste(String),
    /// Viewport dimensions (in terminal cells) and optional cell pixel dimensions.
    ViewportResized {
        cols: u16,
        rows: u16,
        cell_px: Option<(u16, u16)>,
    },
    /// Retry connecting when in `NoServer` or stream error state.
    Retry,
    /// Clean shutdown (detach).
    Shutdown,
}

#[derive(Clone, Debug)]
pub struct HostConfig {
    pub endpoint: String,
    pub autostart: bool,
    pub preferred_session: Option<String>,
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
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshot_rx) =
            watch::channel(HostSnapshot::initial(config.endpoint.clone()));

        let join = thread::Builder::new()
            .name("rtui-host".to_owned())
            .spawn(move || {
                // Install thread-local Kitty graphics decoder ONCE before any snapshot decode.
                if let Err(err) = install_thread_local_kitty_decoder() {
                    let mut snap = snapshot_tx.borrow().clone();
                    snap.status =
                        ConnectionStatus::NoServer(format!("Kitty decoder init failed: {err:#}"));
                    let _ = snapshot_tx.send(snap);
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
                        return;
                    }
                };
                let local = LocalSet::new();
                rt.block_on(local.run_until(run_host_loop(config, cmd_rx, snapshot_tx)));
            })
            .expect("failed to spawn rtui-host thread");

        Self {
            cmd_tx,
            snapshot_rx,
            join: Some(join),
        }
    }

    pub fn send(&self, cmd: HostCommand) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn subscribe(&self) -> watch::Receiver<HostSnapshot> {
        self.snapshot_rx.clone()
    }

    pub fn latest(&self) -> HostSnapshot {
        self.snapshot_rx.borrow().clone()
    }

    /// Signal shutdown and wait up to `timeout` for the host thread to exit cleanly.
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

/// `!Send` state shared between the control task and active data stream task on the host `LocalSet`.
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
    block_id: String,
    session_id: String,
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

#[derive(Clone, Copy, Debug)]
struct ViewportSize {
    cols: u16,
    rows: u16,
    cell_px: Option<(u16, u16)>,
}

async fn run_host_loop(
    config: HostConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<HostCommand>,
    snapshot_tx: watch::Sender<HostSnapshot>,
) {
    let mut backoff = Duration::from_millis(250);
    let mut reconnect_token: Option<String> = None;
    let mut viewport_size: Option<ViewportSize> = None;
    let mut frame_seq: u64 = 0;

    loop {
        publish_status(
            &snapshot_tx,
            &config.endpoint,
            ConnectionStatus::Connecting,
            &mut frame_seq,
        );

        if let Err(err) = transport::ensure_local_server(&config.endpoint, config.autostart).await {
            publish_status(
                &snapshot_tx,
                &config.endpoint,
                ConnectionStatus::NoServer(format!("{err:#}")),
                &mut frame_seq,
            );
            loop {
                match cmd_rx.recv().await {
                    Some(HostCommand::Retry) => break,
                    Some(HostCommand::ViewportResized {
                        cols,
                        rows,
                        cell_px,
                    }) => {
                        viewport_size = Some(ViewportSize {
                            cols,
                            rows,
                            cell_px,
                        });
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
                    &mut viewport_size,
                    &mut frame_seq,
                )
                .await;
                if should_exit {
                    return;
                }
            }
            Err(err) => {
                publish_status(
                    &snapshot_tx,
                    &config.endpoint,
                    ConnectionStatus::Reconnecting(format!("{err:#}")),
                    &mut frame_seq,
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
                    Some(HostCommand::Retry) => break,
                    Some(HostCommand::ViewportResized { cols, rows, cell_px }) => {
                        viewport_size = Some(ViewportSize {
                            cols,
                            rows,
                            cell_px,
                        });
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
    endpoint: &str,
    status: ConnectionStatus,
    frame_seq: &mut u64,
) {
    *frame_seq += 1;
    let mut snap = snapshot_tx.borrow().clone();
    snap.endpoint = endpoint.to_owned();
    snap.status = status;
    snap.frame_seq = *frame_seq;
    let _ = snapshot_tx.send(snap);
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

/// Runs one connected control session until disconnect or explicit shutdown.
/// Returns `true` if the host loop should exit cleanly.
async fn run_connected_session(
    config: &HostConfig,
    mut client: ControlClient,
    cmd_rx: &mut mpsc::UnboundedReceiver<HostCommand>,
    snapshot_tx: &watch::Sender<HostSnapshot>,
    viewport_size: &mut Option<ViewportSize>,
    frame_seq: &mut u64,
) -> bool {
    let mut state = HostState::default();
    let mut input_queue = InputQueue::new();
    let mut bootstrap_tickets: HashMap<String, String> = HashMap::new();
    let mut active_stream: Option<ActiveStreamTask> = None;
    // Tagged by block_id so errors from aborted tasks never leak onto a newer block and errors
    // occurring before a stream exists (e.g. `data.connect` failure) are never dropped.
    let mut stream_error: Option<(String, String)> = None;
    let (stream_sig_tx, mut stream_sig_rx) = mpsc::unbounded_channel::<StreamSignal>();
    let mut last_sent_resize: Option<(String, u16, u16)> = None;
    let mut pending_resize_at: Option<Instant> = None;
    let mut next_frame_at: Option<Instant> = None;
    let mut is_stale = false;

    // 1. Bootstrap control connection with event_scope = "all" and terminal data_tickets.
    // Use `preferred_session_id` (not `attach_session_ids`) so a missing/expired session ID
    // gracefully falls back to the server's default session instead of attaching nothing.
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
                &config.endpoint,
                ConnectionStatus::Reconnecting(format!("bootstrap failed: {err:#}")),
                frame_seq,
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

    // Match preferred session by label if provided and not yet active.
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
    }

    // If the server has no sessions yet, create one with an initial shell window (Herdr ergonomics).
    if state.sessions.is_empty() {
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

    request_ownership_and_size(&mut client, &mut state).await;
    if viewport_size.is_some() {
        pending_resize_at = Some(Instant::now());
    }

    ensure_active_stream(
        config,
        &mut client,
        &state,
        &mut bootstrap_tickets,
        &mut active_stream,
        &mut stream_error,
        &stream_sig_tx,
    )
    .await;

    publish_snapshot(
        snapshot_tx,
        &config.endpoint,
        ConnectionStatus::Connected,
        &state,
        active_stream.as_ref(),
        stream_error.as_ref(),
        input_queue.is_stalled(),
        frame_seq,
    );

    loop {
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
        let frame_sleep = async {
            match next_frame_at {
                Some(at) => tokio::time::sleep_until(tokio::time::Instant::from_std(at)).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            event_res = client.next_event() => {
                match event_res {
                    Ok(ev) => {
                        let prev_block = state.active_block_id.clone();
                        let prev_owner = state.active_target().and_then(|t| t.owner);
                        handle_control_event(
                            &mut client,
                            &mut state,
                            &mut is_stale,
                            ev,
                        ).await;

                        let new_block = state.active_block_id.clone();
                        let new_owner = state.active_target().and_then(|t| t.owner);
                        if new_block != prev_block {
                            last_sent_resize = None;
                            stream_error = None;
                            request_ownership_and_size(&mut client, &mut state).await;
                            ensure_active_stream(
                                config,
                                &mut client,
                                &state,
                                &mut bootstrap_tickets,
                                &mut active_stream,
                                &mut stream_error,
                                &stream_sig_tx,
                            ).await;
                        } else if new_owner != prev_owner {
                            // Clear cached resize whenever ownership changes so regaining
                            // ownership immediately sends our viewport dimensions.
                            last_sent_resize = None;
                        }

                        if viewport_size.is_some() {
                            pending_resize_at.get_or_insert_with(Instant::now);
                        }
                        let conn_status = if is_stale {
                            ConnectionStatus::Stale
                        } else {
                            ConnectionStatus::Connected
                        };
                        publish_snapshot(
                            snapshot_tx,
                            &config.endpoint,
                            conn_status,
                            &state,
                            active_stream.as_ref(),
                            stream_error.as_ref(),
                            input_queue.is_stalled(),
                            frame_seq,
                        );
                    }
                    Err(err) => {
                        if let Some(task) = active_stream.take() {
                            task.stop();
                        }
                        input_queue.clear_on_disconnect();
                        publish_status(
                            snapshot_tx,
                            &config.endpoint,
                            ConnectionStatus::Reconnecting(format!("{err:#}")),
                            frame_seq,
                        );
                        return false;
                    }
                }
            }

            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(HostCommand::Shutdown) | None => {
                        if let Some(task) = active_stream.take() {
                            task.stop();
                        }
                        let _ = tokio::time::timeout(Duration::from_millis(500), client.close()).await;
                        return true;
                    }
                    Some(HostCommand::Key(key_payload)) => {
                        if let Some(target) = state.active_target()
                            && target.is_terminal
                        {
                            if target.owner.as_deref() != Some(state.client_id.as_str()) {
                                claim_focus_and_ownership(&mut client, &mut state, &target).await;
                                last_sent_resize = None;
                                if viewport_size.is_some() {
                                    pending_resize_at = Some(Instant::now());
                                }
                            }
                            let now = Instant::now();
                            if !input_queue.can_accept() {
                                input_queue.mark_dropped(now);
                                publish_snapshot(
                                    snapshot_tx,
                                    &config.endpoint,
                                    if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                                    &state,
                                    active_stream.as_ref(),
                                    stream_error.as_ref(),
                                    input_queue.is_stalled(),
                                    frame_seq,
                                );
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
                                        if let Some(task) = active_stream.take() {
                                            task.stop();
                                        }
                                        return false;
                                    }
                                }
                            }
                        }
                    }
                    Some(HostCommand::Paste(text)) => {
                        if let Some(target) = state.active_target()
                            && target.is_terminal
                        {
                            if target.owner.as_deref() != Some(state.client_id.as_str()) {
                                claim_focus_and_ownership(&mut client, &mut state, &target).await;
                                last_sent_resize = None;
                            }
                            let now = Instant::now();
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
                                    }
                                    Err(_) => {
                                        if let Some(task) = active_stream.take() {
                                            task.stop();
                                        }
                                        return false;
                                    }
                                }
                            }
                        }
                    }
                    Some(HostCommand::ViewportResized { cols, rows, cell_px }) => {
                        *viewport_size = Some(ViewportSize {
                            cols,
                            rows,
                            cell_px,
                        });
                        pending_resize_at = Some(Instant::now() + RESIZE_DEBOUNCE);
                    }
                    Some(HostCommand::Retry) => {
                        stream_error = None;
                        if let Some(task) = active_stream.take() {
                            task.stop();
                        }
                        ensure_active_stream(
                            config,
                            &mut client,
                            &state,
                            &mut bootstrap_tickets,
                            &mut active_stream,
                            &mut stream_error,
                            &stream_sig_tx,
                        ).await;
                        publish_snapshot(
                            snapshot_tx,
                            &config.endpoint,
                            if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                            &state,
                            active_stream.as_ref(),
                            stream_error.as_ref(),
                            input_queue.is_stalled(),
                            frame_seq,
                        );
                    }
                }
            }

            sig = stream_sig_rx.recv() => {
                if let Some(sig) = sig {
                    match sig {
                        StreamSignal::BytesReady { block_id } => {
                            if active_stream.as_ref().is_some_and(|s| s.block_id == block_id) {
                                // Clear any stale error for this block once live bytes arrive.
                                if stream_error.as_ref().is_some_and(|(bid, _)| bid == &block_id) {
                                    stream_error = None;
                                }
                                // Arm frame publication only when bytes arrive (no 60 Hz idle wakeups).
                                next_frame_at.get_or_insert_with(|| Instant::now() + FRAME_BUDGET);
                            }
                        }
                        StreamSignal::Error { block_id, message } => {
                            if state.active_block_id.as_deref() == Some(block_id.as_str()) {
                                stream_error = Some((block_id, message));
                                publish_snapshot(
                                    snapshot_tx,
                                    &config.endpoint,
                                    if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                                    &state,
                                    active_stream.as_ref(),
                                    stream_error.as_ref(),
                                    input_queue.is_stalled(),
                                    frame_seq,
                                );
                            }
                        }
                        StreamSignal::NeedFreshTicket { session_id, block_id } => {
                            if let Some(task) = active_stream.as_ref()
                                && task.block_id == block_id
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
                                        stream_error = Some((block_id, msg));
                                        publish_snapshot(
                                            snapshot_tx,
                                            &config.endpoint,
                                            if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                                            &state,
                                            active_stream.as_ref(),
                                            stream_error.as_ref(),
                                            input_queue.is_stalled(),
                                            frame_seq,
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }

            _ = resize_sleep => {
                pending_resize_at = None;
                if let (
                    Some(ViewportSize {
                        cols,
                        rows,
                        cell_px,
                    }),
                    Some(target),
                ) = (*viewport_size, state.active_target())
                    && target.is_terminal
                    && target.owner.as_deref() == Some(state.client_id.as_str())
                    && cols > 0
                    && rows > 0
                {
                    let already = last_sent_resize.as_ref().is_some_and(|(bid, c, r)| {
                        bid == &target.block_id && *c == cols && *r == rows
                    });
                    if !already {
                        let mut req = TerminalResize::new(u64::from(cols), u64::from(rows));
                        let server_px = active_stream.as_ref().and_then(|s| {
                            s.shared
                                .borrow()
                                .stream
                                .as_ref()
                                .and_then(|ts| ts.last_resize_px)
                        });
                        let px = server_px.or_else(|| {
                            cell_px.and_then(|(w, h)| {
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
                        if call_timed(&mut client, req.on(&target.session_id, &target.block_id))
                            .await
                            .is_ok()
                        {
                            last_sent_resize = Some((target.block_id, cols, rows));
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
                        active_stream.as_ref(),
                        stream_error.as_ref(),
                        input_queue.is_stalled(),
                        frame_seq,
                    );
                }
            }

            _ = frame_sleep => {
                next_frame_at = None;
                let stall_changed = input_queue.poll_completions(Instant::now());

                let mut frame_updated = false;
                if let Some(task) = active_stream.as_ref() {
                    let mut shared = task.shared.borrow_mut();
                    if shared.dirty {
                        let held = shared
                            .stream
                            .as_mut()
                            .and_then(|s| s.render_held(Instant::now()).ok())
                            .unwrap_or(false);
                        if held {
                            // Re-check until SYNC_OUTPUT ends or hits its 1 s safety cap.
                            next_frame_at = Some(Instant::now() + FRAME_BUDGET);
                        } else {
                            let extracted = {
                                let StreamShared { stream, extractor, .. } = &mut *shared;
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
                    }
                }
                if frame_updated || stall_changed {
                    publish_snapshot(
                        snapshot_tx,
                        &config.endpoint,
                        if is_stale { ConnectionStatus::Stale } else { ConnectionStatus::Connected },
                        &state,
                        active_stream.as_ref(),
                        stream_error.as_ref(),
                        input_queue.is_stalled(),
                        frame_seq,
                    );
                }
            }
        }
    }
}

async fn request_ownership_and_size(client: &mut ControlClient, state: &mut HostState) {
    let Some(sid) = state.active_session_id.clone() else {
        return;
    };
    let block_ids = state.visible_terminal_block_ids();
    if block_ids.is_empty() {
        return;
    }
    let mut own_req = OwnBlock::new(&sid);
    own_req.block_ids = block_ids.into_iter().map(Some).collect();
    own_req.mode = Some("request".to_owned());
    if let Ok(reply) = call_timed(client, own_req).await {
        for b in reply.blocks {
            if let Some(bid) = b.block_id {
                state.update_block_owner(&sid, &bid, b.owner);
            }
        }
    }
    if let Some(target) = state.active_target()
        && target.is_terminal
        && let Ok(sz) =
            call_timed(client, TerminalSize::new().on(&target.session_id, &target.block_id)).await
    {
        state.update_block_owner(&target.session_id, &target.block_id, sz.owner);
    }
}

async fn claim_focus_and_ownership(
    client: &mut ControlClient,
    state: &mut HostState,
    target: &ActiveTarget,
) {
    state.pending_self_focus = Some(target.block_id.clone());
    let mut own = OwnBlock::new(&target.session_id);
    own.block_ids = vec![Some(target.block_id.clone())];
    own.mode = Some("take".to_owned());
    if let Ok(reply) = call_timed(client, own).await {
        for b in reply.blocks {
            if let Some(bid) = b.block_id {
                state.update_block_owner(&target.session_id, &bid, b.owner);
            }
        }
    }
    let _ = call_timed(client, FocusBlock::new(&target.session_id, &target.block_id)).await;
}

async fn handle_control_event(
    client: &mut ControlClient,
    state: &mut HostState,
    is_stale: &mut bool,
    ev: rexrs::Event,
) {
    match ev.name.as_str() {
        "client_prompt_requested" => {
            if let Some(call_id) = ev.payload["call_id"].as_str() {
                // Reply `not_supported` (NOT `cancelled: true`, which would cancel the prompt
                // on the user's other Rex devices/apps!).
                let mut reply = Reply::new(call_id);
                reply.error = Some(ReplyError::new(
                    "not_supported",
                    "rtui does not handle prompts yet",
                ));
                let _ = call_timed(client, reply).await;
            }
        }
        "client_prompt_ended" => {}
        "session_view_changed" => {
            if let Some(sid) = ev.session_id.as_deref()
                && state.attached_sessions.contains(sid)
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
            if let Some(sid) = ev
                .payload["session_id"]
                .as_str()
                .or(ev.session_id.as_deref())
            {
                state.remove_session(sid);
            }
            // If no attached session remains active, attach the first remaining session.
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
        "session_created" | "session_label_changed" => {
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
                    if state.attached_sessions.contains(&session_id) {
                        match call_with_seq_timed(client, SessionView::new(&session_id)).await {
                            Ok(reply) => {
                                state.apply_view(&session_id, reply.value, reply.seq);
                            }
                            Err(_) => recovered = false,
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
                DropRecovery::RefetchBlockValue { .. } | DropRecovery::Ignore => {}
            }
            if recovered {
                *is_stale = false;
            }
        }
        _ => {}
    }
}

async fn ensure_active_stream(
    config: &HostConfig,
    client: &mut ControlClient,
    state: &HostState,
    bootstrap_tickets: &mut HashMap<String, String>,
    active_stream: &mut Option<ActiveStreamTask>,
    stream_error: &mut Option<(String, String)>,
    stream_sig_tx: &mpsc::UnboundedSender<StreamSignal>,
) {
    let Some(target) = state.active_target() else {
        if let Some(old) = active_stream.take() {
            old.stop();
        }
        return;
    };
    if !target.is_terminal {
        if let Some(old) = active_stream.take() {
            old.stop();
        }
        return;
    }
    if active_stream
        .as_ref()
        .is_some_and(|s| s.block_id == target.block_id && s.session_id == target.session_id)
    {
        return;
    }

    if let Some(old) = active_stream.take() {
        old.stop();
    }

    let initial_ticket = match bootstrap_tickets.remove(&target.block_id) {
        Some(t) => t,
        None => {
            let mut req = DataConnect::new(&target.session_id, &target.block_id, "terminal");
            req.subprotocol = Some(TERMINAL_DATA_PROTOCOL.to_owned());
            match call_timed(client, req).await {
                Ok(resp) => resp.ticket,
                Err(err) => {
                    *stream_error = Some((
                        target.block_id,
                        format!("data.connect failed: {err:#}"),
                    ));
                    return;
                }
            }
        }
    };

    let extractor = match FrameExtractor::new() {
        Ok(e) => e,
        Err(err) => {
            *stream_error = Some((
                target.block_id,
                format!("RenderState init failed: {err:#}"),
            ));
            return;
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
    let session_id = target.session_id.clone();
    let block_id = target.block_id.clone();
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

    *active_stream = Some(ActiveStreamTask {
        block_id: target.block_id,
        session_id: target.session_id,
        shared,
        cancel_tx: Some(cancel_tx),
        abort: handle.abort_handle(),
        ticket_tx,
    });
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
    // Tickets are single-use: take on HELLO so an already-used ticket is never re-sent.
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

        // If we are not resuming and have no unused ticket, request a fresh one first.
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

        let mut socket =
            match transport::open_socket(&endpoint, "/api/data", TERMINAL_DATA_PROTOCOL, None).await
            {
                Ok(s) => s,
                Err(err) => {
                    let _ = sig_tx.send(StreamSignal::Error {
                        block_id: block_id.clone(),
                        message: format!("data connect failed: {err:#}"),
                    });
                    // Restore unused ticket if we never sent HELLO.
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
                    // Fresh HELLO yields a new snapshot; drop old frame so UI shows "Restoring".
                    guard.stream = Some(TerminalStream::new(w.nonce));
                    guard.last_published_frame = None;
                }
                // On RESUME with matching nonce, preserve the existing TerminalStream & ApcParser
                // so any partial APC across the disconnect boundary is not corrupted.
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
                // Fall back once to a fresh ticket (never tight-loop RESUME or REJECT).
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

        loop {
            tokio::select! {
                _ = &mut cancel_rx => {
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
                                    if guard.stream.as_ref().is_some_and(TerminalStream::is_ready) {
                                        guard.dirty = true;
                                        Ok(true)
                                    } else {
                                        Ok(false)
                                    }
                                }
                                Err(err) => Err(err),
                            }
                        };
                        match feed_res {
                            Ok(true) => {
                                let _ = sig_tx.send(StreamSignal::BytesReady {
                                    block_id: block_id.clone(),
                                });
                            }
                            Ok(false) => {}
                            Err(err) => {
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
                }
            }
        }
        tokio::select! {
            _ = &mut cancel_rx => return,
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    }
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
    active_stream: Option<&ActiveStreamTask>,
    stream_error: Option<&(String, String)>,
    input_stalled: bool,
    frame_seq: &mut u64,
) {
    *frame_seq += 1;
    let target = state.active_target();
    let owned_by_self = target
        .as_ref()
        .is_some_and(|t| t.owner.as_deref() == Some(state.client_id.as_str()));
    let frame = active_stream.and_then(|task| task.shared.borrow().last_published_frame.clone());
    let err_for_target = match (target.as_ref(), stream_error) {
        (Some(t), Some((bid, msg))) if bid == &t.block_id => Some(msg.clone()),
        _ => None,
    };
    let _ = snapshot_tx.send(HostSnapshot {
        endpoint: endpoint.to_owned(),
        status,
        target,
        active_session_label: state.active_session_label(),
        session_empty: state.active_session_is_empty(),
        frame,
        owned_by_self,
        stream_error: err_for_target,
        input_stalled,
        frame_seq: *frame_seq,
    });
}
