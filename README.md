# tui-rex

A Herdr-inspired terminal user interface client for the [Rex](https://www.superlogical.com/rex) terminal multiplexer.

`tui-rex` is a thin client with no custom daemon: sessions, PTYs, layouts, multi-host routing, undo-close, and program/agent activity live in Rex. Detaching exits the TUI while everything keeps running on the server.

![tui-rex workspace](assets/workspace.png)

## Features

- **Agent-aware workspace chrome:** session sidebar and tab strip with rolled-up activity/attention indicators (working, done, blocked, error, bell) and one-key jump to panes needing attention.
- **Full mouse & keyboard workflow:** clickable tabs/panes/headers, drag-and-drop pane splitting and tab/session reordering, scrollbars on panes and the command palette, and a unified `Ctrl+Shift` keymap with no prefix key.
- **Command palette & Go To picker:** fuzzy search across commands (`Ctrl+Shift+P`) and panes across hosts/sessions (`Ctrl+Shift+G`).
- **Vim-style copy mode:** scrollback navigation, search (`/` / `?`), char/line/block visual selection, OSC 52 and native clipboard yanking.
- **Multi-host & floating layers:** attach to local Unix sockets or remote WebSocket Rex servers, manage tiled splits and floating layers, and restore your last viewed session/window on restart.

<details>
<summary>More screenshots (Command Palette &amp; Go to Pane)</summary>

![Command Palette](assets/palette.png)
![Go to Pane](assets/goto.png)

</details>

## Requirements

- [Rex](https://www.superlogical.com/rex) server (`rex`)
- Rust 1.96+ and Zig 0.17.x (for building from source; required by `ghostty-vt-sys`)

## Build & Install

```sh
cargo install --path .
```

Or build without installing:

```sh
cargo build --release
./target/release/tui-rex
```

## Usage

```sh
tui-rex                        # connect to default/local Rex server
tui-rex -S wss://host:port     # connect to a remote Rex server
tui-rex -s my-session          # attach to a preferred session
tui-rex --print-config         # print effective TOML configuration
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
| Detach | `Ctrl+Shift+Q` |

## Configuration

Configuration is read from `~/.config/tui-rex/config.toml` (or `$XDG_CONFIG_HOME/tui-rex/config.toml`). Run `tui-rex --print-config` to see all available options and defaults, including `[ui] image_protocol` (`"auto"`, `"kitty"`, `"sixel"`, or `"none"`).

Ephemeral UI state (last viewed endpoint/session/window) is stored at `~/.local/state/tui-rex/state.json`.

## License

Licensed under the [MIT License](LICENSE).

Vendored crates under `vendor/` retain their respective licenses (`vendor/rexrs`: MIT OR Apache-2.0; `vendor/ghostty-vt`: Apache-2.0 with Ghostty MIT).
