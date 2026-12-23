//! Agents across all hosts, as shown in the sidebar and counted in the status bar.

use crate::rex::{
    activity::{GotoEntry, ProgramState},
    host::HostSnapshot,
};

/// Panes whose program reports its status to Rex: those needing help first, else in tab order so
/// rows don't jump around while agents work.
pub fn agents(snap: &HostSnapshot) -> Vec<&GotoEntry> {
    let mut out: Vec<&GotoEntry> = snap
        .goto_entries
        .iter()
        .filter(|e| e.app_name.is_some())
        .collect();
    out.sort_by_key(|e| match e.state {
        ProgramState::Blocked => 0,
        ProgramState::Error => 1,
        _ => 2,
    });
    out
}

/// `pi · api-server · running tests`: the pane, its session, and what it is doing.
pub fn describe(e: &GotoEntry) -> String {
    let mut out = format!("{} · {}", e.block_label, e.session_label);
    if let Some(detail) = detail(e) {
        out.push_str(" · ");
        out.push_str(&detail);
    }
    out
}

/// The status message, else the state in words. Nothing for an idle pane.
pub fn detail(e: &GotoEntry) -> Option<String> {
    e.status_msg
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            (e.state != ProgramState::Idle).then(|| e.state.label(e.blocked_kind).to_owned())
        })
}

/// How many panes other than the focused one are in each state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub blocked: usize,
    pub failed: usize,
    pub done: usize,
    pub working: usize,
}

impl Counts {
    pub fn of<'a>(entries: impl IntoIterator<Item = &'a GotoEntry>) -> Self {
        let mut c = Self::default();
        for e in entries.into_iter().filter(|e| !e.is_active) {
            match e.state {
                ProgramState::Blocked => c.blocked += 1,
                ProgramState::Error => c.failed += 1,
                ProgramState::Done => c.done += 1,
                ProgramState::Working => c.working += 1,
                ProgramState::Idle => {}
            }
        }
        c
    }

    /// `2 blocked · 1 failed`: what "Jump to Pane Needing Attention" would visit.
    pub fn attention(&self) -> Option<String> {
        let parts: Vec<String> = [
            (self.blocked, "blocked"),
            (self.failed, "failed"),
            (self.done, "done"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, word)| format!("{n} {word}"))
        .collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_skip_the_focused_pane() {
        let entry = |state, is_active| GotoEntry {
            state,
            is_active,
            ..Default::default()
        };
        let c = Counts::of(&[
            entry(ProgramState::Blocked, true),
            entry(ProgramState::Blocked, false),
            entry(ProgramState::Error, false),
            entry(ProgramState::Working, false),
            entry(ProgramState::Idle, false),
        ]);
        assert_eq!(c.attention().as_deref(), Some("1 blocked · 1 failed"));
        assert_eq!(c.working, 1);
        assert_eq!(Counts::default().attention(), None);
    }
}
