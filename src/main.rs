mod live;

use anyhow::Result;
use clap::Parser;
use crossterm::event::{Event, EventStream};
use futures_util::StreamExt;
use live::LiveSettings;
use std::{collections::HashMap, io::Write, path::PathBuf, sync::Arc, time::Duration};
use tokio::sync::mpsc;
use tui_rex::{
    commands::{Command, set_chord_labels},
    config::{Config, detect_truecolor},
    input::keymap::Keymap,
    input::{
        keys::{InputAction, InputRouter},
        mouse::{MouseController, MouseOutcome},
    },
    rex::{
        host::{HostCommand, HostConfig, HostSettings, HostSnapshot},
        manager::HostManager,
        transport::resolve_endpoint,
    },
    state_store::UiStateStore,
    ui::{
        kitty_gfx::ImageProtocol,
        layout::{ChromeLayoutConfig, PaneHeaderMode, find_neighbor_block},
        theme::{Theme, set_theme},
        thread::{
            RenderMailbox, RenderThread, TerminalGuard, query_cell_px, restore_outer_terminal,
        },
    },
};

type ViewportUpdate = (HashMap<String, (u16, u16)>, Option<(u16, u16)>);

#[derive(Debug, Parser)]
#[command(name = "tui-rex", version, about = "Herdr-like TUI client for Rex")]
struct Cli {
    /// Rex server endpoint (unix://..., ws://..., wss://...) or "local"
    #[arg(short = 'S', long)]
    server: Option<String>,

    /// Preferred Rex session ID or label to attach
    #[arg(short = 's', long)]
    session: Option<String>,

    /// Explicit config file path
    #[arg(short = 'c', long)]
    config: Option<PathBuf>,

    /// Print effective configuration as TOML and exit
    #[arg(long)]
    print_config: bool,

    /// List the command IDs that `[keys]` can bind, with their current shortcuts, and exit
    #[arg(long)]
    list_commands: bool,

    /// Validate configuration and exit
    #[arg(long)]
    check: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let loaded = Config::load(cli.config.as_deref());
    if cli.list_commands {
        // Must work with a broken `[keys]`: this is where to look up the right command ID.
        let keymap = match loaded.and_then(|(cfg, _)| cfg.keymap()) {
            Ok((keymap, _)) => keymap,
            Err(err) => {
                eprintln!("warning: showing default shortcuts: {err:#}");
                Keymap::defaults()
            }
        };
        let mut out = String::new();
        for &cmd in Command::ALL {
            let spec = cmd.spec();
            let chords = keymap.chords(cmd).join(", ");
            let line = format!("{:<22} {:<34} {chords}", spec.id, spec.title);
            out.push_str(line.trim_end());
            out.push('\n');
        }
        // A closed pipe (`| head`) is not an error.
        let _ = std::io::stdout().write_all(out.as_bytes());
        return Ok(());
    }
    let (cfg, mut warnings) = loaded?;
    let (mut keymap, keymap_warnings) = cfg.keymap()?;
    warnings.extend(keymap_warnings);
    if cli.check {
        resolve_endpoint(cli.server.as_deref(), &cfg.connection.default_server)?;
        for w in &warnings {
            println!("warning: {w}");
        }
        println!("config ok ({} warnings)", warnings.len());
        return Ok(());
    }
    if cli.print_config {
        print!("{}", toml::to_string_pretty(&cfg)?);
        return Ok(());
    }

    let mut persisted = UiStateStore::load_default();
    let endpoint = resolve_endpoint(cli.server.as_deref(), &cfg.connection.default_server)?;
    let config_path = cli.config.clone().or_else(Config::default_path);
    let truecolor = detect_truecolor();
    let host_name = hostname_label();
    let client_label = format!("tui-rex@{host_name}");

    // Restore last session/window from state.json when targeting the same endpoint and no --session was passed.
    let same_endpoint = persisted.last_endpoint.as_deref() == Some(endpoint.as_str());
    let session_requested = cli.session.is_some();
    let preferred_session = cli.session.or_else(|| {
        if same_endpoint {
            persisted.last_session_id.clone()
        } else {
            None
        }
    });
    let preferred_window = if same_endpoint && preferred_session.is_some() {
        persisted.last_window_id.clone()
    } else {
        None
    };

    let mut chrome = ChromeLayoutConfig {
        sidebar_visible: persisted.sidebar_visible.unwrap_or(cfg.ui.sidebar_visible),
        sidebar_width: persisted.sidebar_width.unwrap_or(cfg.ui.sidebar_width),
        sidebar_auto_collapse_cols: cfg.ui.sidebar_auto_collapse_cols,
        pane_headers: PaneHeaderMode::parse(&cfg.ui.pane_headers),
        pane_scrollbars: cfg.ui.pane_scrollbars,
        agents_collapsed: persisted.agents_collapsed.unwrap_or(false),
    };

    let mut guard = TerminalGuard::enter(cfg.ui.mouse_capture)?;
    set_theme(Theme::from_config(
        &cfg.theme,
        truecolor,
        guard.caps().background,
    )?);
    if !guard.kitty_enhanced() && keymap.retain_legacy_safe() > 0 {
        warnings.push(
            "ctrl+shift letter shortcuts off (no kitty keyboard protocol); alt+shift+p for commands"
                .to_owned(),
        );
    }
    set_chord_labels(keymap.labels());
    let shortcut_specs = keymap.chord_specs();
    let mut live = LiveSettings {
        path: config_path,
        truecolor,
        host: HostSettings::new(&cfg),
        host_name,
        client_label,
        server_flag: cli.server,
        endpoint,
        attempt: None,
        unsaved: Vec::new(),
        cfg,
    };
    live.update_hosts(&guard);
    let mut manager = HostManager::spawn(
        HostConfig {
            host_id: "local".to_owned(),
            host_label: live.host_label(),
            endpoint: live.endpoint.clone(),
            autostart: true,
            discover_hosts: true,
            passive: false,
            preferred_session,
            session_requested,
            preferred_window,
            shortcut_specs,
            startup_notice: (!warnings.is_empty()).then(|| warnings.join(" · ")),
            settings: Arc::clone(&live.host),
            client_label: live.client_label.clone(),
        },
        persisted.last_host_id.clone(),
    );

    let settings = live.render(&guard);
    guard.set_kitty_graphics_active(settings.image_protocol == ImageProtocol::Kitty);

    let (vp_tx, vp_rx) = mpsc::unbounded_channel::<ViewportUpdate>();
    let mut render = RenderThread::spawn(
        manager.latest(),
        chrome,
        settings,
        truecolor,
        move |rects| {
            let _ = vp_tx.send((rects, query_cell_px()));
        },
    )?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let res = rt.block_on(run_input_loop(
        &mut guard,
        &mut manager,
        vp_rx,
        render.mailbox(),
        keymap,
        &mut live,
        &mut chrome,
    ));

    // Persist last viewed endpoint / host / session / window / sidebar state without triggering
    // new host discovery during shutdown (`latest_readonly`). Only persist session/window IDs when
    // viewing the primary host so a remote host's IDs are never fed into primary bootstrap.
    let final_snap = manager.latest_readonly();
    let endpoint = live.endpoint;
    let endpoint_changed = persisted.last_endpoint.as_deref() != Some(endpoint.as_str());
    persisted.last_endpoint = Some(endpoint);
    persisted.last_host_id = Some(manager.active_host_id().to_owned());
    if manager.is_primary_active() {
        if let Some(target) = final_snap.target.as_ref() {
            persisted.last_session_id = Some(target.session_id.clone());
            persisted.last_window_id = Some(target.window_id.clone());
        } else if let Some(active) = final_snap.sessions.iter().find(|s| s.active) {
            persisted.last_session_id = Some(active.session_id.clone());
            persisted.last_window_id = None;
        } else if endpoint_changed {
            persisted.last_session_id = None;
            persisted.last_window_id = None;
        }
    } else if endpoint_changed {
        persisted.last_session_id = None;
        persisted.last_window_id = None;
    }
    persisted.sidebar_visible = Some(chrome.sidebar_visible);
    persisted.sidebar_width = Some(chrome.sidebar_width);
    persisted.agents_collapsed = Some(chrome.agents_collapsed);
    persisted.save_default();

    // Stop rendering and restore outer terminal BEFORE joining host threads.
    render.shutdown();
    drop(guard);
    manager.shutdown_with_timeout(Duration::from_secs(1));
    res
}

#[allow(clippy::too_many_arguments)]
async fn run_input_loop(
    guard: &mut TerminalGuard,
    manager: &mut HostManager,
    mut vp_rx: mpsc::UnboundedReceiver<ViewportUpdate>,
    mailbox: RenderMailbox,
    keymap: Keymap,
    live: &mut LiveSettings,
    chrome: &mut ChromeLayoutConfig,
) -> Result<()> {
    let mut current_snap = manager.latest();
    let mut events = EventStream::new();
    let close_confirm = live.cfg.ui.close_confirm.clone();
    let mut router = InputRouter::new(close_confirm, guard.kitty_enhanced()).with_keymap(keymap);
    router.set_settings(live.context(guard));
    let mut mouse = MouseController::default();
    let mut preview: Option<(String, String, String)> = None;
    let mut overlay_open = false;

    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    let mut sigtstp =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(libc::SIGTSTP))?;
    let mut sigcont =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(libc::SIGCONT))?;

    loop {
        let mut server_changed = false;
        tokio::select! {
            result = live.attempt_result() => {
                server_changed = live.finish_attempt(result, &mut router, guard, manager);
                mailbox.set_mode(router.mode().clone());
            }
            snap_opt = manager.next_snapshot() => {
                let Some(snap) = snap_opt else {
                    break;
                };
                apply_snapshot(&snap, &mut router, &mut mouse, manager, &mailbox);
                current_snap = snap;
            }
            vp_opt = vp_rx.recv() => {
                if let Some((rects, cell_px)) = vp_opt {
                    manager.set_pane_viewports(rects, cell_px);
                }
            }
            () = drag_tick(mouse.deadline()) => {
                mouse.tick(std::time::Instant::now());
                flush_pointer(&mut mouse, &mailbox);
            }
            ev = events.next() => {
                let Some(Ok(ev)) = ev else {
                    break;
                };
                if handle_crossterm_event(ev, &mut router, &mut mouse, chrome, manager, &mailbox, &mut current_snap) {
                    break;
                }
            }
            _ = sigint.recv() => break,
            _ = sigterm.recv() => break,
            _ = sighup.recv() => break,
            _ = sigtstp.recv() => {
                mouse.cancel_drag();
                flush_pointer(&mut mouse, &mailbox);
                mailbox.pause_and_wait();
                restore_outer_terminal();
                unsafe {
                    libc::raise(libc::SIGSTOP);
                }
            }
            _ = sigcont.recv() => {
                let _ = guard.resume_after_sigcont();
                mailbox.resume();
            }
        }

        if let Some(request) = router.take_settings_request() {
            server_changed = live.handle(request, &mut router, guard, &mailbox, chrome, manager);
            mailbox.set_mode(router.mode().clone());
        }
        if live.attempt.is_some() && router.settings_dialog().is_none() {
            // Closing the dialog calls the switch off.
            live.attempt = None;
        }
        if server_changed {
            current_snap = manager.latest();
            apply_snapshot(&current_snap, &mut router, &mut mouse, manager, &mailbox);
            preview = None;
        }

        if std::mem::replace(&mut overlay_open, router.mode().is_overlay()) && !overlay_open {
            mouse.overlay_closed();
            flush_pointer(&mut mouse, &mailbox);
        }

        let wanted = router.wanted_preview(&current_snap);
        if wanted != preview {
            if let Some((host, ..)) = &preview
                && wanted.as_ref().is_none_or(|(h, ..)| h != host)
            {
                manager.send_to(host, HostCommand::Preview(None));
            }
            if let Some((host, session, block)) = wanted.clone() {
                manager.send_to(&host, HostCommand::Preview(Some((session, block))));
            }
            preview = wanted;
        }
    }
    Ok(())
}

fn apply_snapshot(
    snap: &HostSnapshot,
    router: &mut InputRouter,
    mouse: &mut MouseController,
    manager: &HostManager,
    mailbox: &RenderMailbox,
) {
    mouse.on_snapshot(snap);
    if let Some(cmds) = router.check_copy_screen_epoch(snap) {
        mouse.cancel_drag();
        mailbox.set_mode(router.mode().clone());
        for cmd in cmds {
            manager.send_active(cmd);
        }
    }
    if router.sync_copy_search_cursor(snap) {
        mailbox.set_mode(router.mode().clone());
    }
    if router.sync_rex_prompt(snap) {
        mailbox.set_mode(router.mode().clone());
    }
    flush_pointer(mouse, mailbox);
    mailbox.push_snapshot(snap.clone());
}

/// Send changed hover/drag feedback to the render thread.
fn flush_pointer(mouse: &mut MouseController, mailbox: &RenderMailbox) {
    if let Some(pointer) = mouse.take_pointer() {
        mailbox.set_pointer(pointer);
    }
}

/// Returns `true` when the user requested clean detach.
fn handle_crossterm_event(
    ev: Event,
    router: &mut InputRouter,
    mouse: &mut MouseController,
    chrome: &mut ChromeLayoutConfig,
    manager: &mut HostManager,
    mailbox: &RenderMailbox,
    current_snap: &mut HostSnapshot,
) -> bool {
    match ev {
        // Esc cancels a tab/session/pane drag instead of reaching the pane.
        // Any key during a tab/session/pane drag cancels it; Esc is consumed.
        Event::Key(key) if mouse.is_dragging() && key.code == crossterm::event::KeyCode::Esc => {
            mouse.cancel_drag();
            flush_pointer(mouse, mailbox);
        }
        Event::Key(key) => {
            if mouse.is_dragging() {
                mouse.cancel_drag();
            }
            flush_pointer(mouse, mailbox);
            router.sync_overlay_scroll(mailbox.overlay_scroll());
            let action = router.handle_key(key, current_snap.no_workspace(), current_snap);
            if dispatch_action(action, router, chrome, manager, mailbox, current_snap) {
                return true;
            }
        }
        Event::Mouse(me) => {
            let layout = mailbox.last_layout();
            router.sync_overlay_scroll(layout.overlay_scroll);
            match mouse.handle_mouse(me, &layout, current_snap, router) {
                MouseOutcome::None => {}
                MouseOutcome::ResizeSidebar(new_w) => {
                    chrome.sidebar_width = new_w;
                    mailbox.set_chrome(*chrome);
                }
                MouseOutcome::Actions(actions) => {
                    for act in actions {
                        if dispatch_action(act, router, chrome, manager, mailbox, current_snap) {
                            return true;
                        }
                    }
                }
            }
            flush_pointer(mouse, mailbox);
        }
        Event::Paste(text) => {
            let act = router.handle_paste(&text);
            if dispatch_action(act, router, chrome, manager, mailbox, current_snap) {
                return true;
            }
        }
        Event::Resize(_, _) => {
            mouse.cancel_drag();
            flush_pointer(mouse, mailbox);
            mailbox.request_full_repaint();
        }
        _ => {}
    }
    false
}

fn dispatch_action(
    action: InputAction,
    router: &InputRouter,
    chrome: &mut ChromeLayoutConfig,
    manager: &mut HostManager,
    mailbox: &RenderMailbox,
    current_snap: &mut HostSnapshot,
) -> bool {
    mailbox.set_mode(router.mode().clone());
    match action {
        InputAction::None | InputAction::ModeChanged => {}
        InputAction::SendKey(payload) => manager.send_active(HostCommand::Key(payload)),
        InputAction::ToggleAgents => {
            chrome.agents_collapsed = !chrome.agents_collapsed;
            mailbox.set_chrome(*chrome);
        }
        InputAction::ToggleSidebar => {
            chrome.sidebar_visible = !chrome.sidebar_visible;
            mailbox.set_chrome(*chrome);
        }
        InputAction::SelectHostSession {
            host_id,
            session_id,
        } => {
            *current_snap = manager.select_host_session(&host_id, session_id);
            mailbox.push_snapshot(current_snap.clone());
        }
        InputAction::ToggleHostCollapse(host_id) => {
            *current_snap = manager.toggle_host_collapse(&host_id);
            mailbox.push_snapshot(current_snap.clone());
        }
        InputAction::JumpToHost {
            host_id,
            session_id,
            window_id,
            block_id,
        } => {
            *current_snap = manager.jump_to(Some(&host_id), session_id, window_id, block_id);
            mailbox.push_snapshot(current_snap.clone());
        }
        InputAction::JumpNextAttention => {
            *current_snap = manager.jump_next_attention();
            mailbox.push_snapshot(current_snap.clone());
        }
        InputAction::HydrateAllForGoto => {
            manager.hydrate_all_hosts_for_goto();
        }
        InputAction::Host(cmd) => manager.send_active(cmd),
        InputAction::HostTo { host_id, cmd } => manager.send_to(&host_id, cmd),
        InputAction::ReturnToPrimaryHost => {
            *current_snap = manager.select_primary_host();
            mailbox.push_snapshot(current_snap.clone());
        }
        InputAction::Batch(actions) => {
            for act in actions {
                if dispatch_action(act, router, chrome, manager, mailbox, current_snap) {
                    return true;
                }
            }
        }
        InputAction::FocusDirection(dir) => {
            let layout = mailbox.last_layout();
            if !layout.peeked
                && let Some(target) = current_snap.target.as_ref()
                && let Some(neighbor) = find_neighbor_block(&layout.panes, &target.block_id, dir)
            {
                manager.send_active(HostCommand::FocusBlock {
                    block_id: neighbor,
                    take_ownership: true,
                });
            }
        }
        InputAction::SwapDirection { block_id, dir } => {
            let source =
                block_id.or_else(|| current_snap.target.as_ref().map(|t| t.block_id.clone()));
            if let Some(source) = source {
                let layout = mailbox.last_layout();
                if !layout.peeked
                    && let Some(other) = find_neighbor_block(&layout.panes, &source, dir)
                {
                    manager.send_active(HostCommand::SwapBlocks {
                        block_id: source,
                        other_block_id: other,
                    });
                }
            }
        }
        InputAction::Retry => manager.send_active(HostCommand::Retry),
        InputAction::Detach => return true,
    }
    false
}

/// Resolves at the mouse controller's next deadline (drag peek dwell), never when there is none.
async fn drag_tick(deadline: Option<std::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

fn hostname_label() -> String {
    let mut buf = [0u8; 256];
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..len])
            && !s.trim().is_empty()
        {
            return s.trim().to_owned();
        }
    }
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "local".to_owned())
}
