//! Pin down the rex server behaviour that mouse drags and tab moves rely on.
//! Each assertion documents one server semantic; a failure means those
//! interactions need revisiting.
//!
//! Always targets the local unix socket (never `REX_SERVER`), and skips when it is absent or
//! refuses connections. Every created session is destroyed even when an assertion fails.

use rexrs::api::{
    Direction, Layout, Side,
    session::{
        Attach, Create, CreateInitialWindow, Destroy, FocusWindow, List, Move, MoveBlock,
        NewWindow, TransferWindow, View, ViewLayoutNode, ViewResponse,
    },
};
use std::{
    future::Future,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::timeout;
use tui_rex::rex::transport::{ControlClient, connect_control, default_socket_path};

const BODY_TIMEOUT: Duration = Duration::from_secs(30);
const CALL_TIMEOUT: Duration = Duration::from_secs(10);

type Created = Arc<Mutex<Vec<String>>>;

/// `Ok(None)` = no local server (skip); `Err` = server present but misbehaving (fail).
async fn connect(name: &str) -> Result<Option<ControlClient>, String> {
    let sock = default_socket_path();
    if !sock.exists() {
        return Ok(None);
    }
    let endpoint = format!("unix://{}", sock.display());
    match timeout(CALL_TIMEOUT, connect_control(&endpoint, name, None)).await {
        Err(_) => Err(format!("connect to {endpoint} timed out")),
        Ok(Ok(c)) => Ok(Some(c)),
        Ok(Err(err)) => {
            let refused = err.chain().any(|e| {
                e.downcast_ref::<std::io::Error>().is_some_and(|io| {
                    matches!(
                        io.kind(),
                        std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
                    )
                })
            });
            if refused {
                Ok(None)
            } else {
                Err(format!("connect to {endpoint}: {err:#}"))
            }
        }
    }
}

/// Runs `body` with a fresh client, then destroys every session it registered, whatever happened.
async fn live<F, Fut>(name: &'static str, body: F)
where
    F: FnOnce(ControlClient, Created) -> Fut,
    Fut: Future<Output = ()> + Send + 'static,
{
    let Some(client) = connect(name).await.unwrap() else {
        eprintln!("skipping {name}: no local rex server");
        return;
    };
    let created = Created::default();
    let outcome = tokio::spawn(timeout(BODY_TIMEOUT, body(client, created.clone()))).await;

    let mut cleanup_errors = Vec::new();
    let sessions = created.lock().unwrap().clone();
    if !sessions.is_empty() {
        match connect(&format!("{name}-cleanup")).await {
            Ok(Some(mut admin)) => {
                for sid in sessions {
                    let res = timeout(CALL_TIMEOUT, async {
                        let _ = admin.call(Attach::new(&sid)).await;
                        admin.call(Destroy::new(&sid)).await
                    })
                    .await;
                    match res {
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => cleanup_errors.push(format!("destroy {sid}: {e}")),
                        Err(_) => cleanup_errors.push(format!("destroy {sid}: timed out")),
                    }
                }
            }
            other => cleanup_errors.push(format!("cleanup connect failed: {:?}", other.err())),
        }
    }

    match outcome {
        Err(join) if join.is_panic() => std::panic::resume_unwind(join.into_panic()),
        Err(join) => panic!("{name}: body task failed: {join}"),
        Ok(Err(_)) => panic!("{name}: timed out after {BODY_TIMEOUT:?}"),
        Ok(Ok(())) => {}
    }
    assert!(
        cleanup_errors.is_empty(),
        "cleanup failed: {cleanup_errors:?}"
    );
}

/// Creates (and registers for cleanup) a session whose window holds two side-by-side shells.
async fn two_pane_session(c: &mut ControlClient, created: &Created, label: &str) -> String {
    let mut create = Create::new();
    create.label = Some(label.to_owned());
    create.initial_windows = vec![CreateInitialWindow::new().layout(Layout::split(
        Direction::Horizontal,
        Layout::shell(),
        Layout::shell(),
    ))];
    let sid = c.call(create).await.expect("create session").session_id;
    created.lock().unwrap().push(sid.clone());
    c.call(Attach::new(&sid)).await.expect("attach");
    sid
}

async fn new_window(c: &mut ControlClient, sid: &str) -> String {
    let mut req = NewWindow::new(sid);
    req.layout = Some(Layout::shell());
    req.focus = Some(false);
    c.call(req)
        .await
        .expect("new window")
        .window_id
        .expect("window id")
}

async fn view(c: &mut ControlClient, sid: &str) -> ViewResponse {
    c.call(View::new(sid)).await.expect("view")
}

async fn session_order(c: &mut ControlClient) -> Vec<String> {
    c.call(List::new())
        .await
        .expect("list")
        .sessions
        .into_iter()
        .map(|s| s.session_id)
        .collect()
}

fn leaves(node: &ViewLayoutNode, out: &mut Vec<String>) {
    if let Some(b) = &node.block_id {
        out.push(b.clone());
    }
    if let Some(s) = &node.split {
        for child in [&s.before, &s.after].into_iter().flatten() {
            leaves(child, out);
        }
    }
}

/// Tiled block ids per window, in window order.
fn windows(v: &ViewResponse) -> Vec<(String, Vec<String>)> {
    v.windows
        .iter()
        .map(|w| {
            let mut blocks = Vec::new();
            for layer in w.layers.iter().filter(|l| l.kind == "tiled") {
                if let Some(root) = &layer.layout {
                    leaves(root, &mut blocks);
                }
            }
            (w.window_id.clone().unwrap_or_default(), blocks)
        })
        .collect()
}

fn blocks_of(v: &ViewResponse, win: &str) -> Vec<String> {
    windows(v)
        .into_iter()
        .find(|(w, _)| w == win)
        .map(|(_, b)| b)
        .unwrap_or_default()
}

fn api_code<T>(res: rexrs::Result<T>) -> String {
    match res {
        Ok(_) => "ok".to_owned(),
        Err(err) => err
            .api()
            .map(|e| e.code().to_owned())
            .unwrap_or_else(|| format!("non-api: {err}")),
    }
}

/// §5.4: an unfocused pane moved into another window of the same session leaves the active
/// window alone (drag peeking relies on this); emptying a window closes it.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn move_unfocused_block_across_windows() {
    live("tui-rex-cap-move", |mut c, created| async move {
        let sid = two_pane_session(&mut c, &created, "tui-rex-cap-move").await;
        let target_win = new_window(&mut c, &sid).await;
        let v = view(&mut c, &sid).await;
        let active_before = v.active_window_id.clone();
        let (src_win, src_blocks) = windows(&v)[0].clone();
        let focused = v.windows[0].focused_block_id.clone();
        let unfocused = src_blocks
            .iter()
            .find(|b| Some(*b) != focused.as_ref())
            .unwrap()
            .clone();
        let anchor = blocks_of(&v, &target_win)[0].clone();

        let mut mv = MoveBlock::new(&sid, &unfocused, &anchor).direction(Direction::Vertical);
        mv.side = Some(Side::Before);
        c.call(mv).await.expect("move_block across windows");

        let v = view(&mut c, &sid).await;
        assert_eq!(
            blocks_of(&v, &target_win),
            vec![unfocused.clone(), anchor.clone()],
            "inserted before anchor"
        );
        assert_eq!(
            v.active_window_id, active_before,
            "unfocused move keeps active window"
        );

        let last = blocks_of(&v, &src_win)[0].clone();
        c.call(MoveBlock::new(&sid, &last, &anchor))
            .await
            .expect("move last block");
        let v = view(&mut c, &sid).await;
        assert!(
            windows(&v).iter().all(|(w, _)| *w != src_win),
            "emptied source window is closed"
        );
    })
    .await;
}

/// §5.4: moving the focused pane activates the destination window and keeps it focused, even
/// when the source window survives.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn move_focused_block_activates_destination() {
    live("tui-rex-cap-move-focused", |mut c, created| async move {
        let sid = two_pane_session(&mut c, &created, "tui-rex-cap-move-focused").await;
        let target_win = new_window(&mut c, &sid).await;
        let v = view(&mut c, &sid).await;
        let src_win = windows(&v)[0].0.clone();
        let focused = v.windows[0]
            .focused_block_id
            .clone()
            .expect("source has focus");
        assert_eq!(v.active_window_id.as_deref(), Some(src_win.as_str()));
        let anchor = blocks_of(&v, &target_win)[0].clone();

        c.call(MoveBlock::new(&sid, &focused, &anchor))
            .await
            .expect("move focused block");

        let v = view(&mut c, &sid).await;
        assert_eq!(
            v.active_window_id.as_deref(),
            Some(target_win.as_str()),
            "destination active"
        );
        let target = v
            .windows
            .iter()
            .find(|w| w.window_id.as_deref() == Some(&target_win))
            .unwrap();
        assert_eq!(
            target.focused_block_id.as_deref(),
            Some(focused.as_str()),
            "moved block focused"
        );
        assert_eq!(
            blocks_of(&v, &src_win).len(),
            1,
            "source window survives with its other block"
        );
    })
    .await;
}

/// §5.4: cross-session pane moves are not possible (blocked on `session.transfer_block`).
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn move_block_rejects_cross_session_anchor() {
    live("tui-rex-cap-xsession", |mut c, created| async move {
        let a = two_pane_session(&mut c, &created, "tui-rex-cap-xs-a").await;
        let b = two_pane_session(&mut c, &created, "tui-rex-cap-xs-b").await;
        let block = windows(&view(&mut c, &a).await)[0].1[0].clone();
        let anchor = windows(&view(&mut c, &b).await)[0].1[0].clone();
        for sid in [&a, &b] {
            let code = api_code(c.call(MoveBlock::new(sid, &block, &anchor)).await);
            assert_eq!(code, "not_found", "cross-session move_block via {sid}");
        }
    })
    .await;
}

/// §5.4: the active window is shared session state, so drag peeking must stay client-local.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn focus_window_is_shared_between_clients() {
    live("tui-rex-cap-focus", |mut c, created| async move {
        let mut other = connect("tui-rex-cap-focus-b")
            .await
            .unwrap()
            .expect("second client");
        let sid = two_pane_session(&mut c, &created, "tui-rex-cap-focus").await;
        other.call(Attach::new(&sid)).await.expect("attach other");
        let win = new_window(&mut c, &sid).await;
        c.call(FocusWindow::new(&sid, &win))
            .await
            .expect("focus_window");
        let seen = view(&mut other, &sid).await.active_window_id;
        assert_eq!(
            seen.as_deref(),
            Some(win.as_str()),
            "other client sees new active window"
        );
    })
    .await;
}

/// §5.6: transferring a session's last window leaves the source session alive and empty.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn transfer_last_window_keeps_source_session() {
    live("tui-rex-cap-transfer", |mut c, created| async move {
        let a = two_pane_session(&mut c, &created, "tui-rex-cap-tr-a").await;
        let b = two_pane_session(&mut c, &created, "tui-rex-cap-tr-b").await;
        let win = windows(&view(&mut c, &a).await)[0].0.clone();
        c.call(TransferWindow::new(&a, &win, &b))
            .await
            .expect("transfer_window");
        assert!(
            windows(&view(&mut c, &b).await)
                .iter()
                .any(|(w, _)| *w == win),
            "window arrives"
        );
        assert!(
            session_order(&mut c).await.contains(&a),
            "source session survives"
        );
        assert!(
            windows(&view(&mut c, &a).await).is_empty(),
            "source session has no windows"
        );
    })
    .await;
}

/// §5.6: `session.move` inserts immediately before `before_session_id`, the order is global,
/// the mover must be attached (`conflict` otherwise), and self-targets are `bad_request`.
#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn session_move_semantics() {
    live("tui-rex-cap-order", |mut c, created| async move {
        let a = two_pane_session(&mut c, &created, "tui-rex-cap-ord-a").await;
        let _b = two_pane_session(&mut c, &created, "tui-rex-cap-ord-b").await;
        let z = two_pane_session(&mut c, &created, "tui-rex-cap-ord-c").await;
        c.call(Move::new(&z).before_session_id(&a))
            .await
            .expect("session.move");

        let mut other = connect("tui-rex-cap-order-b")
            .await
            .unwrap()
            .expect("second client");
        let order = session_order(&mut other).await;
        let (iz, ia) = (
            order.iter().position(|s| *s == z),
            order.iter().position(|s| *s == a),
        );
        assert_eq!(
            iz.map(|i| i + 1),
            ia,
            "moved session sits directly before target, for all clients"
        );

        let code = api_code(other.call(Move::new(&a).before_session_id(&z)).await);
        assert_eq!(code, "conflict", "unattached session.move");
        let code = api_code(c.call(Move::new(&a).before_session_id(&a)).await);
        assert_eq!(code, "bad_request", "self-targeted session.move");
        // No `before_session_id` = move to the end (the drag "drop below the last row").
        c.call(Move::new(&a)).await.expect("session.move to end");
        assert_eq!(
            session_order(&mut c).await.last(),
            Some(&a),
            "moved to the end"
        );
    })
    .await;
}

#[tokio::test]
#[ignore = "creates sessions on the local Rex server"]
async fn shell_cwd_option_sets_new_window_and_split_working_directory() {
    use rexrs::api::{BlockMethod, session::NewSplit, terminal};
    live("tui-rex-cap-cwd", |mut c, created| async move {
        let sid = two_pane_session(&mut c, &created, "tui-rex-cap-cwd").await;
        let mut req = NewWindow::new(&sid);
        req.layout = Some(Layout::shell().cwd("/tmp"));
        req.focus = Some(true);
        let resp = c.call(req).await.expect("new_window with cwd");
        let bid = resp.block_ids[0].clone().unwrap();

        let mut split = NewSplit::new(
            &sid,
            Direction::Horizontal,
            Side::After,
            Layout::shell().cwd("/tmp"),
        );
        split.anchor_id = Some(bid.clone());
        let split_resp = c.call(split).await.expect("new_split with cwd");
        let split_bid = split_resp.block_ids[0].clone().unwrap();

        tokio::time::sleep(Duration::from_millis(300)).await;
        for b in [&bid, &split_bid] {
            let proc_resp = c
                .call(terminal::Process::new().on(&sid, b))
                .await
                .expect("terminal.process");
            let proc_val = serde_json::to_value(&proc_resp).unwrap();
            let parsed = tui_rex::rex::activity::parse_process_body(&proc_val);
            assert_eq!(parsed.cwd.as_deref(), Some("/tmp"));
        }
    })
    .await;
}
