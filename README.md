# tui-rex

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/mascot.svg">
  <img src="assets/mascot-light.svg" alt="tui-rex mascot: a pixel-art T-rex holding a cursor block" width="154" align="right">
</picture>

A Herdr-inspired terminal user interface client for the [Rex](https://www.superlogical.com/rex) terminal multiplexer.

`tui-rex` is a thin client with no custom daemon: sessions, PTYs, layouts, multi-host routing, undo-close, and program/agent activity live in Rex. Detaching exits the TUI while everything keeps running on the server.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="assets/workspace.png">
  <img src="assets/workspace-light.png" alt="tui-rex workspace">
</picture>

## Features

- **Agents at a glance:** a collapsible sidebar list of every agent on every host with its state and latest message, blocked ones first. Tabs, sessions, the status bar and the terminal title show what needs attention, and one key or click jumps there.
- **Full mouse & keyboard workflow:** clickable tabs/panes/headers, drag-and-drop pane splitting and tab/session reordering, scrollbars on panes and the command palette, and a unified `Ctrl+Shift` keymap with no prefix key.
- **Command palette & Go To picker:** fuzzy search across commands (`Ctrl+Shift+P`) and panes across hosts/sessions (`Ctrl+Shift+G`), with a preview of the selected pane.
- **Themes:** neutral dark and light palettes, chosen from your terminal's background, with overrides for every color.
- **Settings dialog:** theme, icons, image format, Rex server and more, applied without a restart.
- **Vim-style copy mode:** scrollback navigation, search (`/` / `?`), char/line/block visual selection, OSC 52 and native clipboard yanking.
- **Multi-host & floating layers:** attach to local Unix sockets or remote WebSocket Rex servers, manage tiled splits and floating layers, and restore your last viewed session/window on restart.

<details>
<summary>More screenshots (Command Palette, Go to Pane &amp; Settings)</summary>

![Command Palette](assets/palette.png)
![Go to Pane](assets/goto.png)
![Settings](assets/settings.png)

</details>

## Requirements

- Linux or macOS
- [Rex](https://www.superlogical.com/rex) with API revision 8 to 37 (`rex version` prints it); tested with Rex 1.0.1, revision 31
- A terminal with the [kitty keyboard protocol](https://sw.kovidgoyal.net/kitty/keyboard-protocol/) for the `Ctrl+Shift` shortcuts (see [Terminal setup](#terminal-setup))

## Install

Download a binary from the [releases page](https://github.com/gurrgur/tui-rex/releases), unpack it and put `tui-rex` on your `PATH`. The Linux builds need glibc 2.35 or newer. The macOS build is for Apple silicon and is not signed: if macOS blocks the binary, run `xattr -d com.apple.quarantine tui-rex`.

To build from source, install Rust 1.96+ and Zig 0.17.x, then run:

```sh
cargo install --locked --git https://github.com/gurrgur/tui-rex
```

## Usage

```sh
tui-rex                        # connect to default/local Rex server
tui-rex -S wss://host:port     # connect to a remote Rex server
tui-rex -s my-session          # attach to a preferred session
tui-rex --print-config         # print effective TOML configuration
tui-rex --list-commands        # list command IDs and their shortcuts
tui-rex --check                # validate configuration and keymap
```

### Default Keybindings

| Action | Shortcut |
| --- | --- |
| Command Palette | `Ctrl+Shift+P` / `Alt+Shift+P` |
| Go to Pane | `Ctrl+Shift+G` |
| Jump to Pane Needing Attention | `Ctrl+Shift+A` |
| Split Pane Right / Down | `Ctrl+Shift+D` / `Ctrl+Shift+E` |
| Focus Pane | `Ctrl+Shift+Arrow` |
| Maximize / Restore Pane | `Ctrl+Shift+Z` |
| Close Pane / Undo Close | `Ctrl+Shift+W` / `Ctrl+Shift+U` |
| Copy Mode | `Ctrl+Shift+Space` |
| New Tab / Prev / Next | `Ctrl+Shift+T` / `Ctrl+Shift+PageUp` / `Ctrl+Shift+PageDown` |
| New Session | `Ctrl+Shift+N` |
| Toggle Sidebar | `Ctrl+Shift+B` |
| Settings | `Ctrl+,` |
| Detach | `Ctrl+Shift+Q` |

Every other action is in the command palette. Right-click a pane, tab or session for its own actions.

### Terminal setup

- **Shortcut does nothing:** many terminals use `Ctrl+Shift+T/N/W/P` themselves (kitty, Ghostty on Linux, GNOME Terminal, Konsole), and those keys never reach `tui-rex`. Unbind them in the terminal, or pick other keys in `[keys]`.
- **No kitty keyboard protocol:** `Ctrl+Shift` shortcuts with a letter or Space are turned off, because the terminal sends them the same way as without Shift. `Ctrl+,` doesn't arrive at all. Use `Alt+Shift+P` or the `⌘ Commands` button to open the palette.
- **Inside tmux:** add `set -g extended-keys on` and `set -g extended-keys-format csi-u` to `tmux.conf`.

- **Terminal title:** `tui-rex` sets it while running and restores it on exit. Set `terminal_title = false` to leave it alone.

### Remote servers

`-S` takes a socket path or a `unix://`, `ws://`, `wss://`, `http://` or `https://` address. Hosts from `rex hosts` also show up in the sidebar, except those reached over SSH. For those, forward the server's socket and connect to it:

```sh
ssh -N -L /tmp/studio.sock:/run/user/1000/rex/server.sock studio
tui-rex -S /tmp/studio.sock
```

The Rex server decides who may connect. If you see "Access Denied", change that on the server.

### Agent status

The activity badges come from programs that report their status to Rex with OSC 7501, such as [Pi](https://github.com/earendil-works/pi). For other programs, `tui-rex` shows the running process, bells, progress (OSC 9;4) and desktop notifications.

## Configuration

Press `Ctrl+,` or click `≡ Settings` in the status bar to change the common settings. Changes apply at once, including switching to another Rex server, and are saved to the config file without touching the rest of it.

`tui-rex` reads `~/.config/tui-rex/config.toml` (or `$XDG_CONFIG_HOME/tui-rex/config.toml`). All settings are optional; `tui-rex --print-config` shows every setting and its value, and `tui-rex --check` reports mistakes.

```toml
[ui]
icons = "unicode"          # "unicode", "ascii" or "nerd" (needs a Nerd Font)
image_protocol = "auto"    # "auto", "kitty", "sixel" or "none"
close_confirm = "always"   # "always", "if_running" or "never"

[theme]
name = "auto"              # "auto", "dark", "light" or "terminal"
accent = "#ff8800"         # override any color: "#rrggbb", 0-255 or a name

[keys]                     # command IDs: tui-rex --list-commands
"tab.close" = ["ctrl+shift+x"]
"host.detach" = []         # unbind
```

`auto` uses `dark` or `light` to match the terminal's background, and `terminal` (the terminal's own 16 colors) when the terminal doesn't report it.

Theme colors: `bg`, `text`, `dim`, `border`, `accent`, `active_bg`, `active_text`, `hover_bg`, `row_hover_bg`, `bar_hover_bg`, `bar_bg`, `bar_text`, `button_bg`, `button_text`, `success`, `warning`, `error`, `badge_text`, `danger_bg`, `danger_text`, `pane_bg`, `pane_text`, `selection_bg`, `selection_text`, `scroll_track`, `scroll_thumb`, `scroll_thumb_focused`, `drop_valid`, `drop_invalid`. They apply to what `tui-rex` draws; programs in panes keep their own colors.

Programs that adapt to light and dark, such as Pi, follow the theme too: `tui-rex` tells them the background and text color, at startup and whenever the theme changes. Rex keeps these per pane, so if clients with different themes show the same pane, the one controlling it decides. Set `program_colors = false` to turn this off.

The last viewed server, session and tab are stored in `~/.local/state/tui-rex/state.json` (or `$XDG_STATE_HOME/tui-rex/state.json`).

## Development

```sh
cargo test                 # needs no Rex server
cargo test -- --ignored    # live tests: create and destroy sessions on the local Rex server
```

## License

Licensed under the [MIT License](LICENSE).

Vendored crates under `vendor/` retain their respective licenses (`vendor/rexrs`: MIT OR Apache-2.0; `vendor/ghostty-vt`: Apache-2.0 with Ghostty MIT).
