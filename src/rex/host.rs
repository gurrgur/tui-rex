use crate::rex::{
    input_queue::InputQueue,
    state::{ActiveTarget, DropRecovery, HostState, TERMINAL_CREATOR, classify_event_dropped},
    terminal::{Frame, FrameExtractor, TerminalStream, install_thread_local_kitty_decoder},
    transport::{self, ControlClient},
    wire::{self, DataClosed, HandshakeRejected, TERMINAL_DATA_PROTOCOL, Welcome},
};
use anyhow::Context;
use rexrs::api::{
    BlockMethod, Layout,
    client::Reply,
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
    thread,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, watch},
    task::LocalSet,
};

const FRAME_BUDGET: Duration = Duration::from_millis(16);
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(20);
const MAX_BACKOFF: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionStatus {
    Connecting,
    Connected,
    Stale,
    Reconnecting(String),
    NoServer(String),
}

/// Owned snapshot delivered from the per-host `LocalSet` thread to the Render OS thread over a
/// latest-wins watch channel.
#[derive(Clone, Debug)]
pub struct HostSnapshot {
    pub endpoint: String,
    pub status: ConnectionStatus,
    pub target: Option<ActiveTarget>,
    pub frame: Option<Frame>,
    pub owned_by_self: bool,
    pub stream_error: Option<String>,
    pub input_stalled: bool,
    pub pending_prompts: usize,
    pub frame_seq: u64,
}

impl HostSnapshot {
    pub fn initial(endpoint: String) -> Self {
        Self {
            endpoint,
            status: ConnectionStatus::Connecting,
            target: None,
            frame: None,
            owned_by_self: false,
            stream_error: None,
            input_stalled: false,
            pending_prompts: 0,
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

    pub fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(HostCommand::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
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
    stream_error: Option<String>,
    last_published_frame: Option<Frame>,
}

enum StreamSignal {
    BytesReady,
    Error(String),
    NeedFreshTicket {
        session_id: String,
        block_id: String,
    },
}

struct ActiveStreamTask {
    block_id: String,
    session_id: String,
    shared: Rc<RefCell<StreamShared>>,
    abort: tokio::task::AbortHandle,
    ticket_tx: mpsc::UnboundedSender<String>,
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
            // Wait for explicit Retry or Shutdown rather than busy-spinning without a server.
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

        // Exponential backoff sleep, interruptible by Shutdown or Retry.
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
    let (stream_sig_tx, mut stream_sig_rx) = mpsc::unbounded_channel::<StreamSignal>();
    let mut last_sent_resize: Option<(String, u16, u16)> = None;
    let mut pending_resize_at: Option<Instant> = None;
    let mut pending_prompts: HashMap<String, ()> = HashMap::new();

    // 1. Bootstrap control connection with event_scope = "all" and terminal data_tickets.
    let mut ticket_req = BootstrapDataTicket::new(TERMINAL_CREATOR, "terminal");
    ticket_req.subprotocol = Some(TERMINAL_DATA_PROTOCOL.to_owned());

    let mut boot_req = Bootstrap::new("all");
    if let Some(pref) = config.preferred_session.as_deref() {
        // Check if caller passed an exact session ID; otherwise let bootstrap select and then match label.
        if pref.starts_with("session:") {
            boot_req.attach_session_ids = Some(vec![pref.to_owned()]);
        }
    }
    boot_req.data_tickets = vec![ticket_req];

    let boot_reply = match client.call_with_seq(boot_req).await {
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

    // Match preferred session by label if provided and not yet attached.
    if let Some(pref) = config.preferred_session.as_deref()
        && let Some(matched) = state.sessions.iter().find(|s| {
            s.session_id == pref || s.label == pref
        })
    {
        let sid = matched.session_id.clone();
        if !state.attached_sessions.contains(&sid)
            && let Ok(reply) = client.call_with_seq(Attach::new(&sid)).await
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
        if let Ok(created) = client.call(create).await {
            let sid = created.session_id;
            if let Ok(reply) = client.call_with_seq(Attach::new(&sid)).await {
                state.attached_sessions.insert(sid.clone());
                state.apply_view(&sid, reply.value.view, reply.seq);
                state.active_session_id = Some(sid);
                state.reconcile_selection();
            }
        }
    }

    // Request ownership of visible terminal blocks without stealing from another active client.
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
        &stream_sig_tx,
    )
    .await;

    publish_snapshot(
        snapshot_tx,
        &config.endpoint,
        ConnectionStatus::Connected,
        &state,
        active_stream.as_ref(),
        input_queue.is_stalled(),
        pending_prompts.len(),
        frame_seq,
    );

    let mut frame_tick = tokio::time::interval(FRAME_BUDGET);
    frame_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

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

        tokio::select! {
            event_res = client.next_event() => {
                match event_res {
                    Ok(ev) => {
                        let status = handle_control_event(
                            &mut client,
                            &mut state,
                            &mut pending_prompts,
                            ev,
                        ).await;
                        ensure_active_stream(
                            config,
                            &mut client,
                            &state,
                            &mut bootstrap_tickets,
                            &mut active_stream,
                            &stream_sig_tx,
                        ).await;
                        if viewport_size.is_some() {
                            pending_resize_at.get_or_insert_with(Instant::now);
                        }
                        publish_snapshot(
                            snapshot_tx,
                            &config.endpoint,
                            status,
                            &state,
                            active_stream.as_ref(),
                            input_queue.is_stalled(),
                            pending_prompts.len(),
                            frame_seq,
                        );
                    }
                    Err(err) => {
                        if let Some(task) = active_stream.take() {
                            task.abort.abort();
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
                            task.abort.abort();
                        }
                        let _ = client.close().await;
                        return true;
                    }
                    Some(HostCommand::Key(key_payload)) => {
                        if let Some(target) = state.active_target()
                            && target.is_terminal
                        {
                            // Explicit user typing claims ownership + server focus if not yet owned.
                            if target.owner.as_deref() != Some(state.client_id.as_str()) {
                                claim_focus_and_ownership(&mut client, &mut state, &target).await;
                                if viewport_size.is_some() {
                                    pending_resize_at = Some(Instant::now());
                                }
                            }
                            if input_queue.can_accept() {
                                let payload = json!({
                                    "session_id": target.session_id,
                                    "block_id": target.block_id,
                                    "key": key_payload,
                                });
                                match client.transport().detach("client.key", payload).await {
                                    Ok(rx) => {
                                        input_queue.push(rx, Instant::now());
                                    }
                                    Err(_) => {
                                        if let Some(task) = active_stream.take() {
                                            task.abort.abort();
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
                            && input_queue.can_accept()
                        {
                            if target.owner.as_deref() != Some(state.client_id.as_str()) {
                                claim_focus_and_ownership(&mut client, &mut state, &target).await;
                            }
                            let payload = json!({
                                "session_id": target.session_id,
                                "block_id": target.block_id,
                                "event": {
                                    "type": "paste",
                                    "payload": { "text": text }
                                }
                            });
                            if let Ok(rx) = client.transport().detach("block.event", payload).await {
                                input_queue.push(rx, Instant::now());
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
                        if let Some(task) = active_stream.take() {
                            task.abort.abort();
                        }
                        ensure_active_stream(
                            config,
                            &mut client,
                            &state,
                            &mut bootstrap_tickets,
                            &mut active_stream,
                            &stream_sig_tx,
                        ).await;
                    }
                }
            }

            sig = stream_sig_rx.recv() => {
                if let Some(sig) = sig {
                    match sig {
                        StreamSignal::BytesReady => {
                            // Coalesced by frame_tick (max 60 fps).
                        }
                        StreamSignal::Error(msg) => {
                            if let Some(task) = active_stream.as_ref() {
                                task.shared.borrow_mut().stream_error = Some(msg);
                            }
                            publish_snapshot(
                                snapshot_tx,
                                &config.endpoint,
                                ConnectionStatus::Connected,
                                &state,
                                active_stream.as_ref(),
                                input_queue.is_stalled(),
                                pending_prompts.len(),
                                frame_seq,
                            );
                        }
                        StreamSignal::NeedFreshTicket { session_id, block_id } => {
                            if let Some(task) = active_stream.as_ref()
                                && task.block_id == block_id
                                && task.session_id == session_id
                            {
                                let mut req = DataConnect::new(&session_id, &block_id, "terminal");
                                req.subprotocol = Some(TERMINAL_DATA_PROTOCOL.to_owned());
                                if let Ok(reply) = client.call(req).await {
                                    let _ = task.ticket_tx.send(reply.ticket);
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
                        // Prefer server-known cell pixel size; send both-or-neither in 1..=65535.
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
                        if client
                            .call(req.on(&target.session_id, &target.block_id))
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
                        ConnectionStatus::Connected,
                        &state,
                        active_stream.as_ref(),
                        input_queue.is_stalled(),
                        pending_prompts.len(),
                        frame_seq,
                    );
                }
            }

            _ = frame_tick.tick() => {
                let was_stalled = input_queue.is_stalled();
                input_queue.poll_completions(Instant::now());
                let stall_changed = was_stalled != input_queue.is_stalled();

                let mut frame_updated = false;
                if let Some(task) = active_stream.as_ref() {
                    let mut shared = task.shared.borrow_mut();
                    if shared.dirty {
                        let held = shared
                            .stream
                            .as_mut()
                            .and_then(|s| s.render_held(Instant::now()).ok())
                            .unwrap_or(false);
                        if !held {
                            let extracted = {
                                let StreamShared { stream, extractor, .. } = &mut *shared;
                                stream
                                    .as_ref()
                                    .and_then(|s| extractor.extract(s).ok().flatten())
                            };
                            if let Some(frame) = extracted {
                                shared.last_published_frame = Some(frame);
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
                        ConnectionStatus::Connected,
                        &state,
                        active_stream.as_ref(),
                        input_queue.is_stalled(),
                        pending_prompts.len(),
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
    if let Ok(reply) = client.call(own_req).await {
        for b in reply.blocks {
            if let Some(bid) = b.block_id {
                state.update_block_owner(&sid, &bid, b.owner);
            }
        }
    }
    // Re-read authoritative owner from terminal.size for the active block.
    if let Some(target) = state.active_target()
        && target.is_terminal
        && let Ok(sz) = client
            .call(TerminalSize::new().on(&target.session_id, &target.block_id))
            .await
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
    if let Ok(reply) = client.call(own).await {
        for b in reply.blocks {
            if let Some(bid) = b.block_id {
                state.update_block_owner(&target.session_id, &bid, b.owner);
            }
        }
    }
    let _ = client
        .call(FocusBlock::new(&target.session_id, &target.block_id))
        .await;
}

async fn handle_control_event(
    client: &mut ControlClient,
    state: &mut HostState,
    pending_prompts: &mut HashMap<String, ()>,
    ev: rexrs::Event,
) -> ConnectionStatus {
    match ev.name.as_str() {
        "client_prompt_requested" => {
            if let Some(call_id) = ev.payload["call_id"].as_str() {
                pending_prompts.insert(call_id.to_owned(), ());
                // Phase 1 mandatory handler: cancel cleanly so server actions never wait on rtui.
                let mut reply = Reply::new(call_id);
                reply.result = Some(json!({ "cancelled": true }));
                let _ = client.call(reply).await;
                pending_prompts.remove(call_id);
            }
        }
        "client_prompt_ended" => {
            if let Some(call_id) = ev.payload["call_id"].as_str() {
                pending_prompts.remove(call_id);
            }
        }
        "session_view_changed" => {
            if let Some(sid) = ev.session_id.as_deref()
                && state.attached_sessions.contains(sid)
                && state.seq_floors.accept_layout_event(sid, ev.seq)
            {
                let rev = ev.payload["revision"].as_u64().unwrap_or(u64::MAX);
                let current_rev = state.views.get(sid).map_or(0, |v| v.revision);
                if rev > current_rev
                    && let Ok(reply) = client.call_with_seq(SessionView::new(sid)).await
                {
                    state.apply_view(sid, reply.value, reply.seq);
                }
            }
        }
        "block_owner_changed" => {
            if let (Some(sid), Some(bid)) = (
                ev.session_id.as_deref(),
                ev.payload["block_id"].as_str(),
            ) {
                let owner = ev.payload["owner"].as_str().map(str::to_owned);
                state.update_block_owner(sid, bid, owner);
            }
        }
        "active_window_changed" => {
            // Decoupled local view: ignore other clients' window switches; clear echo suppression.
            state.pending_self_focus = None;
        }
        "session_created" | "session_destroyed" | "session_label_changed" => {
            if let Ok(list) = client.call(SessionList::new()).await {
                state.sessions = list.sessions;
                state.reconcile_selection();
            }
        }
        "event_dropped" => {
            match classify_event_dropped(ev.session_id.as_deref(), &ev.payload) {
                DropRecovery::RefetchView { session_id } => {
                    if state.attached_sessions.contains(&session_id)
                        && let Ok(reply) = client.call_with_seq(SessionView::new(&session_id)).await
                    {
                        state.apply_view(&session_id, reply.value, reply.seq);
                    }
                }
                DropRecovery::RefetchSessionList => {
                    if let Ok(list) = client.call(SessionList::new()).await {
                        state.sessions = list.sessions;
                        state.reconcile_selection();
                    }
                }
                DropRecovery::RefetchBlockValue { .. } | DropRecovery::Ignore => {}
            }
            return ConnectionStatus::Stale;
        }
        _ => {}
    }
    ConnectionStatus::Connected
}

async fn ensure_active_stream(
    config: &HostConfig,
    client: &mut ControlClient,
    state: &HostState,
    bootstrap_tickets: &mut HashMap<String, String>,
    active_stream: &mut Option<ActiveStreamTask>,
    stream_sig_tx: &mpsc::UnboundedSender<StreamSignal>,
) {
    let Some(target) = state.active_target() else {
        if let Some(old) = active_stream.take() {
            old.abort.abort();
        }
        return;
    };
    if !target.is_terminal {
        if let Some(old) = active_stream.take() {
            old.abort.abort();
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
        old.abort.abort();
    }

    let initial_ticket = match bootstrap_tickets.remove(&target.block_id) {
        Some(t) => t,
        None => {
            let mut req = DataConnect::new(&target.session_id, &target.block_id, "terminal");
            req.subprotocol = Some(TERMINAL_DATA_PROTOCOL.to_owned());
            match client.call(req).await {
                Ok(resp) => resp.ticket,
                Err(err) => {
                    let _ = stream_sig_tx.send(StreamSignal::Error(format!(
                        "data.connect failed: {err:#}"
                    )));
                    return;
                }
            }
        }
    };

    let extractor = match FrameExtractor::new() {
        Ok(e) => e,
        Err(err) => {
            let _ = stream_sig_tx.send(StreamSignal::Error(format!(
                "RenderState init failed: {err:#}"
            )));
            return;
        }
    };

    let shared = Rc::new(RefCell::new(StreamShared {
        stream: None,
        extractor,
        dirty: false,
        stream_error: None,
        last_published_frame: None,
    }));

    let (ticket_tx, ticket_rx) = mpsc::unbounded_channel();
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
            shared_clone,
            sig_tx,
        )
        .await;
    });

    *active_stream = Some(ActiveStreamTask {
        block_id: target.block_id,
        session_id: target.session_id,
        shared,
        abort: handle.abort_handle(),
        ticket_tx,
    });
}

async fn run_block_stream(
    endpoint: String,
    session_id: String,
    block_id: String,
    mut ticket: String,
    mut ticket_rx: mpsc::UnboundedReceiver<String>,
    shared: Rc<RefCell<StreamShared>>,
    sig_tx: mpsc::UnboundedSender<StreamSignal>,
) {
    let mut resume_state: Option<(Welcome, Instant)> = None;

    loop {
        let mut socket =
            match transport::open_socket(&endpoint, "/api/data", TERMINAL_DATA_PROTOCOL, None).await
            {
                Ok(s) => s,
                Err(err) => {
                    let _ = sig_tx.send(StreamSignal::Error(format!("data connect failed: {err:#}")));
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };

        let mut try_resume = false;
        if let Some((welcome, dropped_at)) = resume_state {
            let within = dropped_at.elapsed() < Duration::from_millis(u64::from(welcome.retention_ms));
            let has_terminal = shared
                .borrow()
                .stream
                .as_ref()
                .is_some_and(TerminalStream::is_ready);
            if within && has_terminal {
                try_resume = true;
            }
        }

        let welcome_res = if try_resume {
            let (prev_welcome, _) = resume_state.unwrap();
            let offset = shared
                .borrow()
                .stream
                .as_ref()
                .map_or(0, |s| s.received_bytes);
            wire::resume(&mut socket, &prev_welcome.token, offset).await
        } else {
            wire::handshake(&mut socket, &ticket).await
        };

        let welcome = match welcome_res {
            Ok(w) => {
                let mut guard = shared.borrow_mut();
                guard.stream_error = None;
                if try_resume {
                    if let Some(s) = guard.stream.as_mut() {
                        s.reset_for_resume(w.nonce);
                    }
                } else {
                    guard.stream = Some(TerminalStream::new(w.nonce));
                }
                w
            }
            Err(err) => {
                if let Some(rej) = err.downcast_ref::<HandshakeRejected>()
                    && !rej.can_retry_with_fresh_ticket()
                {
                    let _ = sig_tx.send(StreamSignal::Error(rej.to_string()));
                    return;
                }
                // Fall back once to a fresh ticket (never tight-loop RESUME).
                resume_state = None;
                let _ = sig_tx.send(StreamSignal::NeedFreshTicket {
                    session_id: session_id.clone(),
                    block_id: block_id.clone(),
                });
                let Some(fresh) = ticket_rx.recv().await else {
                    return;
                };
                ticket = fresh;
                continue;
            }
        };

        loop {
            match wire::next_binary(&mut socket).await {
                Ok(bytes) => {
                    let mut guard = shared.borrow_mut();
                    let res = guard
                        .stream
                        .as_mut()
                        .context("stream missing after handshake")
                        .and_then(|s| s.feed(&bytes));
                    if let Err(err) = res {
                        guard.stream_error = Some(format!("terminal decode error: {err:#}"));
                        drop(guard);
                        let _ = sig_tx.send(StreamSignal::Error(format!(
                            "terminal decode error: {err:#}"
                        )));
                        return;
                    }
                    if guard.stream.as_ref().is_some_and(TerminalStream::is_ready) {
                        guard.dirty = true;
                        let _ = sig_tx.send(StreamSignal::BytesReady);
                    }
                }
                Err(err) => {
                    if let Some(closed) = err.downcast_ref::<DataClosed>()
                        && closed.is_terminal_ref_error()
                    {
                        let _ = sig_tx.send(StreamSignal::Error(format!(
                            "block has no terminal stream: {closed}"
                        )));
                        return;
                    }
                    resume_state = Some((welcome, Instant::now()));
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_snapshot(
    snapshot_tx: &watch::Sender<HostSnapshot>,
    endpoint: &str,
    status: ConnectionStatus,
    state: &HostState,
    active_stream: Option<&ActiveStreamTask>,
    input_stalled: bool,
    pending_prompts: usize,
    frame_seq: &mut u64,
) {
    *frame_seq += 1;
    let target = state.active_target();
    let owned_by_self = target
        .as_ref()
        .is_some_and(|t| t.owner.as_deref() == Some(state.client_id.as_str()));
    let (frame, stream_error) = match active_stream {
        Some(task) => {
            let shared = task.shared.borrow();
            (
                shared.last_published_frame.clone(),
                shared.stream_error.clone(),
            )
        }
        None => (None, None),
    };
    let _ = snapshot_tx.send(HostSnapshot {
        endpoint: endpoint.to_owned(),
        status,
        target,
        frame,
        owned_by_self,
        stream_error,
        input_stalled,
        pending_prompts,
        frame_seq: *frame_seq,
    });
}
