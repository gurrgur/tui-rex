# Changelog

## 0.3.0

Agents at a glance, a settings dialog, and themes that match your terminal.

### Added

- Settings dialog (`Ctrl+,`, the `≡ Settings` button, or `s` when no server can be reached). Changes apply at once and are saved to `config.toml`, keeping comments and formatting.
- Switch to another Rex server without restarting, from the settings dialog.
- Collapsible agents list at the bottom of the sidebar, across all hosts, blocked agents first. Click an agent to go to its pane, or the heading to collapse the list (`view.toggle_agents`).
- "Go to Pane" shows each pane's folder and what it is doing, and previews the selected pane.
- Programs in panes are told whether the theme is light or dark, so Pi and others follow it, also while running. Turn it off with "Match programs to theme" in the settings (`program_colors`).
- Themes: neutral `dark` and `light` palettes, picked from the terminal's background by default. `[theme] name = "terminal"` uses the terminal's own colors, and every color can be overridden.
- The terminal title shows the session and what needs attention. Turn it off with `terminal_title = false`.
- The status bar shows the focused pane's folder and scroll position, and counts working agents and panes needing attention. Click the count to jump to the next one.

### Changed

- Tabs, sessions, agents and panes light up softly under the pointer.
- Pane buttons appear only on the focused pane and the one under the pointer. Other headers use the space for the agent's message.
- The tab close button is three cells wide, like the pane buttons.
- `icons` defaults to `"unicode"`, which needs no Nerd Font. Set `icons = "nerd"` for the previous look.
- Tab numbers are off by default. Turn them on with "Tab numbers" in the settings (`tab_numbers`).
- Selected rows, the active tab and the focused pane's header are grey instead of blue. When a blocked or failed pane is not focused, its header has colored text instead of a solid color.
- Session names are readable on light backgrounds.

### Fixed

- Sixel images no longer leave parts of themselves behind when a pane scrolls. Unchanged images are also not sent again with every frame.
- Sessions created by other clients show their agents and panes without being opened first.
- Long notices in the status bar are no longer cut off at 48 characters.
- Under tmux, startup no longer leaves garbage in the pane title.

## 0.2.0

First release with prebuilt binaries for Linux and macOS (x86_64 and arm64).

### Added

- `--list-commands` lists the command IDs that `[keys]` can bind, with their shortcuts.
- `-S` and `REX_SERVER` also accept a plain socket path, a percent-encoded `unix://` path and `tcp://host:port`.

### Fixed

- A failed first connection shows the error instead of "Restoring" forever.
- An unreachable server is no longer mistaken for one that needs pairing.
- After a reconnect, you return to the tab you were viewing rather than the one from startup.
- Malformed server addresses are rejected at startup.
- `--session` says so when the session does not exist.

### Changed

- Unknown config settings give a warning at startup and in `--check`.
- Removed the `push_theme_to_server` setting, which had no effect.

## 0.1.0

Tagged without a release.
