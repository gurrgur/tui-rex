use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rexrs::api::{
    Direction as SplitDirection, Layout, Side,
    session::{Attach, Create, CreateInitialWindow, Destroy},
};
use rtui::{
    input::keys::key_event_to_rex_payload,
    rex::{
        activity::{BlockedKind, ProgramState, TerminalProgress},
        host::{ConnectionStatus, HostCommand, HostConfig, HostHandle},
        transport::{ControlClient, connect_control, default_local_endpoint, default_socket_path},
    },
};
use std::time::{Duration, Instant};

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
async fn live_rex_vertical_slice_roundtrip() {
    let sock = default_socket_path();
    if !sock.exists() {
        eprintln!("skipping live_rex test: {} does not exist", sock.display());
        return;
    }
    let endpoint = default_local_endpoint();
    let mut admin = match connect_control(&endpoint, "rtui-test-admin", None).await {
        Ok(c) => c,
        Err(err) => {
            eprintln!("skipping live_rex test: cannot connect to local rex: {err:#}");
            return;
        }
    };

    let mut create = Create::new();
    create.label = Some("rtui-m1-test".to_owned());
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
        endpoint: endpoint.to_owned(),
        autostart: false,
        preferred_session: Some(session_id.to_owned()),
        preferred_window: None,
        prefix_spec: "ctrl+b".to_owned(),
        done_badge_ttl_secs: 3600,
        osc52_clipboard: true,
        osc52_max_bytes: 65_536,
        client_label: "rtui-m1-test".to_owned(),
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

    // Type a shell-agnostic printf so `RTUI_42` only appears after Enter executes it
    // (works in sh/bash/zsh/fish; echoed input alone never contains `RTUI_42`).
    for ch in "printf '%s_%s\\n' RTUI 42".chars() {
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
            if text.contains("RTUI_42") {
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
            "expected RTUI_42 (evaluated shell output) in rendered Frame (status={:?}, stream_error={:?})\nscreen:\n{screen}",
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
async fn live_rex_multipane_split_zoom_and_tabs() {
    let sock = default_socket_path();
    if !sock.exists() {
        return;
    }
    let endpoint = default_local_endpoint();
    let Ok(mut admin) = connect_control(&endpoint, "rtui-m2-admin", None).await else {
        return;
    };

    let mut create = Create::new();
    create.label = Some("rtui-m2-test".to_owned());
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
        endpoint: endpoint.to_owned(),
        autostart: false,
        preferred_session: Some(session_id.to_owned()),
        preferred_window: None,
        prefix_spec: "ctrl+b".to_owned(),
        done_badge_ttl_secs: 3600,
        osc52_clipboard: true,
        osc52_max_bytes: 65_536,
        client_label: "rtui-m2-test".to_owned(),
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
        return Err(format!("expected 2 windows after UndoClose, got {final_windows}"));
    }
    Ok(())
}

/// Live Milestone 3 test: emits OSC 7501 `program_status` (`blocked: permission`) and OSC 9;4
/// progress on local Rex, switches to another tab, verifies live rollup to `WindowTab`,
/// `SessionItem`, and `goto_entries`, then verifies `JumpNextAttention` jumps back to it.
#[tokio::test]
async fn live_rex_osc7501_activity_rollup_and_attention_jump() {
    let sock = default_socket_path();
    if !sock.exists() {
        return;
    }
    let endpoint = default_local_endpoint();
    let Ok(mut admin) = connect_control(&endpoint, "rtui-m3-admin", None).await else {
        return;
    };

    let mut create = Create::new();
    create.label = Some("rtui-m3-test".to_owned());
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
        endpoint: endpoint.to_owned(),
        autostart: false,
        preferred_session: Some(session_id.to_owned()),
        preferred_window: None,
        prefix_spec: "ctrl+b".to_owned(),
        done_badge_ttl_secs: 3600,
        osc52_clipboard: true,
        osc52_max_bytes: 65_536,
        client_label: "rtui-m3-test".to_owned(),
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
    // Keep the command running with `sleep 5` so fish's next OSC 133 prompt doesn't immediately
    // auto-clear the OSC 7501 report (`reason: "prompt"`). Use Paste + Enter (80+ chars would
    // exceed single-burst MAX_IN_FLIGHT=64 keystrokes).
    let cmd = "printf '\\033]7501;state=blocked:kind=permission:app=claude\\007\\033]9;4;1;70\\007'; sleep 5";
    host.send(HostCommand::Paste(cmd.to_owned()));
    let enter =
        key_event_to_rex_payload(&KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE), false)
            .unwrap();
    host.send(HostCommand::Key(enter));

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
    // `JumpNextAttention` (`prefix+a`) -> must jump back!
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
    host.shutdown();
    if !jumped {
        return Err("JumpNextAttention did not jump back to blocked pane".into());
    }
    Ok(())
}
