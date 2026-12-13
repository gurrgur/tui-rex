//! Step 0 of REDESIGN.md: pin down the rex server behaviour the mouse redesign relies on.
//! Each assertion documents one server semantic; a failure means REDESIGN.md §5 needs revisiting.
//! Skips (passes) when no local rex server is reachable.

use rexrs::api::{
    Direction, Layout, Side,
    session::{
        Attach, Create, CreateInitialWindow, Destroy, FocusWindow, List, Move, MoveBlock, NewWindow,
        TransferWindow, View, ViewLayoutNode, ViewResponse,
    },
};
use rtui::rex::transport::{ControlClient, connect_control, default_local_endpoint, default_socket_path};

async fn connect(name: &str) -> Option<ControlClient> {
    if !default_socket_path().exists() {
        eprintln!("skipping: no local rex socket");
        return None;
    }
    match connect_control(&default_local_endpoint(), name, None).await {
        Ok(c) => Some(c),
        Err(err) => {
            eprintln!("skipping: cannot connect to local rex: {err:#}");
            None
        }
    }
}

/// Creates a session whose single window holds two side-by-side shells.
async fn two_pane_session(c: &mut ControlClient, label: &str) -> String {
    let mut create = Create::new();
    create.label = Some(label.to_owned());
    create.initial_windows = vec![CreateInitialWindow::new().layout(Layout::split(
        Direction::Horizontal,
        Layout::shell(),
        Layout::shell(),
    ))];
    let sid = c.call(create).await.expect("create session").session_id;
    c.call(Attach::new(&sid)).await.expect("attach");
    sid
}

async fn new_window(c: &mut ControlClient, sid: &str) -> String {
    let mut req = NewWindow::new(sid);
    req.layout = Some(Layout::shell());
    req.focus = Some(false);
    c.call(req).await.expect("new window").window_id.expect("window id")
}

async fn view(c: &mut ControlClient, sid: &str) -> ViewResponse {
    c.call(View::new(sid)).await.expect("view")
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

fn api_code(err: &rexrs::Error) -> String {
    err.api().map(|e| e.code().to_owned()).unwrap_or_else(|| format!("non-api: {err}"))
}

async fn destroy(c: &mut ControlClient, sid: &str) {
    let _ = c.call(Attach::new(sid)).await;
    let _ = c.call(Destroy::new(sid)).await;
}

/// §5.4: a pane can be moved into another window of the same session; an unfocused move leaves
/// the active window alone (peek relies on this); emptying a window closes it.
#[tokio::test]
async fn move_block_across_windows_in_session() {
    let Some(mut c) = connect("rtui-cap-move").await else { return };
    let sid = two_pane_session(&mut c, "rtui-cap-move").await;
    let result = async {
        let target_win = new_window(&mut c, &sid).await;
        let v = view(&mut c, &sid).await;
        let active_before = v.active_window_id.clone();
        let wins = windows(&v);
        let (src_win, src_blocks) = wins[0].clone();
        let focused = v.windows[0].focused_block_id.clone();
        let unfocused = src_blocks.iter().find(|b| Some(*b) != focused.as_ref()).unwrap().clone();
        let anchor = wins.iter().find(|(w, _)| *w == target_win).unwrap().1[0].clone();

        let mut mv = MoveBlock::new(&sid, &unfocused, &anchor).direction(Direction::Vertical);
        mv.side = Some(Side::Before);
        c.call(mv).await.map_err(|e| format!("move_block across windows: {e}"))?;

        let v = view(&mut c, &sid).await;
        let wins = windows(&v);
        let target = &wins.iter().find(|(w, _)| *w == target_win).unwrap().1;
        assert_eq!(target, &vec![unfocused.clone(), anchor.clone()], "inserted before anchor");
        assert_eq!(v.active_window_id, active_before, "unfocused move keeps active window");

        // Moving the last remaining block out of the source window closes that window.
        let last = wins.iter().find(|(w, _)| *w == src_win).unwrap().1[0].clone();
        c.call(MoveBlock::new(&sid, &last, &anchor))
            .await
            .map_err(|e| format!("move last block: {e}"))?;
        let v = view(&mut c, &sid).await;
        assert!(
            windows(&v).iter().all(|(w, _)| *w != src_win),
            "emptied source window is closed"
        );
        Ok::<_, String>(())
    }
    .await;
    destroy(&mut c, &sid).await;
    result.unwrap();
}

/// §5.4: cross-session pane moves are not possible (blocked on `session.transfer_block`).
#[tokio::test]
async fn move_block_rejects_cross_session_anchor() {
    let Some(mut c) = connect("rtui-cap-xsession").await else { return };
    let a = two_pane_session(&mut c, "rtui-cap-xs-a").await;
    let b = two_pane_session(&mut c, "rtui-cap-xs-b").await;
    let result = async {
        let block = windows(&view(&mut c, &a).await)[0].1[0].clone();
        let anchor = windows(&view(&mut c, &b).await)[0].1[0].clone();
        for sid in [&a, &b] {
            let err = c
                .call(MoveBlock::new(sid, &block, &anchor))
                .await
                .err()
                .ok_or_else(|| format!("move_block in {sid} unexpectedly succeeded across sessions"))?;
            assert_eq!(api_code(&err), "not_found", "cross-session move_block via {sid}");
        }
        Ok::<_, String>(())
    }
    .await;
    destroy(&mut c, &a).await;
    destroy(&mut c, &b).await;
    result.unwrap();
}

/// §5.4: the active window is shared session state, so drag peeking must stay client-local.
#[tokio::test]
async fn focus_window_is_shared_between_clients() {
    let Some(mut c) = connect("rtui-cap-focus-a").await else { return };
    let Some(mut other) = connect("rtui-cap-focus-b").await else { return };
    let sid = two_pane_session(&mut c, "rtui-cap-focus").await;
    let result = async {
        other.call(Attach::new(&sid)).await.map_err(|e| format!("attach other: {e}"))?;
        let win = new_window(&mut c, &sid).await;
        c.call(FocusWindow::new(&sid, &win)).await.map_err(|e| format!("focus_window: {e}"))?;
        let seen = view(&mut other, &sid).await.active_window_id;
        assert_eq!(seen.as_deref(), Some(win.as_str()), "other client sees new active window");
        Ok::<_, String>(())
    }
    .await;
    destroy(&mut c, &sid).await;
    result.unwrap();
}

/// §5.6: transferring a session's last window leaves the source session alive and empty.
#[tokio::test]
async fn transfer_last_window_keeps_source_session() {
    let Some(mut c) = connect("rtui-cap-transfer").await else { return };
    let a = two_pane_session(&mut c, "rtui-cap-tr-a").await;
    let b = two_pane_session(&mut c, "rtui-cap-tr-b").await;
    let result = async {
        let win = windows(&view(&mut c, &a).await)[0].0.clone();
        c.call(TransferWindow::new(&a, &win, &b))
            .await
            .map_err(|e| format!("transfer_window: {e}"))?;
        let in_b = windows(&view(&mut c, &b).await).iter().any(|(w, _)| *w == win);
        assert!(in_b, "window arrives in target session");
        let sessions = c.call(List::new()).await.map_err(|e| format!("list: {e}"))?.sessions;
        assert!(sessions.iter().any(|s| s.session_id == a), "source session survives");
        assert!(windows(&view(&mut c, &a).await).is_empty(), "source session has no windows");
        Ok::<_, String>(())
    }
    .await;
    destroy(&mut c, &a).await;
    destroy(&mut c, &b).await;
    result.unwrap();
}

/// §5.6: `session.move` inserts before `before_session_id` (global order) and rejects self-targets.
#[tokio::test]
async fn session_move_inserts_before_and_rejects_self() {
    let Some(mut c) = connect("rtui-cap-order").await else { return };
    let a = two_pane_session(&mut c, "rtui-cap-ord-a").await;
    let b = two_pane_session(&mut c, "rtui-cap-ord-b").await;
    let result = async {
        c.call(Move::new(&b).before_session_id(&a))
            .await
            .map_err(|e| format!("session.move: {e}"))?;
        let order: Vec<String> = c
            .call(List::new())
            .await
            .map_err(|e| format!("list: {e}"))?
            .sessions
            .into_iter()
            .map(|s| s.session_id)
            .filter(|s| *s == a || *s == b)
            .collect();
        assert_eq!(order, vec![b.clone(), a.clone()], "b now precedes a");
        let err = c
            .call(Move::new(&a).before_session_id(&a))
            .await
            .err()
            .ok_or("self-targeted session.move unexpectedly succeeded")?;
        assert_eq!(api_code(&err), "bad_request", "self-targeted session.move");
        Ok::<_, String>(())
    }
    .await;
    destroy(&mut c, &a).await;
    destroy(&mut c, &b).await;
    result.unwrap();
}
