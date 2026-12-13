# rtui: Herdr-like TUI Client for Rex

## 1. Purpose and Core Thesis

`rtui` is a terminal user interface client for the [Rex](https://www.superlogical.com/rex) terminal multiplexer that brings [Herdr](https://herdr.dev/tui/)'s agent-centric workspace workflow to any terminal emulator.

Unlike Herdr—which runs its own background daemon, PTY manager, and `session.json` layout store—`rtui` is a **thin client with zero custom server**. Process persistence, PTY ownership, split layouts, multi-host routing, undo-close, and program/agent status tracking remain entirely in the Rex server. Detaching `rtui` cleanly exits the TUI while every session, window, and block keeps running on Rex.

### Concept Mapping

`rtui` adopts the same 1:1 mapping established by `herdr2rex`:

| Herdr Concept | Rex Primitive | Notes |
| --- | --- | --- |
| Workspace | `session` | Top-level project container in the sidebar (grouped by host in multi-host mode). |
| Tab | `window` | Split layout inside a session, rendered in the top tab strip in server order. |
| Pane | `block` (`com.superlogical.terminal`) | Real terminal backed by Rex's libghostty server core. |
| Agent state | `program_status` (OSC 7501) + OSC 9;4 + bell + `process` | Native Rex `block_event`s and block methods; no fragile screen-scraping required in v1. |
| Multi-client sizing | `session.own_block` / `session.disown_block` | Explicit block ownership lets each client size the blocks it actively interacts with. |
| Detach | Process exit | Server keeps running; reattaching reconnects and restores live views via snapshots. |

---

## 2. Technology Stack

Implemented in **Rust** to match Rex's existing Rust ecosystem (`rexrs`, `ghostty-vt`) and guarantee low-latency frame diffing:

- **`rexrs` (`tokio`)**: Rex control-plane JSON-RPC client and server event stream over Unix sockets, HTTPS/WSS, SSH tunnels, and Tailscale.
- **`ghostty-vt` (`=0.8.0`)**: Client-side VT state machine that directly ingests Rex's `GHOSTSNP\x01\x00` binary snapshot envelope and subsequent live VT output bytes, exposing `RenderState` (cells, styles, cursor, scrollback, terminal modes) with 100% fidelity to the Rex server's libghostty core.
- **`tokio-tungstenite` + `rustls`**: Per-block binary WebSocket connections for `rex.data.terminal.v1` data streams.
- **`ratatui` + `crossterm`**: Alternate-screen cell buffer renderer, SGR 1006 mouse tracking, bracketed paste, and Kitty keyboard protocol (`PushKeyboardEnhancementFlags`).
- **`serde` / `toml` / `clap`**: Configuration (`~/.config/rtui/config.toml`) and CLI flags.

> **Reuse path:** The Rex wire, transport, snapshot, and activity modules mirror `rex-rune`'s headless core (`--no-default-features`). `rtui` starts as a standalone crate depending on `rexrs` and `ghostty-vt` to stay decoupled from GUI dependencies, with clear module boundaries so shared protocol crates can be factored out later without touching the UI layer.

---

## 3. Connection, Streaming, and Sizing Pipeline

```
Rex Server (1+ hosts)
 ├── Control Channel (1 per host)
 │    ├── Bootstrap: session.bootstrap(event_scope, preferred_session_id, data_tickets)
 │    ├── Subscriptions: session.attach_all / session.attach → layout, session, block_event
 │    └── Mutations: session.* / block.close / block.event / client.key / client.undo_close
 │
 └── Data Channels (rex.data.terminal.v1, per active/warm block)
      ├── Ticket: data.connect(session_id, block_id, data_ref_id="terminal", subprotocol="rex.data.terminal.v1")
      ├── Handshake: binary HELLO(0x01 || 16B ticket) or RESUME(0x02 || 16B token || u64 offset)
      │              → WELCOME(0x81 || 16B token || u32 retention_ms || u64 nonce)
      ├── Initial state: GHOSTSNP\x01\x00 binary snapshot → ghostty_vt::Terminal
      ├── Live stream: ApcParser splits raw VT bytes from nonce-authenticated
      │                Rex APC metadata (\x1b_rex1;<nonce>;<json>\x1b\\)
      └── Render: ghostty_vt::RenderState → ratatui::Buffer → outer terminal (BSU/ESU \x1b[?2026h/l)
```

### Key Protocol Invariants

1. **Lazy data streams with warm LRU:**
   Control events stay subscribed across all sessions (`session.attach_all`) so the sidebar and Goto picker always have live session/window/agent status. Binary `rex.data.terminal.v1` WebSockets are opened only for blocks in the currently visible window plus a bounded warm LRU cache (default: 8 recently viewed blocks). Switching tabs within the cache is instantaneous; cold blocks fetch a ticket and hydrate from a `GHOSTSNP` snapshot.

2. **Byte-offset resume and reconnect:**
   Each stream tracks its `Welcome { token, nonce, retention_ms }` and received byte offset. On transient disconnects, the client attempts `RESUME` before falling back to a fresh `data.connect` ticket + snapshot. Control connections reconnect with capped exponential backoff and surface a non-intrusive `Reconnecting` warning chip in the top bar while keeping the last rendered frame visible.

3. **Multi-client pane sizing via Rex block ownership:**
   When `rtui` opens a window, it calls `session.own_block(session_id, visible_block_ids, mode="request")` so it claims unowned blocks without stealing focus from another attached client (e.g., Rex desktop or another `rtui`). When the user explicitly clicks, types into, or focuses a block, `rtui` calls `session.own_block(..., mode="take")` and `session.focus_block(...)`.
   - For blocks owned by this client, `rtui` sends `block.method("com.superlogical.terminal.resize", { cols, rows })` whenever the layout rect changes (debounced ~16–33 ms during drag-resizing).
   - For blocks owned by another client, `rtui` does **not** resize the server PTY; it renders the server's dimensions clipped/cropped to the pane viewport with a subtle dimension indicator in the pane header until the user claims focus.
   - On clean exit (`prefix+q`) or window switch, `rtui` calls `session.disown_block` for blocks it no longer displays so other clients can reclaim them immediately.

4. **Outer-terminal isolation and theming:**
   - All terminal cell output is composed inside `ratatui::Buffer` and flushed inside synchronized output brackets (`\x1b[?2026h` ... `\x1b[?2026l`) to prevent tearing.
   - Pane escape sequences never leak raw to the outer terminal. Clipboard writes (`OSC 52` / `selection_copied` / `com.superlogical.terminal.clipboard_read`) and desktop notifications (`OSC 9` / `OSC 777`) are explicitly mediated by `rtui` according to config.
   - Default terminal background cells map to `Color::Reset` (or the configured TUI palette card surface) so `rtui` inherits the outer terminal's theme cleanly. `com.superlogical.terminal.set_theme` is declared on connect when a theme palette is configured.
   - Inline graphics (Kitty/Sixel) inside split panes are skipped in v1 (incompatible with cell-diff TUI composition); text fallback or a placeholder marker is shown where graphics cells exist.

---

## 4. UI Layout and Visual Hierarchy

```
┌─ Sessions (prefix+b) ──┬─ [1:agents ●] [2:logs] [3:server] [+] ────── [LOCAL] [PREFIX] ┐
│ ▾ local                │ ┌─ claude · working ──────────┬─ bash ──────────────────────┐ │
│   ! rtui     blocked   │ │                             │                             │ │
│   ◐ rex-rune working   │ │   ghostty_vt cell grid      │   ghostty_vt cell grid      │ │
│   ✓ dotfiles done      │ │                             │                             │ │
│   · scratch            │ │                             ├─────────────────────────────┤ │
│ ▸ devbox (tailnet)     │ │                             │   cargo test · failed       │ │
│                        │ └─────────────────────────────┴─────────────────────────────┘ │
└────────────────────────┴───────────────────────────────────────────────────────────────┘
```

### Chrome Regions

1. **Workspace Sidebar** (left, collapsible via `prefix+b`, width draggable, default ~24 cols; auto-collapses below configurable terminal width e.g. `< 90` cols):
   - Groups Rex sessions by host (single-host omits the host header row to save space).
   - Displays each session's label and its rolled-up agent status badge + count when multiple blocks need attention.
   - Supports inline session creation, rename, and destruction in Navigate mode or via right-click menu.

2. **Top Tab Strip** (1 row):
   - Lists the active session's Rex windows in server order (`1..9` index prefix, optional).
   - Each tab pill shows its label (or auto-derived foreground process / directory title) and its highest-priority status cue (and optional compact progress glyph from OSC 9;4).
   - Trailing `+` click target creates a window (`session.new_window`).
   - Right-aligned status chips in fixed order: active mode (`PREFIX`, `NAV`, `RESIZE`, `COPY`), zoomed indicator (`ZOOM`), waiting `rex.ui` prompt chip, and connection warning (`OFFLINE` / `RECONNECTING`).

3. **Pane Viewport**:
   - Renders Rex's split tree using thin single-cell box-drawing separators (`│`, `─`, `┼`)—no double borders around individual panes—maximizing usable terminal columns.
   - **Pane header** (1 row, configurable: `auto` / `always` / `hidden`; `auto` hides when only 1 unzoomed pane exists): shows block label or foreground process, activity state word (`blocked: permission`, `working`, `done`, `error`), OSC 9;4 progress bar/percent, and compact action glyphs (`[z]` zoom, `[x]` close) on hover/focus.
   - **Focus cue**: real outer terminal cursor positioned inside the focused pane's cursor cell (using the pane's `CursorVisualStyle`), paired with an accented pane header/divider segment.
   - **Zoom (`prefix+z`)**: `session.zoom_block` expands the focused pane across the entire viewport with a `ZOOM` chip.
   - **Floating layers**: Rex floating layers (`session.float_block`, `session.new_layer`) render as z-ordered bordered overlays above the tiled pane tree, supporting drag-move/resize (`session.resize_layer`) and raise/minimize (`session.raise_layer`, `session.set_layer_state`).

4. **Overlays**:
   - **Goto Picker (`prefix+g`)**: centered modal enumerating *every* block across all connected hosts and sessions, grouped by session—split panes are individual rows so nothing is hidden behind a tab. Supports `/` live fuzzy search (matching session label, window label, block label, foreground process, CWD), state quick-filters outside search (`b` blocked, `e` error, `w` working, `d` done, `i` idle, `a` all), `Left`/`Right` section jumps, mouse click/scroll, and a footer displaying the selected block's full `host · session · window · cwd`.
   - **Context Menu**: minimal right-click popup tailored to target (Pane: Split right, Split down, Zoom, Rename, Float, Copy mode, Close, Undo close; Tab: Rename, Move left/right, Transfer to session, Close; Session: New tab, Rename, Destroy).
   - **Keybind Help (`prefix+?`)**: searchable list of active bindings and current prefix/direct chords.
   - **Inline Prompt / Confirm Dialog**: single-line cursor-editable field (supporting Emacs/readline movement: `Ctrl+A/E/B/F/H/D/U/K/W/Y`, `Alt+B/F/D`, grapheme-aware) for renames, new sessions, and destructive close confirmations (respecting close-confirmation policy: `always` / `if_running` / `never`, backed by `client.undo_close`).

---

## 5. Input Handling and Modes

### Mouse-First Interaction

Enabled by default (`[ui] mouse_capture = true`; disableable for pure keyboard usage):

- **Click**: focuses sidebar session, tab, pane, or overlay item; clicking a pane claims ownership (`take`) and focuses it (`session.focus_block`).
- **Drag divider**: hits internal split boundaries or sidebar edge; live-previews split ratio and commits via `session.resize_pane`.
- **Wheel**:
  - Over sidebar, tab strip, or Goto picker: scrolls that widget.
  - Over a pane: checks the pane's active mouse-reporting mode from `ghostty_vt` (or `com.superlogical.terminal.modes`). If the running program enabled mouse reporting, forwards `block.event(type="wheel")`; otherwise scrolls the local `ghostty_vt` viewport into scrollback (auto-pinning until scrolled back to bottom or user types).
- **Drag-select**: dragging inside a pane starts a live selection anchored to terminal coordinates (survives live output redraws; clears on resize or alternate-screen transition). Releasing copies via OSC 52 (and optional native clipboard). `Shift+drag` bypasses pane mouse capture so users can always select text inside mouse-aware apps like `vim` or `htop`.
- **Right-click**: opens context menu (or forwards to app when app claims mouse unless `Shift+right-click`).

### Keyboard State Machine

```
                  prefix (ctrl+b)
  ┌───────────┐ ──────────────────► ┌──────────┐
  │ Terminal  │ ◄────────────────── │  Prefix  │
  └───────────┘   one-shot action   └──────────┘
       ▲  ▲       or Esc / timeout    │  │  │  │
       │  │                           │  │  │  └─► [g] Goto Picker
       │  │   Esc / q / action        │  │  └────► [[] Copy Mode
       │  └───────────────────────────┤  └───────► [r] Resize Mode
       │                              └──────────► [w] Navigate Mode
       └────── direct chords (e.g. ctrl+alt+h/j/k/l) bypass Prefix
```

1. **Terminal Mode (default):**
   - Intercepts only the configured `prefix` key (default `ctrl+b`), any user-configured direct chords (e.g., optional `ctrl+alt+...` bindings), and `prefix` twice (`ctrl+b ctrl+b`) to send literal `ctrl+b` to the pane.
   - All other key and bracketed-paste events are translated into Rex `block.event` (`type="key"` / `type="paste"`), honoring the pane's active Kitty keyboard flags and application cursor/keypad modes so nested TUIs (`nvim`, `pi`, `claude`) receive accurate modifiers without leaking spurious release events.
   - Optional integration with `client.key` lets users opt into Rex server-side Lua keymaps while keeping `rtui`'s prefix/navigation predictable.

2. **Prefix Mode (Herdr defaults):**

   | Binding | Action | Rex API |
   | --- | --- | --- |
   | `c` | New tab | `session.new_window` |
   | `v` / `-` | Split right / below | `session.new_split` |
   | `h` / `j` / `k` / `l` | Focus pane direction | `session.focus_direction` |
   | `H` / `J` / `K` / `L` | Swap pane direction | `session.swap_blocks` |
   | `z` | Toggle pane zoom | `session.zoom_block` |
   | `x` / `X` | Close pane / tab | `block.close` / `session.close_window` |
   | `u` | Undo last close | `client.undo_close` |
   | `n` / `p` / `1..9` | Next / prev / numbered tab | `session.focus_next_window` / `focus_previous_window` / `focus_window` |
   | `T` | Rename tab | `session.set_window_label` |
   | `N` / `W` / `D` | New / rename / destroy session | `session.create` / `session.set_label` / `session.destroy` |
   | `w` | Enter Navigate mode (sidebar) | local mode |
   | `r` | Enter Resize mode | local mode → `session.resize_pane` |
   | `[` | Enter Copy mode | local mode (over `ghostty_vt` scrollback) |
   | `g` | Open Goto picker | local overlay → `session.focus_block` |
   | `b` | Toggle sidebar | local layout |
   | `o` | Jump back in focus history | `focus_history.reverse` |
   | `q` | Detach (`rtui` exits cleanly) | `session.disown_block` + close |
   | `?` | Searchable keybind help | local overlay |

3. **Navigate Mode (`prefix+w`):**
   Focuses the sidebar persistently. `j`/`k` (or arrows) traverse sessions/hosts, `Enter` switches to the highlighted session and returns to Terminal mode, `N`/`R`/`D` create/rename/destroy sessions, `Tab` expands/collapses hosts, `Esc` returns to Terminal mode.

4. **Resize Mode (`prefix+r`):**
   `h`/`j`/`k`/`l` step-adjust the focused pane's split boundary via `session.resize_pane` (e.g., 5% per press, 1% with Shift). `Esc` or `Enter` exits.

5. **Copy Mode (`prefix+[`):**
   Operates directly against the focused block's `ghostty_vt::Terminal` scrollback without pausing the running PTY process:
   - Live output continues streaming; the viewport follows the bottom until the user scrolls up, then stays pinned.
   - Motions: `h/j/k/l`, `w/b/e`, `W/B/E`, `{`/`}`, `g`/`G`, `PgUp`/`PgDn`, `Ctrl+u`/`Ctrl+d`.
   - Search: `/` (forward) and `?` (backward) smart-case literal search with `n`/`N` repeat and highlighted matches.
   - Selection: `v`/`Space` (char), `V` (line), `y`/`Enter` (yank to clipboard via OSC 52 + optional `arboard`), `Esc`/`q` (clears selection/search first, then exits).

---

## 6. Agent Activity and Unseen-Completion Model

Rex's `com.superlogical.terminal` natively tracks program status, avoiding fragile terminal-scraping heuristics:

### State Precedence

Per block, rolled up to window (tab) and session (workspace) by taking the maximum priority state:

```
Blocked (Permission | Question | Auth)  >  Error  >  Working  >  Done (unseen)  >  Idle
```

### Data Sources

1. **Initial hydration** (on session attach / view fetch): batch calls to `com.superlogical.terminal.program_status`, `process`, `title`, and `pwd`.
2. **Live updates**: Rex `block_event` stream delivers `program_status` (OSC 7501), `progress` (OSC 9;4), `bell`, `title`, `process`, and `notification` (OSC 9/777).
3. **Fallback for non-OSC-7501 programs**: if a block has never emitted OSC 7501 status, `rtui` displays its foreground `process` name and surfaces `bell` / `notification` badges as attention cues rather than guessing agent states from screen text.

### Per-Client `Done` Seen Tracking

Matching Herdr's multi-client invariant:
- Each completion event carries a monotonic local sequence number `completion_seq`.
- `rtui` maintains a client-local `seen_completion: HashMap<BlockId, u64>`.
- When a block transitions `Working → Done` while not currently focused in this `rtui` instance, it displays `Done` (green) in its pane header, tab pill, sidebar session rollup, and Goto picker.
- Focusing/viewing that block in *this* client advances `seen_completion[block_id]`, turning `Done` into `Idle` locally without clearing the `Done` badge on any other attached client (e.g., Rex desktop or a second `rtui`).

---

## 7. Internal Module Structure

```
src/
├── main.rs            # CLI (--server, --session, --config), tokio runtime, panic-safe raw-mode teardown
├── config.rs          # TOML config loading, keybinding parser (prefix + direct chords), theme palette
├── rex/
│   ├── client.rs      # Per-host rexrs control connection, bootstrap, reconnect/backoff, RPC dispatch
│   ├── stream.rs      # rex.data.terminal.v1 WS, ticket/resume handshake, GHOSTSNP + ApcParser → ghostty_vt
│   ├── state.rs       # Canonical Host → Session → Window → LayoutTree → Block + ownership & LRU manager
│   └── activity.rs    # ProgramState, BlockedKind, TerminalProgress, per-client unseen Done rollup
├── input/
│   ├── mode.rs        # Terminal / Prefix / Navigate / Resize / Copy / Goto / Menu / Prompt state machine
│   ├── keys.rs        # crossterm KeyEvent → Rex block.event translation (legacy VT + Kitty protocol)
│   └── mouse.rs       # Region hit-testing (sidebar, tabs, dividers, panes, overlays) + live drag-select
└── ui/
    ├── render.rs      # Top-level ratatui layout pass, synchronized output (BSU/ESU), cursor placement
    ├── terminal.rs    # ghostty_vt::RenderState → ratatui Buffer adapter, selection & search highlights
    ├── sidebar.rs     # Host/session tree with rolled-up agent status badges
    ├── tabs.rs        # Window tab strip + mode/zoom/prompt/reconnect chips
    └── overlays.rs    # Goto picker, context menu, keybind help, text-input & confirm dialogs
```

### Concurrency Model

- **Event-driven main loop (`tokio::select!`)**: multiplexes (1) terminal input events (`crossterm::EventStream`), (2) Rex control events & RPC responses via bounded `mpsc` channel, (3) `rex.data.terminal.v1` dirty-frame notifications (coalesced at max 60 fps / ~16 ms frame budget so bursts of terminal output never starve input or flood stdout), and (4) debounce timers (drag-resize, reconnect backoff).
- **Terminal state locking**: each streamed block's `ghostty_vt::Terminal` is mutated on its stream task (or owned by the main state actor) and rendered via short lock/borrow of `RenderState` during the frame pass; backpressure drops intermediate redraw notifications, never VT bytes.

---

## 8. Configuration Surface

Stored at `${XDG_CONFIG_HOME:-~/.config}/rtui/config.toml` (all keys optional, sensible Herdr-compatible defaults):

```toml
[connection]
default_server = "local"     # Host label or address; falls back to Rex's default local server
autostart = true             # Start local Rex server if missing

[ui]
mouse_capture = true
sidebar_visible = true
sidebar_width = 24
sidebar_auto_collapse_cols = 90
pane_headers = "auto"        # "auto" | "always" | "hidden"
tab_numbers = true
close_confirm = "if_running" # "always" | "if_running" | "never"
osc52_clipboard = true
forward_notifications = true

[keys]
prefix = "ctrl+b"
# Optional prefix-free direct chords (Herdr-style ctrl+alt defaults can be opted into):
# focus_pane_left = ["prefix+h", "ctrl+alt+h"]
```

---

## 9. Phased Implementation Plan

### Phase 1: Vertical Slice (Attach & Render)
- Cargo workspace setup (`rexrs`, `ghostty-vt`, `ratatui`, `crossterm`, `tokio`, `tokio-tungstenite`).
- Connect to local Rex server via `session.bootstrap`; open `rex.data.terminal.v1` for the focused block.
- Parse `GHOSTSNP\x01\x00` snapshot + live `ApcParser` stream into `ghostty_vt::Terminal`.
- Render single full-screen pane via `ratatui`, forward keyboard + paste via `block.event`, sync resize via `session.own_block` + `resize`, clean detach on `prefix+q` with panic-safe terminal restoration.

### Phase 2: Herdr Layout, Chrome, and Mouse
- Render Rex split trees with thin dividers and pane headers (`auto`/`always`/`hidden`).
- Add top tab strip (`1..9`, `+`, rename, close, undo-close) and collapsible left workspace sidebar.
- Wire full Prefix mode bindings (`c`, `v`, `-`, `h/j/k/l`, `H/J/K/L`, `z`, `x`, `u`, `n/p`, `b`, `N/W/D`, `T`, `?`).
- Implement mouse click-focus, divider/sidebar drag-resize, wheel scrollback vs. app mouse forwarding, and warm-LRU data stream lifecycle.

### Phase 3: Agent Workflow (Status Rollups & Goto)
- Subscribe to Rex `program_status`, `progress`, `bell`, `process`, `title`, and `notification` events + initial hydration batch.
- Implement per-client unseen `Done` tracking and `Blocked > Error > Working > Done > Idle` rollup in pane headers, tab pills, and sidebar sessions.
- Build Goto picker (`prefix+g`) with `/` fuzzy search, `b/e/w/d/i/a` state filters, section jumps, and location footer.

### Phase 4: Power Features and Multi-Host
- Copy mode (`prefix+[`) over `ghostty_vt` scrollback (vim motions, smart-case search, char/line selection, OSC 52 + optional `arboard` yank) and mouse drag-select (`Shift+drag` override).
- Navigate (`prefix+w`) and Resize (`prefix+r`) modes, right-click context menus, inline rename/confirm dialogs, and `focus_history.reverse` (`prefix+o`).
- Rex floating layers overlay rendering and manipulation.
- Multi-host sidebar grouping (`hosts.list`, SSH/WSS/Tailscale connections) and optional `client.key` / `rex.ui` prompt handling.

---

## 10. Explicit Non-Goals (v1)

- **Custom background server or local session persistence**: Rex owns sessions, PTYs, and restore; `rtui` stores only config and ephemeral UI preferences.
- **Screen-scraping agent detectors**: rely on Rex's native OSC 7501 `program_status` and process/bell events; add heuristic adapters only if a critical agent lacks OSC 7501 support.
- **Inline Kitty/Sixel image passthrough inside tiled splits**: incompatible with cell-diff TUI composition; defer until single/zoomed pane passthrough is warranted.
- **Built-in git worktree manager or agent-integration installer**: invoke via normal shells or Rex actions rather than duplicating `git`/`herdr` tooling inside the TUI client.
