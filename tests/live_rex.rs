use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rexrs::api::{
    Layout,
    session::{Create, CreateInitialWindow, Destroy},
};
use rtui::{
    input::keys::key_event_to_rex_payload,
    rex::{
        host::{ConnectionStatus, HostCommand, HostConfig, HostHandle},
        transport::{connect_control, default_local_endpoint, default_socket_path},
    },
};
use std::time::{Duration, Instant};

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

    let _ = admin.call(Destroy::new(&session_id)).await;
    let _ = admin.close().await;

    result.unwrap();
}

async fn run_roundtrip(endpoint: &str, session_id: &str) -> Result<(), String> {
    let mut host = HostHandle::spawn(HostConfig {
        endpoint: endpoint.to_owned(),
        autostart: false,
        preferred_session: Some(session_id.to_owned()),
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
