//! Agents across all hosts, as shown in the sidebar and counted in the status bar.

use crate::{
    rex::{
        activity::{GotoEntry, ProgramState},
        host::HostSnapshot,
    },
    ui::terminal::{ellipsize, sanitize_label},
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

/// Title for the outer terminal's window or tab: `tui-rex: api-server (2 blocked)`. Counts the
/// focused pane too, because the title is read while looking elsewhere.
pub fn terminal_title(snap: &HostSnapshot) -> String {
    let mut title = "tui-rex".to_owned();
    if let Some(session) = snap.active_session_label.as_deref() {
        title.push_str(": ");
        // Leaves room for the counts.
        title.push_str(&ellipsize(session, 60));
    }
    if let Some(attention) = Counts::of(&snap.goto_entries).attention() {
        title.push_str(&format!(" ({attention})"));
    }
    sanitize_label(&title, 120)
}

/// How many panes are in each state.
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
        for e in entries {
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
    fn counts_and_title_name_what_needs_attention() {
        let entry = |state| GotoEntry {
            state,
            ..Default::default()
        };
        let c = Counts::of(&[
            entry(ProgramState::Blocked),
            entry(ProgramState::Error),
            entry(ProgramState::Working),
            entry(ProgramState::Idle),
        ]);
        assert_eq!(c.attention().as_deref(), Some("1 blocked · 1 failed"));
        assert_eq!(c.working, 1);
        assert_eq!(Counts::default().attention(), None);

        let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
        assert_eq!(terminal_title(&snap), "tui-rex");
        // Labels come from the server: no escape sequence may end the title early.
        snap.active_session_label = Some("api\x07\x1b]52;c;x".into());
        snap.goto_entries = vec![entry(ProgramState::Blocked)];
        assert_eq!(terminal_title(&snap), "tui-rex: api]52;c;x (1 blocked)");
        snap.active_session_label = Some("x".repeat(200));
        assert!(terminal_title(&snap).ends_with("… (1 blocked)"));
    }
}
