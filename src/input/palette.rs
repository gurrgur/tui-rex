//! Command palette (REDESIGN.md §4): one overlay with three views.
//! - commands (`>` prefix): every enabled registry command with its chord
//! - goto (no prefix): every pane across hosts and sessions
//! - destinations: where "Move Pane to…" / "Move Tab to Session…" can send their target

use crate::{
    commands::{Command, Target, chord_label},
    rex::{
        activity::{GotoEntry, GotoFilter, fields_match_score},
        host::{HostCommand, HostSnapshot},
    },
};
use rexrs::api::{Direction as SplitDirection, Side};

/// What a destination picker moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Dest {
    PaneToTab { block_id: String },
    TabToSession { window_id: String },
}

#[derive(Clone, Debug)]
pub enum PaletteEntry {
    Command {
        cmd: Command,
        title: String,
        category: &'static str,
        chord: Option<String>,
    },
    Goto(GotoEntry),
    Destination {
        key: String,
        label: String,
        action: HostCommand,
    },
    /// A session without known panes (empty, or not hydrated yet), so it stays reachable.
    Session {
        host_id: String,
        session_id: String,
        label: String,
    },
}

impl PaletteEntry {
    /// Stable identity used to keep the selection across re-filtering.
    pub fn key(&self) -> String {
        match self {
            Self::Command { cmd, .. } => format!("cmd:{}", cmd.id()),
            Self::Goto(e) => format!("goto:{}:{}", e.host_id, e.block_id),
            Self::Destination { key, .. } => format!("dest:{key}"),
            Self::Session {
                host_id,
                session_id,
                ..
            } => format!("session:{host_id}:{session_id}"),
        }
    }
}

pub fn title(query: &str, dest: Option<&Dest>) -> &'static str {
    match dest {
        Some(Dest::PaneToTab { .. }) => " Move Pane to Tab ",
        Some(Dest::TabToSession { .. }) => " Move Tab to Session ",
        None if query.starts_with('>') => " Commands ",
        None => " Go to Pane ",
    }
}

/// Entries for the palette's current view, best matches first.
pub fn entries(
    query: &str,
    filter: GotoFilter,
    dest: Option<&Dest>,
    snap: &HostSnapshot,
) -> Vec<PaletteEntry> {
    if let Some(dest) = dest {
        return ranked(destinations(dest, snap), query, |e| match e {
            PaletteEntry::Destination { label, .. } => vec![label.clone()],
            _ => Vec::new(),
        });
    }
    if let Some(q) = query.strip_prefix('>') {
        let cmds = Command::ALL
            .iter()
            .filter(|c| **c != Command::PaletteCommands && c.enabled(&Target::Focused, snap))
            .map(|&cmd| PaletteEntry::Command {
                cmd,
                title: cmd.menu_title(&Target::Focused, snap),
                category: cmd.spec().category.label(),
                chord: chord_label(cmd),
            })
            .collect();
        return ranked(cmds, q, |e| match e {
            PaletteEntry::Command {
                cmd,
                title,
                category,
                ..
            } => {
                vec![title.clone(), category.to_string(), cmd.id().to_owned()]
            }
            _ => Vec::new(),
        });
    }
    let mut scored: Vec<(u8, usize, &GotoEntry)> = snap
        .goto_entries
        .iter()
        .enumerate()
        .filter(|(_, e)| filter.matches(e.state))
        .filter_map(|(i, e)| e.match_score(query).map(|s| (s, i, e)))
        .collect();
    scored.sort_by_key(|(s, i, _)| (*s, *i));
    let mut out: Vec<PaletteEntry> = scored
        .into_iter()
        .map(|(_, _, e)| PaletteEntry::Goto(e.clone()))
        .collect();
    if filter == GotoFilter::All {
        let sessions: Vec<(&str, &crate::rex::state::SessionItem)> = if snap.host_groups.len() > 1 {
            snap.host_groups
                .iter()
                .flat_map(|g| g.sessions.iter().map(move |s| (g.host_id.as_str(), s)))
                .collect()
        } else {
            snap.sessions
                .iter()
                .map(|s| (snap.host_id.as_str(), s))
                .collect()
        };
        let paneless = sessions.into_iter().filter(|(h, s)| {
            !snap
                .goto_entries
                .iter()
                .any(|e| e.host_id == *h && e.session_id == s.session_id)
        });
        out.extend(ranked(
            paneless
                .map(|(h, s)| PaletteEntry::Session {
                    host_id: h.to_owned(),
                    session_id: s.session_id.clone(),
                    label: s.label.clone(),
                })
                .collect(),
            query,
            |e| match e {
                PaletteEntry::Session { label, .. } => vec![label.clone()],
                _ => Vec::new(),
            },
        ));
    }
    out
}

fn ranked(
    items: Vec<PaletteEntry>,
    query: &str,
    fields: impl Fn(&PaletteEntry) -> Vec<String>,
) -> Vec<PaletteEntry> {
    let mut scored: Vec<(u8, usize, PaletteEntry)> = items
        .into_iter()
        .enumerate()
        .filter_map(|(i, e)| {
            let f = fields(&e);
            let refs: Vec<&str> = f.iter().map(String::as_str).collect();
            fields_match_score(&refs, query).map(|s| (s, i, e))
        })
        .collect();
    scored.sort_by_key(|(s, i, _)| (*s, *i));
    scored.into_iter().map(|(_, _, e)| e).collect()
}

fn destinations(dest: &Dest, snap: &HostSnapshot) -> Vec<PaletteEntry> {
    match dest {
        Dest::PaneToTab { block_id } => snap
            .windows
            .iter()
            .enumerate()
            .filter(|(_, w)| !w.active)
            .filter_map(|(i, w)| {
                Some(PaletteEntry::Destination {
                    key: w.window_id.clone(),
                    label: format!("{}: {}", i + 1, w.label),
                    action: HostCommand::MoveBlock {
                        block_id: block_id.clone(),
                        anchor_block_id: w.anchor_block_id.clone()?,
                        direction: SplitDirection::Horizontal,
                        side: Side::After,
                    },
                })
            })
            .collect(),
        Dest::TabToSession { window_id } => snap
            .sessions
            .iter()
            .filter(|s| !s.active)
            .map(|s| PaletteEntry::Destination {
                key: s.session_id.clone(),
                label: s.label.clone(),
                action: HostCommand::TransferWindow {
                    window_id: window_id.clone(),
                    to_session_id: s.session_id.clone(),
                },
            })
            .collect(),
    }
}

/// Index of `selected` in `entries`, else the first row.
pub fn selected_index(entries: &[PaletteEntry], selected: Option<&str>) -> usize {
    selected
        .and_then(|k| entries.iter().position(|e| e.key() == k))
        .unwrap_or(0)
}
