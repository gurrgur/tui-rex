//! Command registry: the single list of user actions shared by the keymap,
//! the command palette and context menus. Execution lives in `InputRouter::run_command`.

use crate::{rex::host::HostSnapshot, ui::layout::NavDirection};
use std::{collections::HashMap, sync::OnceLock};

static CHORD_LABELS: OnceLock<HashMap<Command, String>> = OnceLock::new();

/// Record the effective keymap's display labels once at startup (palette and hints read them).
pub fn set_chord_labels(labels: HashMap<Command, String>) {
    let _ = CHORD_LABELS.set(labels);
}

/// How to trigger `cmd`: its chord, else its palette title.
pub fn key_hint(cmd: Command) -> String {
    chord_label(cmd).unwrap_or_else(|| cmd.spec().title.to_owned())
}

/// The chord bound to `cmd`, for display (`ctrl+shift+t`).
pub fn chord_label(cmd: Command) -> Option<String> {
    CHORD_LABELS.get()?.get(&cmd).cloned()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Category {
    Pane,
    Tab,
    Session,
    View,
    Host,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Self::Pane => "Pane",
            Self::Tab => "Tab",
            Self::Session => "Session",
            Self::View => "View",
            Self::Host => "Host",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Command {
    PaletteCommands,
    PaletteGoto,
    PaneSplitRight,
    PaneSplitDown,
    PaneClose,
    PaneToggleZoom,
    PaneFloat,
    PaneFocus(NavDirection),
    PaneSwap(NavDirection),
    PaneResize,
    PaneMoveTo,
    PaneCopyMode,
    PaneYankScreen,
    PaneDisown,
    PaneUndoClose,
    PaneNextAttention,
    PaneFocusBack,
    PaneSendNextKey,
    TabNew,
    TabClose,
    TabRename,
    TabNext,
    TabPrev,
    TabLast,
    /// 1-based tab index (1..=9).
    TabSelect(u8),
    TabMoveLeft,
    TabMoveRight,
    TabMoveToSession,
    SessionNew,
    SessionRename,
    SessionDestroy,
    ViewToggleSidebar,
    ViewToggleAgents,
    ViewSettings,
    HostRetry,
    HostDetach,
}

/// What a command acts on. Menus and drags capture explicit IDs; keys and the palette act on
/// the focused pane / active tab / active session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Focused,
    Block {
        block_id: String,
        label: String,
    },
    Window {
        window_id: String,
        label: String,
    },
    Session {
        host_id: String,
        session_id: String,
        label: String,
    },
}

pub struct Spec {
    pub id: &'static str,
    pub title: &'static str,
    pub category: Category,
    pub default_keys: &'static [&'static str],
}

use Category as C;
use NavDirection::{Down, Left, Right, Up};

const fn spec(
    id: &'static str,
    title: &'static str,
    category: Category,
    default_keys: &'static [&'static str],
) -> Spec {
    Spec {
        id,
        title,
        category,
        default_keys,
    }
}

impl Command {
    pub const ALL: &'static [Command] = &[
        Command::PaletteCommands,
        Command::PaletteGoto,
        Command::PaneSplitRight,
        Command::PaneSplitDown,
        Command::PaneClose,
        Command::PaneToggleZoom,
        Command::PaneFloat,
        Command::PaneFocus(Left),
        Command::PaneFocus(Down),
        Command::PaneFocus(Up),
        Command::PaneFocus(Right),
        Command::PaneSwap(Left),
        Command::PaneSwap(Down),
        Command::PaneSwap(Up),
        Command::PaneSwap(Right),
        Command::PaneResize,
        Command::PaneMoveTo,
        Command::PaneCopyMode,
        Command::PaneYankScreen,
        Command::PaneDisown,
        Command::PaneUndoClose,
        Command::PaneNextAttention,
        Command::PaneFocusBack,
        Command::PaneSendNextKey,
        Command::TabNew,
        Command::TabClose,
        Command::TabRename,
        Command::TabNext,
        Command::TabPrev,
        Command::TabLast,
        Command::TabSelect(1),
        Command::TabSelect(2),
        Command::TabSelect(3),
        Command::TabSelect(4),
        Command::TabSelect(5),
        Command::TabSelect(6),
        Command::TabSelect(7),
        Command::TabSelect(8),
        Command::TabSelect(9),
        Command::TabMoveLeft,
        Command::TabMoveRight,
        Command::TabMoveToSession,
        Command::SessionNew,
        Command::SessionRename,
        Command::SessionDestroy,
        Command::ViewToggleSidebar,
        Command::ViewToggleAgents,
        Command::ViewSettings,
        Command::HostRetry,
        Command::HostDetach,
    ];

    pub fn spec(self) -> Spec {
        match self {
            Self::PaletteCommands => spec(
                "palette.commands",
                "Show All Commands",
                C::View,
                &["ctrl+shift+p", "alt+shift+p"],
            ),
            Self::PaletteGoto => spec("palette.goto", "Go to Pane…", C::View, &["ctrl+shift+g"]),
            Self::PaneSplitRight => spec(
                "pane.split_right",
                "Split Pane Right",
                C::Pane,
                &["ctrl+shift+d"],
            ),
            Self::PaneSplitDown => spec(
                "pane.split_down",
                "Split Pane Down",
                C::Pane,
                &["ctrl+shift+e"],
            ),
            Self::PaneClose => spec("pane.close", "Close Pane", C::Pane, &["ctrl+shift+w"]),
            Self::PaneToggleZoom => spec(
                "pane.toggle_zoom",
                "Maximize / Restore Pane",
                C::Pane,
                &["ctrl+shift+z"],
            ),
            Self::PaneFloat => spec("pane.float", "Float Pane / Minimize Layer", C::Pane, &[]),
            Self::PaneFocus(Left) => spec(
                "pane.focus_left",
                "Focus Pane Left",
                C::Pane,
                &["ctrl+shift+left"],
            ),
            Self::PaneFocus(Down) => spec(
                "pane.focus_down",
                "Focus Pane Below",
                C::Pane,
                &["ctrl+shift+down"],
            ),
            Self::PaneFocus(Up) => spec(
                "pane.focus_up",
                "Focus Pane Above",
                C::Pane,
                &["ctrl+shift+up"],
            ),
            Self::PaneFocus(Right) => spec(
                "pane.focus_right",
                "Focus Pane Right",
                C::Pane,
                &["ctrl+shift+right"],
            ),
            Self::PaneSwap(Left) => spec("pane.swap_left", "Swap Pane Left", C::Pane, &[]),
            Self::PaneSwap(Down) => spec("pane.swap_down", "Swap Pane Down", C::Pane, &[]),
            Self::PaneSwap(Up) => spec("pane.swap_up", "Swap Pane Up", C::Pane, &[]),
            Self::PaneSwap(Right) => spec("pane.swap_right", "Swap Pane Right", C::Pane, &[]),
            Self::PaneResize => spec("pane.resize", "Resize Pane…", C::Pane, &[]),
            Self::PaneMoveTo => spec("pane.move_to", "Move Pane to…", C::Pane, &[]),
            Self::PaneCopyMode => spec(
                "pane.copy_mode",
                "Copy Mode",
                C::Pane,
                &["ctrl+shift+space"],
            ),
            Self::PaneYankScreen => spec("pane.yank_screen", "Yank Visible Screen", C::Pane, &[]),
            Self::PaneDisown => spec("pane.disown", "Disown Pane", C::Pane, &[]),
            Self::PaneUndoClose => {
                spec("pane.undo_close", "Undo Close", C::Pane, &["ctrl+shift+u"])
            }
            Self::PaneNextAttention => spec(
                "pane.next_attention",
                "Jump to Pane Needing Attention",
                C::Pane,
                &["ctrl+shift+a"],
            ),
            Self::PaneFocusBack => spec("pane.focus_back", "Focus Previous Pane", C::Pane, &[]),
            Self::PaneSendNextKey => {
                spec("pane.send_next_key", "Send Next Key to Pane", C::Pane, &[])
            }
            Self::TabNew => spec("tab.new", "New Tab", C::Tab, &["ctrl+shift+t"]),
            Self::TabClose => spec("tab.close", "Close Tab", C::Tab, &[]),
            Self::TabRename => spec("tab.rename", "Rename Tab", C::Tab, &[]),
            Self::TabNext => spec("tab.next", "Next Tab", C::Tab, &["ctrl+shift+pagedown"]),
            Self::TabPrev => spec("tab.prev", "Previous Tab", C::Tab, &["ctrl+shift+pageup"]),
            Self::TabLast => spec("tab.last", "Last Used Tab", C::Tab, &[]),
            Self::TabSelect(n) => {
                const IDS: [&str; 9] = [
                    "tab.select_1",
                    "tab.select_2",
                    "tab.select_3",
                    "tab.select_4",
                    "tab.select_5",
                    "tab.select_6",
                    "tab.select_7",
                    "tab.select_8",
                    "tab.select_9",
                ];
                const TITLES: [&str; 9] = [
                    "Select Tab 1",
                    "Select Tab 2",
                    "Select Tab 3",
                    "Select Tab 4",
                    "Select Tab 5",
                    "Select Tab 6",
                    "Select Tab 7",
                    "Select Tab 8",
                    "Select Tab 9",
                ];
                let i = usize::from(n.clamp(1, 9) - 1);
                spec(IDS[i], TITLES[i], C::Tab, &[])
            }
            Self::TabMoveLeft => spec("tab.move_left", "Move Tab Left", C::Tab, &[]),
            Self::TabMoveRight => spec("tab.move_right", "Move Tab Right", C::Tab, &[]),
            Self::TabMoveToSession => {
                spec("tab.move_to_session", "Move Tab to Session…", C::Tab, &[])
            }
            Self::SessionNew => spec("session.new", "New Session", C::Session, &["ctrl+shift+n"]),
            Self::SessionRename => spec("session.rename", "Rename Session", C::Session, &[]),
            Self::SessionDestroy => spec("session.destroy", "Destroy Session", C::Session, &[]),
            Self::ViewToggleSidebar => spec(
                "view.toggle_sidebar",
                "Toggle Sidebar",
                C::View,
                &["ctrl+shift+b"],
            ),
            Self::ViewToggleAgents => spec(
                "view.toggle_agents",
                "Collapse / Expand Agents List",
                C::View,
                &[],
            ),
            Self::ViewSettings => spec("view.settings", "Settings…", C::View, &["ctrl+,"]),
            Self::HostRetry => spec("host.retry", "Retry Connection", C::Host, &[]),
            Self::HostDetach => spec("host.detach", "Detach", C::Host, &["ctrl+shift+q"]),
        }
    }

    pub fn id(self) -> &'static str {
        self.spec().id
    }

    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|c| c.id() == id)
    }

    /// Title reflecting the target's current state (menus and palette rows).
    pub fn menu_title(self, target: &Target, snap: &HostSnapshot) -> String {
        let block = resolve_block(target, snap);
        match self {
            Self::PaneToggleZoom => {
                let zoomed = block.is_some_and(|b| {
                    snap.zoomed_block_id.as_deref() == Some(b)
                        || snap.floating_zoomed_block_id.as_deref() == Some(b)
                });
                if zoomed {
                    "Restore Pane"
                } else {
                    "Maximize Pane"
                }
                .into()
            }
            Self::PaneFloat => {
                let floating = block
                    .and_then(|b| snap.panes.get(b))
                    .is_some_and(|p| p.floating_layer_id.is_some());
                if floating {
                    "Minimize Layer"
                } else {
                    "Float Pane"
                }
                .into()
            }
            _ => self.spec().title.into(),
        }
    }

    /// Whether the command applies to `target` in `snap` (palette and menus hide it otherwise).
    pub fn enabled(self, target: &Target, snap: &HostSnapshot) -> bool {
        let block = resolve_block(target, snap);
        let terminal_block = block.is_some_and(|b| {
            snap.panes.get(b).map_or(
                snap.target
                    .as_ref()
                    .is_some_and(|t| t.block_id == b && t.is_terminal),
                |p| p.is_terminal,
            )
        });
        let window_pos = resolve_window(target, snap)
            .and_then(|w| snap.windows.iter().position(|t| t.window_id == w));
        match self {
            Self::PaneSplitRight
            | Self::PaneSplitDown
            | Self::PaneClose
            | Self::PaneToggleZoom
            | Self::PaneFloat
            | Self::PaneFocus(_)
            | Self::PaneSwap(_)
            | Self::PaneResize
            | Self::PaneSendNextKey => block.is_some(),
            Self::PaneMoveTo => block.is_some() && snap.windows.len() > 1,
            Self::PaneCopyMode | Self::PaneYankScreen | Self::PaneDisown => terminal_block,
            Self::TabClose | Self::TabRename => window_pos.is_some(),
            Self::TabNext | Self::TabPrev | Self::TabLast => snap.windows.len() > 1,
            Self::TabSelect(n) => usize::from(n) <= snap.windows.len(),
            Self::TabMoveLeft => window_pos.is_some_and(|p| p > 0),
            Self::TabMoveRight => window_pos.is_some_and(|p| p + 1 < snap.windows.len()),
            Self::TabMoveToSession => window_pos.is_some() && snap.sessions.len() > 1,
            Self::SessionRename | Self::SessionDestroy => {
                matches!(target, Target::Session { .. }) || snap.sessions.iter().any(|s| s.active)
            }
            _ => true,
        }
    }
}

/// Whether an explicit target still exists in `snap` (menus capture targets before running).
pub fn target_exists(target: &Target, snap: &HostSnapshot) -> bool {
    match target {
        Target::Focused => true,
        Target::Block { block_id, .. } => {
            snap.panes.contains_key(block_id)
                || snap
                    .target
                    .as_ref()
                    .is_some_and(|t| t.block_id == *block_id)
        }
        Target::Window { window_id, .. } => snap.windows.iter().any(|w| w.window_id == *window_id),
        Target::Session {
            host_id,
            session_id,
            ..
        } => {
            snap.host_groups
                .iter()
                .filter(|g| g.host_id == *host_id)
                .any(|g| g.sessions.iter().any(|s| s.session_id == *session_id))
                || (snap.host_id == *host_id
                    && snap.sessions.iter().any(|s| s.session_id == *session_id))
        }
    }
}

/// The block a command acts on: the target's block, or the focused pane.
pub fn resolve_block<'a>(target: &'a Target, snap: &'a HostSnapshot) -> Option<&'a str> {
    match target {
        Target::Block { block_id, .. } => Some(block_id),
        _ => snap.target.as_ref().map(|t| t.block_id.as_str()),
    }
}

/// The window a command acts on: the target's window, or the active tab.
pub fn resolve_window<'a>(target: &'a Target, snap: &'a HostSnapshot) -> Option<&'a str> {
    match target {
        Target::Window { window_id, .. } => Some(window_id),
        _ => snap
            .windows
            .iter()
            .find(|w| w.active)
            .map(|w| w.window_id.as_str()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn ids_are_unique_and_round_trip() {
        let mut seen = HashSet::new();
        for &cmd in Command::ALL {
            assert!(seen.insert(cmd.id()), "duplicate id {}", cmd.id());
            assert_eq!(Command::from_id(cmd.id()), Some(cmd));
        }
    }
}
