use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rexrs::api::{
    Direction as SplitDirection, Layout, Side,
    session::{Attach, Create, CreateInitialWindow, Destroy},
};
use std::time::{Duration, Instant};
use tui_rex::{
    config::Config,
    input::keys::key_event_to_rex_payload,
    rex::{
        activity::{BlockedKind, ProgramState, TerminalProgress},
        host::{
            ConnectionStatus, HostCommand, HostConfig, HostHandle, HostSettings, HostSnapshot,
            PaneColors, YankScope,
        },
        transport::{ControlClient, connect_control, default_local_endpoint, default_socket_path},
    },
};

async fn attach_and_destroy(mut admin: ControlClient, session_id: &str) -> Result<(), String> {
    let _ = admin.call(Attach::new(session_id)).await;
    let res = admin
        .call(Destroy::new(session_id))
        .await
        .map(|_| ())
        .map_err(|e| format!("destroy temp rex session {session_id}: {e:#}"));
    let _ = admin.close().await;
    res
}

/// End-to-end Milestone 1 verification against the locally running Rex server:
/// creates a temporary session with an initial shell window, attaches `HostHandle`, sends a
/// command via pipelined `client.key`, verifies rendered `Frame` output + resize APC round-trip,
/// and destroys the temporary session.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn live_rex_vertical_slice_roundtrip() {
    let sock = default_socket_path();
    if !sock.exists() {
        eprintln!("skipping live_rex test: {} does not exist", sock.display());
        return;
    }
    let endpoint = default_local_endpoint().expect("valid REX_SERVER");
    let mut admin = match connect_control(&endpoint, "tui-rex-test-admin", None).await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("skipping live_rex test: cannot connect to local rex: {err:#}");
            return;
        }
    };

    let mut create = Create::new();
    create.label = Some("tui-rex-m1-test".to_owned());
    create.initial_windows = vec![CreateInitialWindow::new().layout(Layout::shell())];
    let created = admin.call(create).await.expect("create temp rex session");
    let session_id = created.session_id;

    let result = run_roundtrip(&endpoint, &session_id).await;
    let cleanup = attach_and_destroy(admin, &session_id).await;
    cleanup.unwrap();
    result.unwrap();
}

async fn run_roundtrip(endpoint: &str, session_id: &str) -> Result<(), String> {
    let mut host = HostHandle::spawn(HostConfig {
        host_id: "local".to_owned(),
        host_label: "local".to_owned(),
        endpoint: endpoint.to_owned(),
        autostart: false,
        discover_hosts: false,
        passive: false,
        preferred_session: Some(session_id.to_owned()),
        session_requested: false,
        preferred_window: None,
        shortcut_specs: vec!["ctrl+b".to_owned()],
        startup_notice: None,
        settings: HostSettings::new(&Config::default()),
        client_label: "tui-rex-m1-test".to_owned(),
    });

    // Wait for connected + initial snapshot frame.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut ready = false;
    while Instant::now() < deadline {
        let snap = host.latest();
        if snap.status == ConnectionStatus::Connected
            && snap
                .target
                .as_ref()
                .is_some_and(|t| t.session_id == session_id)
            && snap.frame.is_some()
        {
            ready = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !ready {
        let snap = host.latest();
        host.shutdown();
        return Err(format!(
            "HostHandle did not hydrate initial frame: status={:?} target={:?} stream_error={:?}",
            snap.status, snap.target, snap.stream_error
        ));
    }

    // Resize viewport and verify server resize APC updates Frame dimensions.
    host.send(HostCommand::ViewportResized {
        cols: 66,
        rows: 18,
        cell_px: None,
    });

    // Type a shell-agnostic printf so `TUI_REX_42` only appears after Enter executes it
    // (works in sh/bash/zsh/fish; echoed input alone never contains `TUI_REX_42`).
    for ch in "printf '%s_%s\\n' TUI_REX 42".chars() {
        let ev = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
        let payload = key_event_to_rex_payload(&ev, false).unwrap();
        host.send(HostCommand::Key(payload));
    }
    let enter = key_event_to_rex_payload(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false)
        .unwrap();
    host.send(HostCommand::Key(enter));

    let mut saw_output = false;
    let mut saw_resize = false;
    let out_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < out_deadline {
        let snap = host.latest();
        if let Some(frame) = snap.frame.as_deref() {
            if frame.cols == 66 && frame.rows == 18 {
                saw_resize = true;
            }
            let text: String = frame
                .cells
                .iter()
                .map(|row| row.iter().map(|c| c.text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
                .join("\n");
            if text.contains("TUI_REX_42") {
                saw_output = true;
            }
            if saw_output && saw_resize {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let final_snap = host.latest();
    host.shutdown();

    if !saw_output {
        let screen = final_snap
            .frame
            .as_deref()
            .map(|f| {
                f.cells
                    .iter()
                    .map(|r| r.iter().map(|c| c.text.as_str()).collect::<String>())
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();
        return Err(format!(
            "expected TUI_REX_42 (evaluated shell output) in rendered Frame (status={:?}, stream_error={:?})\nscreen:\n{screen}",
            final_snap.status, final_snap.stream_error
        ));
    }
    if !saw_resize {
        return Err(format!(
            "expected server resize APC to set Frame to 66x18 (got {:?})",
            final_snap.frame.map(|f| (f.cols, f.rows))
        ));
    }
    Ok(())
}

/// Live Milestone 2 test: verifies split creation streams BOTH panes concurrently, zoom toggles
/// `zoomed_block_id`, new tab + close + undo restore cleanly.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn live_rex_multipane_split_zoom_and_tabs() {
    let sock = default_socket_path();
    if !sock.exists() {
        return;
    }
    let endpoint = default_local_endpoint().expect("valid REX_SERVER");
    let Ok(mut admin) = connect_control(&endpoint, "tui-rex-m2-admin", None).await else {
        return;
    };

    let mut create = Create::new();
    create.label = Some("tui-rex-m2-test".to_owned());
    create.initial_windows = vec![CreateInitialWindow::new().layout(Layout::shell())];
    let created = admin.call(create).await.expect("create m2 test session");
    let session_id = created.session_id;

    let res = run_m2_flow(&endpoint, &session_id).await;
    let cleanup = attach_and_destroy(admin, &session_id).await;
    cleanup.unwrap();
    res.unwrap();
}

async fn run_m2_flow(endpoint: &str, session_id: &str) -> Result<(), String> {
    let mut host = HostHandle::spawn(HostConfig {
        host_id: "local".to_owned(),
        host_label: "local".to_owned(),
        endpoint: endpoint.to_owned(),
        autostart: false,
        discover_hosts: false,
        passive: false,
        preferred_session: Some(session_id.to_owned()),
        session_requested: false,
        preferred_window: None,
        shortcut_specs: vec!["ctrl+b".to_owned()],
        startup_notice: None,
        settings: HostSettings::new(&Config::default()),
        client_label: "tui-rex-m2-test".to_owned(),
    });

    // Wait for initial single-pane snapshot.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let snap = host.latest();
        if snap.status == ConnectionStatus::Connected && snap.frames.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if host.latest().frames.len() != 1 {
        host.shutdown();
        return Err("expected 1 hydrated frame before split".into());
    }

    // Split right -> expect 2 panes and 2 concurrently streamed frames.
    host.send(HostCommand::Split {
        direction: SplitDirection::Horizontal,
        side: Side::After,
        anchor_block_id: None,
    });
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let snap = host.latest();
        if snap.panes.len() == 2 && snap.frames.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let after_split = host.latest();
    if after_split.panes.len() != 2 || after_split.frames.len() != 2 {
        host.shutdown();
        return Err(format!(
            "expected 2 panes & 2 frames after split, got panes={} frames={}",
            after_split.panes.len(),
            after_split.frames.len()
        ));
    }

    // Verify `block.event` mouse `"motion"` is accepted (does NOT stall input) and `ResizePane`
    // updates the split ratio on the live server.
    let ids: Vec<String> = after_split.panes.keys().cloned().collect();
    host.send(HostCommand::MouseEvent {
        block_id: ids[0].clone(),
        event_type: "mouse",
        payload: serde_json::json!({ "action": "motion", "x": 1, "y": 1 }),
        claim_focus: false,
    });
    let rev_before = after_split.view_revision;
    let layout_root = after_split
        .layout_root
        .as_ref()
        .ok_or_else(|| "missing layout_root after split".to_owned())?;
    let split = layout_root
        .split
        .as_ref()
        .ok_or_else(|| "expected split root after Split".to_owned())?;
    let before_id = split
        .before
        .as_deref()
        .and_then(|n| n.block_id.clone())
        .ok_or_else(|| "missing before block_id".to_owned())?;
    let after_id = split
        .after
        .as_deref()
        .and_then(|n| n.block_id.clone())
        .ok_or_else(|| "missing after block_id".to_owned())?;
    host.send(HostCommand::ResizePane {
        direction: SplitDirection::Horizontal,
        before_block_id: before_id,
        after_block_id: after_id,
        ratio: 0.65,
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let snap = host.latest();
        if snap.view_revision > rev_before {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let after_resize = host.latest();
    if after_resize.view_revision <= rev_before {
        host.shutdown();
        return Err("expected ResizePane to advance view_revision".into());
    }
    if after_resize.input_stalled {
        host.shutdown();
        return Err("mouse motion unexpectedly triggered input_stalled".into());
    }

    // Zoom focused pane -> server sets zoomed_block_id AND local target follows it.
    host.send(HostCommand::ToggleZoom { block_id: None });
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if host.latest().zoomed_block_id.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    if host.latest().zoomed_block_id.is_none() {
        host.shutdown();
        return Err("expected server zoomed_block_id after ToggleZoom".into());
    }
    host.send(HostCommand::ToggleZoom { block_id: None });

    // Create a second tab, verify 2 windows, close it, then undo_close back to 2 windows.
    host.send(HostCommand::NewWindow);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if host.latest().windows.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    if host.latest().windows.len() != 2 {
        host.shutdown();
        return Err("expected 2 windows after NewWindow".into());
    }

    host.send(HostCommand::CloseWindow { window_id: None });
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if host.latest().windows.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    if host.latest().windows.len() != 1 {
        host.shutdown();
        return Err("expected 1 window after CloseWindow".into());
    }

    host.send(HostCommand::UndoClose);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if host.latest().windows.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let final_windows = host.latest().windows.len();
    host.shutdown();
    if final_windows != 2 {
        return Err(format!(
            "expected 2 windows after UndoClose, got {final_windows}"
        ));
    }
    Ok(())
}

/// Live Milestone 3 test: emits OSC 7501 `program_status` (`blocked: permission`) and OSC 9;4
/// progress on local Rex, switches to another tab, verifies live rollup to `WindowTab`,
/// `SessionItem`, and `goto_entries`, then verifies attention jump and a Pi working report.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn live_rex_osc7501_activity_rollup_and_attention_jump() {
    let sock = default_socket_path();
    if !sock.exists() {
        return;
    }
    let endpoint = format!("unix://{}", sock.display());
    let Ok(mut admin) = connect_control(&endpoint, "tui-rex-m3-admin", None).await else {
        return;
    };

    let mut create = Create::new();
    create.label = Some("tui-rex-m3-test".to_owned());
    create.initial_windows = vec![
        CreateInitialWindow::new().layout(Layout::shell()),
        CreateInitialWindow::new().layout(Layout::shell()),
    ];
    let created = admin.call(create).await.expect("create m3 test session");
    let session_id = created.session_id;

    let res = run_m3_flow(&endpoint, &session_id).await;
    let cleanup = attach_and_destroy(admin, &session_id).await;
    cleanup.unwrap();
    res.unwrap();
}

async fn run_m3_flow(endpoint: &str, session_id: &str) -> Result<(), String> {
    let mut host = HostHandle::spawn(HostConfig {
        host_id: "local".to_owned(),
        host_label: "local".to_owned(),
        endpoint: endpoint.to_owned(),
        autostart: false,
        discover_hosts: false,
        passive: false,
        preferred_session: Some(session_id.to_owned()),
        session_requested: false,
        preferred_window: None,
        shortcut_specs: vec!["ctrl+b".to_owned()],
        startup_notice: None,
        settings: HostSettings::new(&Config::default()),
        client_label: "tui-rex-m3-test".to_owned(),
    });

    // Wait for connected + 2 windows hydrated.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let snap = host.latest();
        if snap.status == ConnectionStatus::Connected
            && snap.windows.len() == 2
            && snap.frame.is_some()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let snap0 = host.latest();
    if snap0.windows.len() != 2 {
        host.shutdown();
        return Err(format!("expected 2 windows, got {}", snap0.windows.len()));
    }
    let bg_block_id = snap0
        .target
        .as_ref()
        .ok_or_else(|| "missing initial target".to_owned())?
        .block_id
        .clone();

    // Emit OSC 7501 blocked(permission) + OSC 9;4 progress=70 in the current tab, then switch to
    // the OTHER tab so this tab sits in the background!
    // Wait for input instead of returning to the shell prompt, which clears the OSC report.
    let cmd = r#"sh -c 'printf "\033]7501;state=blocked:kind=permission:app=claude\007\033]9;4;1;70\007"; read -r gate; printf "\033]7501;state=working:app=pi\007"; read -r gate'"#;
    host.send(HostCommand::Paste(cmd.to_owned()));
    let enter = key_event_to_rex_payload(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false)
        .unwrap();
    host.send(HostCommand::Key(enter.clone()));

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut saw_blocked = false;
    let mut saw_progress = false;
    while Instant::now() < deadline {
        let snap = host.latest();
        if let Some(p) = snap.panes.get(&bg_block_id) {
            if p.state == ProgramState::Blocked && p.blocked_kind == Some(BlockedKind::Permission) {
                saw_blocked = true;
            }
            if p.progress == Some(TerminalProgress::Set(Some(70))) {
                saw_progress = true;
            }
            if saw_blocked && saw_progress {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    if !saw_blocked || !saw_progress {
        let pane = host.latest().panes.get(&bg_block_id).cloned();
        host.shutdown();
        return Err(format!(
            "expected live OSC 7501 blocked+progress, got pane={pane:?}"
        ));
    }

    // Switch to the other tab, verify SessionItem + goto_entries show Blocked rollup, then press
    // `JumpNextAttention` (`pane.next_attention`) -> must jump back!
    host.send(HostCommand::NextWindow);
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if host
            .latest()
            .target
            .as_ref()
            .is_some_and(|t| t.block_id != bg_block_id)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    let bg_snap = host.latest();
    let tab_blocked = bg_snap
        .windows
        .iter()
        .any(|w| !w.active && w.state == ProgramState::Blocked);
    let sess_blocked = bg_snap
        .sessions
        .iter()
        .find(|s| s.session_id == session_id)
        .is_some_and(|s| s.state == ProgramState::Blocked && s.attention_count >= 1);
    let goto_blocked = bg_snap
        .goto_entries
        .iter()
        .find(|e| e.block_id == bg_block_id)
        .is_some_and(|e| e.state == ProgramState::Blocked);
    if !tab_blocked || !sess_blocked || !goto_blocked {
        host.shutdown();
        return Err(format!(
            "expected WindowTab, SessionItem & goto_entries Blocked rollup (tab={tab_blocked}, sess={sess_blocked}, goto={goto_blocked})"
        ));
    }

    host.send(HostCommand::JumpNextAttention);
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut jumped = false;
    while Instant::now() < deadline {
        if host
            .latest()
            .target
            .as_ref()
            .is_some_and(|t| t.block_id == bg_block_id)
        {
            jumped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    if !jumped {
        host.shutdown();
        return Err("JumpNextAttention did not jump back to blocked pane".into());
    }

    // Exercise Pi's native status protocol without running an agent or contacting a model.
    host.send(HostCommand::Key(enter));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        let snap = host.latest();
        if snap.panes.get(&bg_block_id).is_some_and(|p| {
            p.app_name.as_deref() == Some("pi")
                && p.label == "pi"
                && p.state == ProgramState::Working
        }) && snap
            .windows
            .iter()
            .any(|w| w.active && w.state == ProgramState::Working)
            && snap
                .goto_entries
                .iter()
                .any(|e| e.block_id == bg_block_id && e.block_label == "pi")
        {
            host.shutdown();
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    host.shutdown();
    Err("Pi name and working report did not reach the pane, tab, and Go To list".into())
}

/// Live Milestone 4 test: verifies `Yank(Screen)` produces clipboard output, `FloatBlock` moves
/// a pane into a floating layer (`floating_layers`), `SetLayerState(minimized)` toggles
/// minimization, `ResizeLayer` updates bounds, and `FocusHistoryReverse` runs cleanly.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn live_rex_m4_yank_floating_layers_and_focus_history() {
    let sock = default_socket_path();
    if !sock.exists() {
        return;
    }
    let endpoint = default_local_endpoint().expect("valid REX_SERVER");
    let Ok(mut admin) = connect_control(&endpoint, "tui-rex-m4-admin", None).await else {
        return;
    };

    let mut create = Create::new();
    create.label = Some("tui-rex-m4-test".to_owned());
    create.initial_windows = vec![CreateInitialWindow::new().layout(Layout::shell())];
    let created = admin.call(create).await.expect("create m4 test session");
    let session_id = created.session_id;

    let res = run_m4_flow(&endpoint, &session_id).await;
    let cleanup = attach_and_destroy(admin, &session_id).await;
    cleanup.unwrap();
    res.unwrap();
}

async fn run_m4_flow(endpoint: &str, session_id: &str) -> Result<(), String> {
    let mut host = HostHandle::spawn(HostConfig {
        host_id: "local".to_owned(),
        host_label: "local".to_owned(),
        endpoint: endpoint.to_owned(),
        autostart: false,
        discover_hosts: false,
        passive: false,
        preferred_session: Some(session_id.to_owned()),
        session_requested: false,
        preferred_window: None,
        shortcut_specs: vec!["ctrl+b".to_owned()],
        startup_notice: None,
        settings: HostSettings::new(&Config::default()),
        client_label: "tui-rex-m4-test".to_owned(),
    });

    // Wait for initial pane.
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let snap = host.latest();
        if snap.status == ConnectionStatus::Connected && snap.frame.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let snap0 = host.latest();
    let b1 = snap0
        .target
        .as_ref()
        .ok_or_else(|| "missing initial target".to_owned())?
        .block_id
        .clone();

    // Emit known marker and yank visible screen -> must populate `recent_clipboard`.
    host.send(HostCommand::Paste("printf '%s_%s\\n' M4 YANK".to_owned()));
    let enter = key_event_to_rex_payload(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false)
        .unwrap();
    host.send(HostCommand::Key(enter));
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if host.latest().frame.as_deref().is_some_and(|f| {
            f.cells.iter().any(|row| {
                row.iter()
                    .map(|c| c.text.as_str())
                    .collect::<String>()
                    .contains("M4_YANK")
            })
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    host.send(HostCommand::Yank {
        block_id: b1.clone(),
        scope: YankScope::Screen,
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut yanked_ok = false;
    while Instant::now() < deadline {
        if host
            .latest()
            .recent_clipboard
            .iter()
            .any(|(_, text, _)| text.contains("M4_YANK"))
        {
            yanked_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    if !yanked_ok {
        host.shutdown();
        return Err("expected Yank(Screen) to populate recent_clipboard with M4_YANK".into());
    }

    // Split so tiled layer still has a visible pane when we minimize the floated pane.
    host.send(HostCommand::Split {
        direction: SplitDirection::Horizontal,
        side: Side::After,
        anchor_block_id: None,
    });
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if host.latest().panes.len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    if host.latest().panes.len() != 2 {
        host.shutdown();
        return Err("expected 2 panes after Split in M4 test".into());
    }
    let b2 = host
        .latest()
        .target
        .as_ref()
        .ok_or_else(|| "missing target after split".to_owned())?
        .block_id
        .clone();

    // Float b2 -> expect 1 visible floating layer.
    host.send(HostCommand::FloatBlock {
        block_id: b2.clone(),
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut layer_id: Option<String> = None;
    while Instant::now() < deadline {
        if let Some(l) = host.latest().floating_layers.first() {
            layer_id = Some(l.layer_id.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let Some(lid) = layer_id else {
        host.shutdown();
        return Err("expected FloatBlock to create a floating layer".into());
    };

    // Minimize -> restore floating layer.
    host.send(HostCommand::SetLayerState {
        layer_id: lid.clone(),
        minimized: true,
        focus: false,
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if host
            .latest()
            .floating_layers
            .iter()
            .any(|l| l.layer_id == lid && l.minimized)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    if !host
        .latest()
        .floating_layers
        .iter()
        .any(|l| l.layer_id == lid && l.minimized)
    {
        host.shutdown();
        return Err("expected SetLayerState(minimized=true) to minimize floating layer".into());
    }

    host.send(HostCommand::SetLayerState {
        layer_id: lid.clone(),
        minimized: false,
        focus: true,
    });
    host.send(HostCommand::ResizeLayer {
        layer_id: lid.clone(),
        bounds: [0.2, 0.2, 0.5, 0.5],
    });
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if host
            .latest()
            .floating_layers
            .iter()
            .any(|l| l.layer_id == lid && !l.minimized && (l.bounds[0] - 0.2).abs() < 0.02)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(40)).await;
    }
    let final_layer = host
        .latest()
        .floating_layers
        .into_iter()
        .find(|l| l.layer_id == lid);
    if !final_layer
        .as_ref()
        .is_some_and(|l| !l.minimized && (l.bounds[0] - 0.2).abs() < 0.02)
    {
        host.shutdown();
        return Err(format!(
            "expected restored & resized floating layer, got {final_layer:?}"
        ));
    }

    // FocusHistoryReverse should execute cleanly without error/crash.
    host.send(HostCommand::FocusHistoryReverse);
    tokio::time::sleep(Duration::from_millis(150)).await;
    host.shutdown();
    Ok(())
}

/// A dropped connection must come back on the tab being viewed, not on the startup preference.
/// Rex is reached through a Unix socket proxy so the test can cut the connection.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn live_rex_reconnect_keeps_the_viewed_tab() {
    let sock = default_socket_path();
    if !sock.exists() {
        return;
    }
    let endpoint = default_local_endpoint().expect("valid REX_SERVER");
    let Ok(mut admin) = connect_control(&endpoint, "tui-rex-reconnect-admin", None).await else {
        return;
    };

    let mut create = Create::new();
    create.label = Some("tui-rex-reconnect-test".to_owned());
    create.initial_windows = vec![
        CreateInitialWindow::new().layout(Layout::shell()),
        CreateInitialWindow::new().layout(Layout::shell()),
    ];
    let created = admin
        .call(create)
        .await
        .expect("create reconnect test session");
    let session_id = created.session_id;

    let res = run_reconnect_flow(&sock, &session_id).await;
    let cleanup = attach_and_destroy(admin, &session_id).await;
    cleanup.unwrap();
    res.unwrap();
}

async fn run_reconnect_flow(sock: &std::path::Path, session_id: &str) -> Result<(), String> {
    let proxy_path =
        std::env::temp_dir().join(format!("tui-rex-proxy-{}.sock", std::process::id()));
    let _ = std::fs::remove_file(&proxy_path);
    let listener = tokio::net::UnixListener::bind(&proxy_path).map_err(|e| e.to_string())?;
    let (cut_tx, _) = tokio::sync::broadcast::channel::<()>(1);
    let (cut, upstream) = (cut_tx.clone(), sock.to_owned());
    let proxy = tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            let mut cut = cut.subscribe();
            let upstream = upstream.clone();
            tokio::spawn(async move {
                if let Ok(mut server) = tokio::net::UnixStream::connect(upstream).await {
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                        _ = cut.recv() => {}
                    }
                }
            });
        }
    });

    let mut host = HostHandle::spawn(HostConfig {
        host_id: "local".to_owned(),
        host_label: "local".to_owned(),
        endpoint: format!("unix://{}", proxy_path.display()),
        autostart: false,
        discover_hosts: false,
        passive: false,
        preferred_session: Some(session_id.to_owned()),
        session_requested: false,
        preferred_window: None,
        shortcut_specs: vec![],
        startup_notice: None,
        settings: HostSettings::new(&Config::default()),
        client_label: "tui-rex-reconnect-test".to_owned(),
    });

    let result = async {
        let viewed = |s: &HostSnapshot| s.target.as_ref().map(|t| t.window_id.clone());
        let first = wait_for(&host, "initial tab", |s| {
            s.status == ConnectionStatus::Connected && s.windows.len() == 2 && s.target.is_some()
        })
        .await?;
        let start = viewed(&first);
        let other = first
            .windows
            .iter()
            .map(|w| w.window_id.clone())
            .find(|w| Some(w) != start.as_ref())
            .ok_or("no second tab")?;
        host.send(HostCommand::SelectWindow(other.clone()));
        wait_for(&host, "second tab", |s| viewed(s).as_ref() == Some(&other)).await?;

        // "Go to Pane" is open on the first tab's pane.
        let hidden = first.target.as_ref().ok_or("no target")?.block_id.clone();
        host.send(HostCommand::Preview(Some((
            session_id.to_owned(),
            hidden.clone(),
        ))));
        let previewed = |s: &HostSnapshot| s.preview.as_ref().is_some_and(|p| p.block_id == hidden);
        wait_for(&host, "preview", previewed).await?;

        let _ = cut_tx.send(());
        wait_for(&host, "disconnect", |s| {
            matches!(s.status, ConnectionStatus::Reconnecting(_))
        })
        .await?;
        let back = wait_for(&host, "reconnect", |s| {
            s.status == ConnectionStatus::Connected
        })
        .await?;
        if viewed(&back).as_ref() != Some(&other) {
            return Err(format!("came back on {:?}, not {other}", viewed(&back)));
        }
        if previewed(&back) {
            return Err("the preview is from the old connection".to_owned());
        }
        wait_for(&host, "preview after reconnect", previewed).await?;
        Ok(())
    }
    .await;
    host.shutdown();
    proxy.abort();
    let _ = std::fs::remove_file(&proxy_path);
    result
}

/// A session another client creates shows its panes (and so its agents) without being opened, and
/// they are told the theme's colours.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn live_rex_sessions_created_elsewhere_are_loaded_and_told_colors() {
    if !default_socket_path().exists() {
        return;
    }
    let endpoint = default_local_endpoint().expect("valid REX_SERVER");
    let Ok(mut admin) = connect_control(&endpoint, "tui-rex-elsewhere-admin", None).await else {
        return;
    };
    let settings = HostSettings::new(&Config::default());
    *settings.pane_colors.lock().unwrap() = Some(PaneColors {
        background: "#ffffff".into(),
        foreground: "#000000".into(),
        scheme: "light",
    });
    let mut host = HostHandle::spawn(HostConfig {
        host_id: "local".to_owned(),
        host_label: "local".to_owned(),
        endpoint: endpoint.clone(),
        autostart: false,
        discover_hosts: false,
        passive: false,
        preferred_session: None,
        session_requested: false,
        preferred_window: None,
        shortcut_specs: vec![],
        startup_notice: None,
        settings,
        client_label: "tui-rex-elsewhere-test".to_owned(),
    });
    let connected = wait_for(&host, "connection", |s| {
        s.status == ConnectionStatus::Connected && s.target.is_some()
    })
    .await;

    let mut create = Create::new();
    create.label = Some("tui-rex-elsewhere-test".to_owned());
    create.initial_windows = vec![CreateInitialWindow::new().layout(Layout::shell())];
    let session_id = admin.call(create).await.expect("create session").session_id;
    let result = async {
        connected?;
        let snap = wait_for(&host, "its pane", |s| {
            s.goto_entries.iter().any(|e| e.session_id == session_id)
        })
        .await?;
        let entry = snap
            .goto_entries
            .iter()
            .find(|e| e.session_id == session_id);
        let block_id = entry.unwrap().block_id.clone();
        // Opening it brings the pane's state, including its default colours.
        host.send(HostCommand::SelectSession(session_id.clone()));
        wait_for(&host, "a white background", |s| {
            s.frames
                .get(&block_id)
                .is_some_and(|f| f.bg == 0xffffff && !f.bg_from_program)
        })
        .await
        .map(|_| ())
    }
    .await;
    host.shutdown();
    attach_and_destroy(admin, &session_id).await.unwrap();
    result.unwrap();
}

/// "Go to Pane" previews panes in tabs that aren't open, which have no live stream.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn live_rex_preview_reads_a_hidden_pane() {
    if !default_socket_path().exists() {
        return;
    }
    let endpoint = default_local_endpoint().expect("valid REX_SERVER");
    let Ok(mut admin) = connect_control(&endpoint, "tui-rex-preview-admin", None).await else {
        return;
    };
    let mut create = Create::new();
    create.label = Some("tui-rex-preview-test".to_owned());
    create.initial_windows = vec![
        CreateInitialWindow::new().layout(Layout::shell()),
        CreateInitialWindow::new().layout(Layout::shell()),
    ];
    let created = admin.call(create).await.expect("create preview session");
    let session_id = created.session_id;
    let res = run_preview_flow(&endpoint, &session_id).await;
    attach_and_destroy(admin, &session_id).await.unwrap();
    res.unwrap();
}

async fn run_preview_flow(endpoint: &str, session_id: &str) -> Result<(), String> {
    let mut host = HostHandle::spawn(HostConfig {
        host_id: "local".to_owned(),
        host_label: "local".to_owned(),
        endpoint: endpoint.to_owned(),
        autostart: false,
        discover_hosts: false,
        passive: false,
        preferred_session: Some(session_id.to_owned()),
        session_requested: false,
        preferred_window: None,
        shortcut_specs: vec![],
        startup_notice: None,
        settings: HostSettings::new(&Config::default()),
        client_label: "tui-rex-preview-test".to_owned(),
    });
    let result = async {
        let snap = wait_for(&host, "first tab", |s| {
            s.windows.len() == 2 && s.frame.is_some() && s.target.is_some()
        })
        .await?;
        let target = snap.target.ok_or("no target")?;
        // More output than one preview reply holds, so the end has to be found.
        for ch in "sh -c 'seq 1 20000; echo preview-$((40+2))'".chars() {
            let key = KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE);
            host.send(HostCommand::Key(
                key_event_to_rex_payload(&key, true).ok_or("unencodable key")?,
            ));
        }
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        host.send(HostCommand::Key(
            key_event_to_rex_payload(&enter, true).ok_or("unencodable key")?,
        ));
        wait_for(&host, "command output", |s| {
            s.frame.as_ref().is_some_and(|f| {
                f.cells.iter().any(|row| {
                    let line: String = row.iter().map(|c| c.text.as_str()).collect();
                    line.starts_with("preview-42")
                })
            })
        })
        .await?;

        let other = snap
            .windows
            .iter()
            .find(|w| w.window_id != target.window_id)
            .ok_or("no second tab")?;
        host.send(HostCommand::SelectWindow(other.window_id.clone()));
        wait_for(&host, "second tab", |s| {
            !s.frames.contains_key(&target.block_id) && s.frame.is_some()
        })
        .await?;
        host.send(HostCommand::Preview(Some((
            session_id.to_owned(),
            target.block_id.clone(),
        ))));
        wait_for(&host, "preview", |s| {
            s.preview.as_ref().is_some_and(|p| {
                p.block_id == target.block_id && p.lines.iter().any(|l| l == "preview-42")
            })
        })
        .await?;
        Ok(())
    }
    .await;
    host.shutdown();
    result
}

async fn wait_for(
    host: &HostHandle,
    what: &str,
    done: impl Fn(&HostSnapshot) -> bool,
) -> Result<HostSnapshot, String> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        let snap = host.latest();
        if done(&snap) {
            return Ok(snap);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Err(format!("timed out waiting for {what}"))
}
