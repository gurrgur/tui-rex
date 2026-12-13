//! Drop-target resolution for mouse drags (REDESIGN.md §5.3–§5.6). Pure: given what is dragged
//! and where the pointer is, say what releasing there would do and how to preview it.

use crate::{
    input::keys::InputAction,
    rex::host::{HostCommand, HostSnapshot},
    ui::layout::{ComputedLayout, DropPreview, rect_contains},
};
use ratatui::layout::Rect;
use rexrs::api::{Direction as SplitDirection, Side};

/// Pointer travel (cells) before a press becomes a drag; shorter = a click.
pub const DRAG_THRESHOLD: u16 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DragSource {
    Tab {
        host_id: String,
        session_id: String,
        window_id: String,
    },
    Session {
        host_id: String,
        session_id: String,
    },
    Pane {
        host_id: String,
        session_id: String,
        block_id: String,
    },
}

fn active_session(snap: &HostSnapshot) -> Option<&str> {
    snap.sessions
        .iter()
        .find(|s| s.active)
        .map(|s| s.session_id.as_str())
}

impl DragSource {
    /// Tab or pane under the pointer, captured with the host and session it lives in.
    pub fn tab(snap: &HostSnapshot, window_id: &str) -> Option<Self> {
        Some(Self::Tab {
            host_id: snap.host_id.clone(),
            session_id: active_session(snap)?.to_owned(),
            window_id: window_id.to_owned(),
        })
    }

    pub fn pane(snap: &HostSnapshot, block_id: &str) -> Option<Self> {
        Some(Self::Pane {
            host_id: snap.host_id.clone(),
            session_id: active_session(snap)?.to_owned(),
            block_id: block_id.to_owned(),
        })
    }

    /// The source still exists where it was picked up (same host, session, and id present).
    pub fn is_current(&self, snap: &HostSnapshot) -> bool {
        match self {
            Self::Tab {
                host_id,
                session_id,
                window_id,
            } => {
                *host_id == snap.host_id
                    && active_session(snap) == Some(session_id.as_str())
                    && snap.windows.iter().any(|w| w.window_id == *window_id)
            }
            Self::Pane {
                host_id,
                session_id,
                block_id,
            } => {
                *host_id == snap.host_id
                    && active_session(snap) == Some(session_id.as_str())
                    && (snap.panes.contains_key(block_id)
                        || snap
                            .target
                            .as_ref()
                            .is_some_and(|t| t.block_id == *block_id))
            }
            Self::Session {
                host_id,
                session_id,
            } => {
                snap.host_groups
                    .iter()
                    .filter(|g| g.host_id == *host_id)
                    .any(|g| g.sessions.iter().any(|s| s.session_id == *session_id))
                    || (*host_id == snap.host_id
                        && snap.sessions.iter().any(|s| s.session_id == *session_id))
            }
        }
    }
}

/// Where a pane drop lands relative to the target pane.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Zone {
    Center,
    Left,
    Right,
    Top,
    Bottom,
}

/// What releasing at the pointer would do.
#[derive(Clone, Debug)]
pub struct DropTarget {
    pub preview: DropPreview,
    /// `None` = invalid here (the preview says why).
    pub action: Option<InputAction>,
    /// Tab under a pane drag: peek at it after the dwell delay.
    pub dwell_window: Option<String>,
}

/// Panes smaller than this only offer the centre (swap).
const MIN_ZONED_W: u16 = 8;
const MIN_ZONED_H: u16 = 4;

/// Centre = inner 50% × 50%; otherwise the nearest edge (normalised), ties to left/right.
pub fn pane_zone(r: Rect, col: u16, row: u16) -> Zone {
    if r.width < MIN_ZONED_W || r.height < MIN_ZONED_H {
        return Zone::Center;
    }
    let fx = f64::from(col.saturating_sub(r.x)) / f64::from(r.width);
    let fy = f64::from(row.saturating_sub(r.y)) / f64::from(r.height);
    if (0.25..0.75).contains(&fx) && (0.25..0.75).contains(&fy) {
        return Zone::Center;
    }
    let horiz = if fx < 0.5 {
        (fx, Zone::Left)
    } else {
        (1.0 - fx, Zone::Right)
    };
    let vert = if fy < 0.5 {
        (fy, Zone::Top)
    } else {
        (1.0 - fy, Zone::Bottom)
    };
    if horiz.0 <= vert.0 { horiz.1 } else { vert.1 }
}

/// The half (or centre) of `r` a zone occupies, for shading.
fn zone_rect(r: Rect, zone: Zone) -> Rect {
    let (hw, hh) = (r.width / 2, r.height / 2);
    match zone {
        Zone::Center => Rect::new(r.x + r.width / 4, r.y + r.height / 4, hw.max(1), hh.max(1)),
        Zone::Left => Rect::new(r.x, r.y, hw.max(1), r.height),
        Zone::Right => Rect::new(r.x + r.width - hw.max(1), r.y, hw.max(1), r.height),
        Zone::Top => Rect::new(r.x, r.y, r.width, hh.max(1)),
        Zone::Bottom => Rect::new(r.x, r.y + r.height - hh.max(1), r.width, hh.max(1)),
    }
}

fn invalid(rect: Rect, why: &str) -> Option<DropTarget> {
    Some(DropTarget {
        preview: DropPreview {
            rect,
            marker: false,
            valid: false,
            label: format!("can't drop here: {why}"),
        },
        action: None,
        dwell_window: None,
    })
}

fn valid(rect: Rect, marker: bool, label: String, action: InputAction) -> Option<DropTarget> {
    Some(DropTarget {
        preview: DropPreview {
            rect,
            marker,
            valid: true,
            label,
        },
        action: Some(action),
        dwell_window: None,
    })
}

/// A window can't take another block once it holds the learned limit.
fn window_full(snap: &HostSnapshot, window_id: &str) -> bool {
    snap.block_limit.is_some_and(|limit| {
        snap.windows
            .iter()
            .any(|w| w.window_id == window_id && w.pane_count >= limit)
    })
}

fn window_label(snap: &HostSnapshot, window_id: &str) -> String {
    snap.windows
        .iter()
        .find(|w| w.window_id == window_id)
        .map_or_else(|| "tab".to_owned(), |w| w.label.clone())
}

/// Resolve the drop target for `source` at `(col, row)`. `peek` is the window currently drawn
/// instead of the active one (pane drags only). `None` = nothing to drop on (release cancels).
pub fn resolve(
    source: &DragSource,
    layout: &ComputedLayout,
    snap: &HostSnapshot,
    col: u16,
    row: u16,
    peek: Option<&str>,
) -> Option<DropTarget> {
    if !source.is_current(snap) {
        return None;
    }
    match source {
        DragSource::Tab { window_id, .. } => resolve_tab(window_id, layout, snap, col, row),
        DragSource::Session {
            host_id,
            session_id,
        } => resolve_session(host_id, session_id, layout, col, row),
        DragSource::Pane { block_id, .. } => resolve_pane(block_id, layout, snap, col, row, peek),
    }
}

fn resolve_tab(
    window_id: &str,
    layout: &ComputedLayout,
    snap: &HostSnapshot,
    col: u16,
    row: u16,
) -> Option<DropTarget> {
    if rect_contains(layout.tab_bar_rect, col, row) && !layout.tabs.is_empty() {
        // Insert before the first pill whose midpoint is right of the pointer.
        let idx = layout
            .tabs
            .iter()
            .position(|t| col < t.rect.x + t.rect.width / 2)
            .unwrap_or(layout.tabs.len());
        let marker_x = match layout.tabs.get(idx) {
            Some(t) => t.rect.x.saturating_sub(1).max(layout.tab_bar_rect.x),
            None => layout.tabs.last().map_or(0, |t| t.rect.x + t.rect.width),
        };
        let marker = Rect::new(marker_x, layout.tab_bar_rect.y, 1, 1);
        let src = layout.tabs.iter().position(|t| t.window_id == window_id)?;
        if idx == src || idx == src + 1 {
            return None;
        }
        let before = layout.tabs.get(idx).map(|t| t.window_id.clone());
        let label = match &before {
            Some(b) => format!("move tab before {}", window_label(snap, b)),
            None => "move tab to the end".to_owned(),
        };
        return valid(
            marker,
            true,
            label,
            InputAction::Host(HostCommand::MoveWindow {
                window_id: window_id.to_owned(),
                before_window_id: before,
            }),
        );
    }
    let hit = layout
        .sidebar_rows
        .iter()
        .find(|r| rect_contains(r.rect, col, row))?;
    if hit.host_id != snap.host_id {
        return invalid(hit.rect, "tabs can't move between hosts");
    }
    if snap
        .sessions
        .iter()
        .any(|s| s.active && s.session_id == hit.session_id)
    {
        return invalid(hit.rect, "the tab is already in this session");
    }
    let label = snap
        .sessions
        .iter()
        .find(|s| s.session_id == hit.session_id)
        .map_or_else(|| hit.session_id.clone(), |s| s.label.clone());
    valid(
        hit.rect,
        false,
        format!("move tab to session {label}"),
        InputAction::Host(HostCommand::TransferWindow {
            window_id: window_id.to_owned(),
            to_session_id: hit.session_id.clone(),
        }),
    )
}

fn resolve_session(
    host_id: &str,
    session_id: &str,
    layout: &ComputedLayout,
    col: u16,
    row: u16,
) -> Option<DropTarget> {
    let rows: Vec<_> = layout
        .sidebar_rows
        .iter()
        .filter(|r| r.host_id == host_id)
        .collect();
    let sidebar = layout.sidebar_rect?;
    if !rect_contains(sidebar, col, row) || rows.is_empty() {
        return None;
    }
    let other_host = layout
        .sidebar_rows
        .iter()
        .find(|r| r.host_id != host_id && rect_contains(r.rect, col, row))
        .map(|r| r.rect)
        .or_else(|| {
            layout
                .sidebar_hosts
                .iter()
                .find(|h| h.host_id != host_id && rect_contains(h.rect, col, row))
                .map(|h| h.rect)
        });
    if let Some(r) = other_host {
        return invalid(r, "sessions can't move between hosts");
    }
    // Only the band of the source host's rows (plus one row below its last) is a target.
    let (first, last) = (rows.first()?.rect, rows.last()?.rect);
    if row < first.y || row > last.y + 1 {
        return None;
    }
    // Insert before the row under the pointer, or at the end below the last row.
    let idx = rows
        .iter()
        .position(|r| row <= r.rect.y)
        .unwrap_or(rows.len());
    let src = rows.iter().position(|r| r.session_id == session_id)?;
    if idx == src || idx == src + 1 {
        return None;
    }
    let marker = match rows.get(idx) {
        Some(r) => r.rect,
        None => rows.last()?.rect,
    };
    let before = rows.get(idx).map(|r| r.session_id.clone());
    valid(
        Rect::new(marker.x, marker.y, marker.width, 1),
        false,
        match &before {
            Some(_) => "move session here (order is shared by all clients)".to_owned(),
            None => "move session to the end (order is shared by all clients)".to_owned(),
        },
        InputAction::HostTo {
            host_id: host_id.to_owned(),
            cmd: HostCommand::MoveSession {
                session_id: session_id.to_owned(),
                before_session_id: before,
            },
        },
    )
}

fn resolve_pane(
    block_id: &str,
    layout: &ComputedLayout,
    snap: &HostSnapshot,
    col: u16,
    row: u16,
    peek: Option<&str>,
) -> Option<DropTarget> {
    let active = snap
        .windows
        .iter()
        .find(|w| w.active)
        .map(|w| w.window_id.as_str());
    let source_closes = snap.windows.iter().any(|w| w.active && w.pane_count <= 1);
    let closes = if source_closes {
        " (closes this tab)"
    } else {
        ""
    };

    if let Some(tab) = layout.tabs.iter().find(|t| rect_contains(t.rect, col, row)) {
        if Some(tab.window_id.as_str()) == active {
            // Hovering the own tab ends a peek; dropping there does nothing.
            return Some(DropTarget {
                preview: DropPreview {
                    rect: tab.rect,
                    marker: false,
                    valid: false,
                    label: "the pane is already in this tab".to_owned(),
                },
                action: None,
                dwell_window: None,
            });
        }
        if window_full(snap, &tab.window_id) {
            return invalid(tab.rect, "tab is full");
        }
        let anchor = snap
            .windows
            .iter()
            .find(|w| w.window_id == tab.window_id)
            .and_then(|w| w.anchor_block_id.clone());
        let Some(anchor) = anchor else {
            return invalid(tab.rect, "tab has no tiled panes");
        };
        let mut t = valid(
            tab.rect,
            false,
            format!(
                "move pane to tab {} (hold to open it){closes}",
                window_label(snap, &tab.window_id)
            ),
            InputAction::Host(HostCommand::MoveBlock {
                block_id: block_id.to_owned(),
                anchor_block_id: anchor,
                direction: SplitDirection::Horizontal,
                side: Side::After,
            }),
        )?;
        t.dwell_window = Some(tab.window_id.clone());
        return Some(t);
    }
    if layout
        .new_tab_btn
        .is_some_and(|r| rect_contains(r, col, row))
    {
        return invalid(
            layout.new_tab_btn?,
            "moving a pane to a new tab needs rex support",
        );
    }
    if let Some(r) = layout
        .sidebar_rows
        .iter()
        .find(|r| rect_contains(r.rect, col, row))
    {
        return invalid(r.rect, "moving a pane to another session needs rex support");
    }
    let pane = layout
        .panes
        .iter()
        .find(|p| rect_contains(p.outer_rect, col, row))?;
    if pane.block_id == block_id {
        return None;
    }
    let peeking = peek.is_some_and(|w| Some(w) != active);
    if peeking && peek.is_some_and(|w| window_full(snap, w)) {
        return invalid(pane.outer_rect, "tab is full");
    }
    // Peeked panes have no swap: the centre (and small panes) insert to the right instead.
    let zone = match pane_zone(pane.outer_rect, col, row) {
        Zone::Center if peeking => Zone::Right,
        z => z,
    };
    let target = snap
        .panes
        .get(&pane.block_id)
        .map(|p| p.label.clone())
        .or_else(|| {
            snap.goto_entries
                .iter()
                .find(|e| e.block_id == pane.block_id)
                .map(|e| e.block_label.clone())
        })
        .unwrap_or_else(|| "pane".to_owned());
    let (direction, side, label) = match zone {
        Zone::Center => {
            return valid(
                zone_rect(pane.outer_rect, zone),
                false,
                format!("swap with {target}"),
                InputAction::Host(HostCommand::SwapBlocks {
                    block_id: block_id.to_owned(),
                    other_block_id: pane.block_id.clone(),
                }),
            );
        }
        Zone::Left => (SplitDirection::Horizontal, Side::Before, "left of"),
        Zone::Right => (SplitDirection::Horizontal, Side::After, "right of"),
        Zone::Top => (SplitDirection::Vertical, Side::Before, "above"),
        Zone::Bottom => (SplitDirection::Vertical, Side::After, "below"),
    };
    valid(
        zone_rect(pane.outer_rect, zone),
        false,
        format!(
            "insert {label} {target}{}",
            if peeking { closes } else { "" }
        ),
        InputAction::Host(HostCommand::MoveBlock {
            block_id: block_id.to_owned(),
            anchor_block_id: pane.block_id.clone(),
            direction,
            side,
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zones_center_edges_ties_and_small_panes() {
        let r = Rect::new(0, 0, 40, 20);
        assert_eq!(pane_zone(r, 20, 10), Zone::Center);
        assert_eq!(pane_zone(r, 1, 10), Zone::Left);
        assert_eq!(pane_zone(r, 38, 10), Zone::Right);
        assert_eq!(pane_zone(r, 20, 1), Zone::Top);
        assert_eq!(pane_zone(r, 20, 18), Zone::Bottom);
        // Corner: equal normalised distance -> left/right wins.
        assert_eq!(pane_zone(r, 0, 0), Zone::Left);
        assert_eq!(pane_zone(Rect::new(0, 0, 7, 20), 0, 10), Zone::Center);
        assert_eq!(pane_zone(Rect::new(0, 0, 40, 3), 0, 1), Zone::Center);
    }

    #[test]
    fn session_reorder_inserts_before_rows_and_ignores_no_ops() {
        use crate::ui::layout::SidebarRowSlot;
        let mut layout = ComputedLayout {
            sidebar_rect: Some(Rect::new(0, 0, 20, 10)),
            ..Default::default()
        };
        for (i, sid) in ["s1", "s2", "s3"].iter().enumerate() {
            layout.sidebar_rows.push(SidebarRowSlot {
                host_id: "local".into(),
                session_id: (*sid).into(),
                rect: Rect::new(0, 1 + i as u16, 20, 1),
            });
        }
        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        snap.host_id = "local".into();
        for sid in ["s1", "s2", "s3"] {
            snap.sessions.push(crate::rex::state::SessionItem {
                session_id: sid.into(),
                label: sid.into(),
                active: sid == "s1",
                state: crate::rex::activity::ProgramState::Idle,
                attention_state: None,
                blocked_kind: None,
                progress: None,
                unseen_bell: false,
                attention_count: 0,
            });
        }
        let src = DragSource::Session {
            host_id: "local".into(),
            session_id: "s3".into(),
        };
        let t = resolve(&src, &layout, &snap, 3, 1, None).expect("drop before s1");
        assert!(matches!(
            t.action,
            Some(InputAction::HostTo { cmd: HostCommand::MoveSession { ref session_id, before_session_id: Some(ref b) }, .. })
                if session_id == "s3" && b == "s1"
        ));
        assert!(
            resolve(&src, &layout, &snap, 3, 3, None).is_none(),
            "own row"
        );
        assert!(
            resolve(&src, &layout, &snap, 3, 8, None).is_none(),
            "end = already last"
        );
        let first = DragSource::Session {
            host_id: "local".into(),
            session_id: "s1".into(),
        };
        let t = resolve(&first, &layout, &snap, 3, 4, None).expect("to the end");
        assert!(matches!(
            t.action,
            Some(InputAction::HostTo {
                cmd: HostCommand::MoveSession {
                    before_session_id: None,
                    ..
                },
                ..
            })
        ));
    }
}
