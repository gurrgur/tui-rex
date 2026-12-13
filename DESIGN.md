# rtui: Herdr-like TUI Client for Rex

## 1. Purpose and Core Thesis

`rtui` is a terminal user interface client for the [Rex](https://www.superlogical.com/rex) terminal multiplexer that brings [Herdr](https://herdr.dev/tui/)'s agent-centric workspace workflow to any terminal emulator.

Unlike Herdr—which runs its own background daemon, PTY manager, and `session.json` layout store—`rtui` is a **thin client with zero custom server**. Process persistence, PTY ownership, split layouts, multi-host routing, undo-close, and program/agent status tracking remain entirely in the Rex server. Detaching `rtui` cleanly exits the TUI while every session, window, and block keeps running on Rex.

### Concept Mapping

`rtui` adopts the 1:1 mapping established by `herdr2rex`:

| Herdr Concept | Rex Primitive | Notes |
| --- | --- | --- |
| Workspace | `session` | Top-level project container in the sidebar (grouped by host in multi-host mode). |
| Tab | `window` | Split layout inside a session, rendered in the top tab strip in server order. |
| Pane | `block` (`com.superlogical.terminal`) | Real terminal backed by Rex's libghostty server core. |
| Agent state | `program_status` (OSC 7501 records) + OSC 9;4 + bell + `process` | Native Rex `block_event`s and block methods; no screen-scraping in v1. |
| Multi-client sizing | `session.own_block` / `session.disown_block` | Explicit block ownership lets each client size the blocks it actively owns. |
| Detach | Process exit | Server keeps running; connection drop releases ownership automatically. |

---

## 2. Technology Stack

Implemented in **Rust** to match Rex's ecosystem (`rexrs`, `ghostty-vt`) and guarantee low-latency cell diffing:

- **`rexrs` (`tokio`)**: Pinned/vendored at the same revision as `rex-rune` (API revision 37), configured with `ClientBuilder::api_revisions(0..=37)`. Capabilities are gated on the negotiated server API revision (`data_tickets` ≥ 8, floating layers ≥ 13, `focus_history` ≥ 19, `undoable_for_secs` ≥ 33, `format` area ≥ 37).
- **`ghostty-vt` (`=0.8.0`)**: Client-side VT state machine that directly ingests Rex's `GHOSTSNP\x01\x00` binary snapshot envelope and subsequent live VT output bytes, exposing `RenderState` (cells, styles, cursor, scrollback, terminal modes) with exact fidelity to the Rex server's libghostty core.
- **`tokio-tungstenite` + `rustls`**: Per-block binary WebSocket connections for `rex.data.terminal.v1` data streams.
- **`ratatui` + `crossterm`**: Alternate-screen cell buffer renderer, SGR 1006 mouse tracking, bracketed paste, and Kitty keyboard protocol (`PushKeyboardEnhancementFlags` when probed as supported).
- **`serde` / `toml` / `clap`**: Configuration (`~/.config/rtui/config.toml`) and CLI flags (`--server`, `--session`, `--config`, `--print-config`, `--check`).

> **Reuse path:** Wire, transport, snapshot, and activity modules mirror `rex-rune`'s headless core (`--no-default-features`). `rtui` starts as a standalone crate decoupled from GUI dependencies, with module boundaries that allow extracting shared Rex protocol crates later without touching the UI layer.

---

## 3. Connection, Streaming, and Sizing Pipeline

```
Rex Server (1+ hosts)
 ├── Control Channel (1 per host)
 │    ├── Bootstrap: session.bootstrap(event_scope="all", attach_session_ids=[...],
 │    │                data_tickets=[{creator_name:"com.superlogical.terminal",
 │    │                               data_ref_id:"terminal",
 │    │                               subprotocol:"rex.data.terminal.v1"}])
 │    ├── Ongoing attach: session.attach(session_id) for new/renderable sessions
 │    ├── Server events (seq-ordered): session_*, active_window_changed, block_owner_changed,
 │    │                block_event, event_dropped, client_prompt_requested
 │    └── Mutations: session.* / block.close / client.key / block.event / client.undo_close / client.reply
 │
 └── Data Channels (rex.data.terminal.v1, active window + memory-bounded warm LRU)
      ├── Ticket: data.connect(session_id, block_id, data_ref_id="terminal",
      │                        subprotocol="rex.data.terminal.v1")
      ├── Handshake (8 s timeout):
      │    HELLO  0x01 || 16B ticket  (or RESUME 0x02 || 16B token || u64 LE offset)
      │    → WELCOME 0x81 || 16B token || u32 LE retention_ms || u64 LE nonce
      │    → REJECT  0x82 || u8 reason
      ├── Initial state: multi-frame GHOSTSNP\x01\x00 scanned to FINISH (tag 6, ≤256 MiB)
      │                  → ghostty_vt::Terminal (with post-decode preconditions)
      ├── Live stream: ApcParser splits raw VT bytes from nonce-matched Rex APC metadata
      │                (\x1b_rex1;<nonce>;<json>\x1b\\)
      └── Render: owned Frame copied under short lock → ratatui::Buffer → outer terminal
                  wrapped in BSU/ESU (\x1b[?2026h ... \x1b[?2026l)
```

### Key Protocol Invariants

1. **Session attachment and `event_scope: "all"`:**
   `data.connect`, `session.own_block`, and `session.disown_block` require explicit attachment via `session.attach` or `session.bootstrap` (`session.attach_all` is insufficient and conflicts with `attach`). Furthermore, `event_scope: "session"` omits `block_event` entirely. `rtui` therefore bootstraps with `event_scope: "all"`, attaches all sessions it needs to inspect or render (note `preferred_session_id` is ignored when `attach_session_ids` is provided; `data_tickets` is capped at 8 entries and issues tickets only for visible blocks in attached sessions), and calls `session.attach` whenever `session_created` arrives.

2. **Sequence reconciliation and `event_dropped` recovery:**
   For every session snapshot returned by `session.bootstrap`, `session.attach`, or `session.view`, `rtui` records `reply.seq` and discards any buffered/incoming session event with `seq <= reply.seq`. On `event_dropped`, a `session_view_changed` sequence gap, or control reconnect, `rtui` marks the host `STALE`, re-fetches `session.view` for attached sessions, re-hydrates activity state, discards events `<= reply.seq`, and clears the stale chip.

3. **Data handshake, `REJECT` handling, and warm LRU budget:**
   - Tickets are base64url-encoded 16-byte single-use tokens bounded by `expires_in_ms` (~60 s), user identity, and subprotocol. Handshakes enforce an 8 s timeout.
   - `RESUME` is attempted only within `WELCOME.retention_ms` after a transport drop; any expired window or `REJECT` reason indicating invalid/expired token falls back once to a fresh `data.connect` ticket + snapshot rather than looping `RESUME`. Terminal/permission rejections (e.g., user mismatch `0x01`, subprotocol mismatch `0x07`, or post-handshake WebSocket close `1008` when a block lacks the `terminal` data ref) surface an inline pane error with a manual Retry action instead of tight-looping.
   - `ApcParser` matches the per-channel `\x1b_rex1;<nonce>;` prefix (a framing discriminator against inner PTY output, not cryptographic authentication).
   - Binary streams stay open for visible blocks in the active window plus a warm LRU cache bounded by **memory budget** (explicit per-block scrollback cap, `set_kitty_image_storage_limit`, and total byte cap across cached terminals). The LRU eliminates snapshot round-trip and decode latency when flipping tabs; evicted blocks re-hydrate cleanly via snapshot on demand.

4. **Snapshot decode preconditions:**
   Snapshots span arbitrary WebSocket frames, so `SnapshotBuffer` scans `GHOSTSNP\x01\x00` record-by-record until the `FINISH` record (tag `6`, capped at 256 MiB). Immediately after decoding a `ghostty_vt::Terminal` and before feeding live bytes, `rtui` must:
   1. Call `set_clipboard_write_policy(Deny)` (prevents duplicate client-side OSC 52 writes alongside Rex clipboard events).
   2. Call `set_size_reports(false)` (prevents client-side capability replies from going nowhere).
   3. Install the Kitty graphics decoder (so snapshots containing Kitty images decode cleanly instead of failing).
   4. Drain `terminal.events()` and call `set_default_cursor_style(...)`.

5. **Multi-client focus and pane sizing (no ping-pong):**
   `session.focus_block` and `active_window_changed` are server-global state shared across all attached clients (e.g., Rex desktop + `rtui`). To avoid focus/resize ping-pong:
   - `rtui` maintains a **client-local active session and window** for rendering, decoupled from other clients' navigation.
   - On viewing a window, `rtui` calls `session.own_block(session_id, block_ids, mode="request")` so it claims unowned blocks without stealing blocks owned by another client.
   - `session.focus_block` and `session.own_block(..., mode="take")` are sent **only on explicit user intent** (clicking a pane, typing into it, or committing a Goto/navigation jump). Self-initiated `active_window_changed` and `block_owner_changed` events are echo-suppressed.
   - Query `com.superlogical.terminal.size` (`owner`, `desired[]`) and subscribe to `block_owner_changed` to know authoritative ownership.
   - For owned blocks, `rtui` requests resizes via `com.superlogical.terminal.resize` with exact parameters `{ columns, rows, cell_width_px, cell_height_px }` (deriving pixel cell dimensions from outer terminal `TIOCGWINSZ` when non-zero; debounced 16–33 ms during drag). The server's `resize` APC (`{type:"resize", cols, rows, cell_width_px, cell_height_px}`) is **authoritative** for local terminal dimensions—never assume a resize succeeded until the APC arrives.
   - For blocks owned by another client, `rtui` renders the server's dimensions clipped/cropped to the pane viewport with a subtle size badge in the pane header.
   - `rtui` does **not** call `session.disown_block` on every tab switch (which would let another client's `mode="request"` steal and reflow hidden panes). Ownership is released automatically by the server when `rtui` disconnects on detach, or explicitly via a user "Disown pane" action.

6. **Outer-terminal isolation, theming, and sanitization:**
   - All cell rendering is composed inside `ratatui::Buffer` and flushed inside synchronized output (`\x1b[?2026h` ... `\x1b[?2026l`).
   - Pane output never passes raw to the outer terminal. Clipboard writes (`selection_copied` / `com.superlogical.terminal.clipboard_read`) and desktop notifications (`desktop_notification`) are explicitly mediated by `rtui`.
   - **Sanitization (security boundary):** Before emitting outer OSC 9/777 notifications or drawing server-supplied strings (session/window/block labels, titles, CWDs, notification bodies) in `ratatui`, `rtui` strips all C0/C1 control bytes (especially `\x07` BEL, `\x1b` ESC, and 8-bit ST `\x9c`), removes bidi override codepoints, enforces length caps, and truncates by Unicode grapheme display width so untrusted pane output cannot break out of OSC sequences or corrupt layout math.
   - **Theming & color fidelity:** `rtui` themes its own chrome locally and renders default terminal background as `Color::Reset` (or the configured card surface), respecting the server's `theme` APC for pane ANSI colors. It does **not** call `com.superlogical.terminal.set_theme` by default (which mutates server-wide OSC 10/11 state visible to other clients); pushing a theme to the server requires explicit `[ui] push_theme_to_server = true`. Truecolor support is detected (`COLORTERM=truecolor|24bit` / terminfo `Tc`); on 256-color terminals (e.g., older `tmux`/`screen`), RGB colors are quantized to the 256-color cube to avoid broken output.
   - **Mandatory `rex.ui` prompt handling:** A connected client that ignores `client_prompt_requested` stalls server-side actions for all clients. From Phase 1, `rtui` registers a handler: until interactive prompt dialogs land, it replies immediately via `client.reply` with a clean decline message while displaying a `Prompt` chip when interactive prompts are enabled.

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

1. **Workspace Sidebar** (left, collapsible via `prefix+b`, draggable width, default 24 cols; auto-collapses below `sidebar_auto_collapse_cols`, default 90):
   - Groups Rex sessions by host (single-host omits the host header row).
   - Shows sanitized session label + rolled-up agent status badge and attention count.
   - Supports session create/rename/destroy in Navigate mode or context menu.

2. **Top Tab Strip** (1 row):
   - Active session's Rex windows in server order (`1..9` index prefix, configurable).
   - Each tab pill shows its sanitized label (or derived foreground process / directory title), highest-priority status cue, and compact OSC 9;4 progress glyph when active.
   - Trailing `+` creates a window (`session.new_window`).
   - Right-aligned chips in fixed order: active mode (`PREFIX`, `NAV`, `RESIZE`, `COPY`), server-backed zoom chip (`ZOOM`, derived from `window.tiled_zoomed_block_id`—never client-only state), waiting `rex.ui` prompt chip, and connection health (`STALE` / `RECONNECTING` / `OFFLINE`).

3. **Pane Viewport**:
   - Renders Rex's split tree with thin single-cell dividers (`│`, `─`, `┼`)—no double borders around panes.
   - **Pane header** (1 row, `auto` / `always` / `hidden`; `auto` hides for a single unzoomed pane): block label or foreground process, activity state (`blocked: permission`, `working`, `done`, `error`), OSC 9;4 progress indicator, unowned crop size badge when applicable, and compact `[z]`/`[x]` click targets.
   - **Focus cue**: real outer cursor placed at the focused pane's cursor cell (using its `CursorVisualStyle`), paired with an accented pane header/divider segment.
   - **Zoom (`prefix+z`)**: sends `session.zoom_block` and renders solely from `window.tiled_zoomed_block_id` so multiple clients remain consistent.
   - **Floating layers**: Rex floating layers (`session.float_block`, `session.new_layer`, API ≥ 13) render as z-ordered bordered overlays above tiled panes, supporting move/resize (`session.resize_layer`) and raise/minimize (`session.raise_layer`, `session.set_layer_state`).

4. **Overlays**:
   - **Goto Picker (`prefix+g`)**: centered modal listing every block across all connected hosts and sessions, grouped by session (split panes appear as distinct rows). Supports `/` live fuzzy search (matching session, window, block, process, CWD), session quick-filter (`s` when managing >10 sessions), state filters outside search (`b` blocked, `e` error, `w` working, `d` done, `i` idle, `a` all), `Left`/`Right` section jumps, mouse click/scroll, and a location footer (`host · session · window · cwd`).
   - **Context Menu**: right-click menu tailored to target (Pane: Split right/down, Zoom, Rename, Float, Disown, Copy mode, Close, Undo close; Tab: Rename, Move, Transfer to session, Close; Session: New tab, Rename, Destroy).
   - **Keybind Help (`prefix+?`)**: searchable overlay of active bindings.
   - **Inline Prompt / Confirm Dialog**: single-line cursor-editable field (Emacs/readline shortcuts, grapheme-aware) for renames, new sessions, and close confirmation. Close confirmation inspects `undoable_for_secs` (API ≥ 33) on close replies to show an undo toast (`prefix+u` / `client.undo_close`).

---

## 5. Input Handling and Modes

### Mouse-First Interaction

Enabled by default (`[ui] mouse_capture = true`; disableable for pure keyboard workflows):

- **Shared `Rect → block-cell` transform**: a single mapping function translates outer terminal `(col, row)` into block-relative `(x, y)` cells for both rendering and mouse forwarding, applying unowned pane crop offsets, viewport clipping, and wide-character cell snapping. Coordinates outside the visible cropped region of a pane are **dropped**, never clamped.
- **Modal overlay capture**: while any overlay (Goto, context menu, help, prompt) is open, pane mouse forwarding is completely suppressed so clicks/wheels never leak into underlying panes.
- **Click**: focuses sidebar session, tab, pane, or overlay item. Pressing inside a pane claims ownership (`mode="take"`) and focuses (`session.focus_block`); motion, release, and wheel events do **not** claim ownership or steal focus.
- **Drag divider**: hits internal split boundaries or sidebar edge. Computes target `ratio ∈ (0, 1)` from the current `session.view` layout accounting for divider cells, coalesces updates to at most **one in-flight `session.resize_pane` per border per frame**, and reconciles against `session_view_changed` to avoid oscillation.
- **Wheel**: scrolls sidebar/tabs/overlays when hovered; over a pane, checks active mouse-reporting mode from `ghostty_vt` (or `com.superlogical.terminal.modes`) and either forwards `block.event(type="wheel", {x, y, delta_x, delta_y})` or scrolls local `ghostty_vt` scrollback.
- **Drag-select**: dragging inside a pane creates a live coordinate-anchored selection (survives output redraws; clears on resize or alt-screen flip) and copies on release via OSC 52 (+ optional `arboard`). `Shift+drag` bypasses pane mouse capture.
- **Wire format**: `block.event` `mouse` sends `{action, button, x, y, mods}` with `mods` encoded as Rex's `"+"`-joined string (e.g., `"shift+ctrl"`), never a bitmask.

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
   - Intercepts only the configured `prefix` key (default `ctrl+b`) and user-configured direct chords; `prefix` twice sends a literal `ctrl+b` to the pane (or shows a compact prefix hint if configured).
   - **Logical key forwarding via `client.key`:** Normal keys are sent through `client.key` (honoring Rex Lua keymaps and checking `handled`), reserving `block.event(type="key")` for explicit `send_key` bypasses. `rtui` sends **logical** W3C key payloads—`{ key: "key_a", mods: "ctrl+shift", consumed_mods: "shift", text, unshifted_codepoint, composing, action: "press|repeat|release" }` plus optional `prefix: [...]`—and lets **Rex's server-side libghostty** encode Kitty keyboard protocol, application cursor, and application keypad sequences. `rtui` never duplicates VT key encoding client-side.
   - **Outer Kitty protocol negotiation:** On startup, probe `crossterm::terminal::supports_keyboard_enhancement()`. Enable `PushKeyboardEnhancementFlags` only when supported (falling back cleanly on Terminal.app / legacy `tmux`), and forward `release` actions only when the outer terminal reports them. Pop enhancement flags on every exit and suspend path.
   - Bracketed pastes forward via `block.event(type="paste")`.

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
   | `n` / `p` / `1..9` / `Tab` | Next / prev / numbered / last tab | `session.focus_next_window` / `focus_previous_window` / `focus_window` |
   | `T` | Rename tab | `session.set_window_label` |
   | `N` / `W` / `D` | New / rename / destroy session | `session.create` / `session.set_label` / `session.destroy` |
   | `w` | Enter Navigate mode (sidebar) | local mode |
   | `r` | Enter Resize mode | local mode → `session.resize_pane` |
   | `[` | Enter Copy mode | local mode (over `ghostty_vt`) |
   | `g` | Open Goto picker | local overlay → `session.focus_block` |
   | `b` | Toggle sidebar | local layout |
   | `o` | Jump back in focus history | `focus_history.reverse` (API ≥ 19) |
   | `q` | Detach (`rtui` exits cleanly) | clean shutdown (server releases ownership) |
   | `?` | Searchable keybind help | local overlay |

3. **Navigate Mode (`prefix+w`):**
   Focuses the sidebar persistently: `j`/`k` traverse sessions/hosts, `Enter` switches to the highlighted session and returns to Terminal mode, `N`/`R`/`D` create/rename/destroy sessions, `Tab` expands/collapses hosts, `Esc` returns.

4. **Resize Mode (`prefix+r`):**
   `h`/`j`/`k`/`l` step-adjust the focused pane's split boundary (`5%` per press, `1%` with Shift) by mutating the current ratio from `session.view` clamped inside `(0.05, 0.95)` via serialized `session.resize_pane` calls. `Esc`/`Enter` exits.

5. **Copy Mode (`prefix+[`):**
   Operates against the focused block's `ghostty_vt::Terminal` without pausing PTY output:
   - Reuses `ghostty_vt` search and selection primitives; uses `com.superlogical.terminal.format` (`area`, API ≥ 37) + `blob_read` for large yanks exceeding inline limits.
   - **Alternate screen handling:** `ghostty_vt` reports `scrollback: None` on the alternate screen (`vim`, `less`). Copy mode operates over the visible viewport there and tracks a screen-switch epoch to auto-exit/clear selection if the app switches screens.
   - Motions: `h/j/k/l`, `w/b/e`, `W/B/E`, `{`/`}`, `g`/`G`, `PgUp`/`PgDn`, `Ctrl+u`/`Ctrl+d`, plus OSC 133 prompt jumps (`[`/`]`) when prompt marks are present.
   - Search: `/` (forward) and `?` (backward) smart-case literal search with `n`/`N` repeat.
   - Selection: `v`/`Space` (char), `V` (line), `y`/`Enter` (yank via OSC 52 + optional `arboard`), `Esc`/`q` (clears selection/search first, then exits).

---

## 6. Agent Activity and Unseen-Completion Model

Rex's `com.superlogical.terminal` natively tracks structured program status records per block.

### Exact Events and Hydration

- **Initial hydration** (on session attach / `event_dropped` resync): batch `block.method` calls to `com.superlogical.terminal.program_status` (returns `records[]`, where root record has `id: ""`), `process`, `title`, and `pwd`.
- **Live events** (received under `event_scope: "all"`):
  - `program_status_changed` / `program_status_removed` — fields: `id`, `state ∈ {working, done, blocked, error, idle}`, `kind ∈ {permission, question, auth}`, `app`, `title`, `msg`, `progress`, `updated_at`, `live: bool`.
  - `progress_report` — `state ∈ {set, indeterminate, pause, remove, error}`, `progress: 0..=100`.
  - `process_changed`, `title_changed`, `desktop_notification`, `bell`.
- **Fallback for non-OSC-7501 programs**: surface foreground `process`, `bell`, and `desktop_notification` cues without scraping screen text.

### Precedence and Per-Client Unseen `Done` Tracking

- **Record state rollup** (records → block → window → session):
  `Blocked (Permission | Question | Auth) > Error > Working > Done (unseen) > Idle`
- **Progress rollup** (when multiple blocks report OSC 9;4):
  `error > pause > set / indeterminate`
- **Per-client unseen `Done` tracking:**
  Because a single block can hold multiple status records (shell, agent, subagent), `rtui` keys seen-state by `(BlockId, RecordId) → (updated_at, ProgramState)`:
  - Read-back hydration records (`live: false`) initialize as already seen (`Done` renders neutral/idle unless a live transition occurs) so reattaching does not flood the sidebar with stale completions.
  - Only a `live: true` transition into `Done` while that block is **not** locally focused marks `(BlockId, RecordId)` unseen and lights up the `Done` badge in the pane header, tab pill, sidebar rollup, and Goto picker.
  - Focusing that block in *this* client updates its local seen map, clearing `Done → Idle` without affecting any other attached Rex client.

---

## 7. Internal Module Structure, Concurrency, and Lifecycle

```
src/
├── main.rs            # CLI (--server, --session, --config, --print-config, --check), signals, teardown
├── config.rs          # TOML config, keybinding parser (prefix + direct chords), theme & color detection
├── rex/
│   ├── client.rs      # Per-host rexrs control conn, autostart/probe, bootstrap, seq reconciliation, RPC
│   ├── stream.rs      # rex.data.terminal.v1 WS, HELLO/RESUME/REJECT state machine, GHOSTSNP + ApcParser
│   ├── state.rs       # Canonical Host → Session → Window → LayoutTree → Block, ownership & byte-capped LRU
│   └── activity.rs    # ProgramState records, progress rollup, (BlockId, RecordId) unseen-Done store
├── input/
│   ├── mode.rs        # Terminal / Prefix / Navigate / Resize / Copy / Goto / Menu / Prompt state machine
│   ├── keys.rs        # crossterm KeyEvent → logical client.key payload + Kitty enhancement probe
│   └── mouse.rs       # Shared Rect→block-cell transform, hit-testing, divider drag, live drag-select
└── ui/
    ├── render.rs      # Owned Frame composition, ratatui diff, BSU/ESU flush, truecolor/256 quantization
    ├── terminal.rs    # ghostty_vt::RenderState → owned Frame snapshot, selection & search highlights
    ├── sidebar.rs     # Host/session tree with rolled-up agent badges
    ├── tabs.rs        # Window tab strip + mode / server-zoom / prompt / stale chips
    └── overlays.rs    # Goto picker, context menu, keybind help, text-input & confirm dialogs
```

### Concurrency Model

- **Event-driven main loop (`tokio::select!`)**: multiplexes (1) `crossterm::EventStream`, (2) OS signals (`SIGINT`, `SIGTERM`, `SIGTSTP`, `SIGCONT`), (3) Rex control events & RPC replies over bounded `mpsc`, (4) coalesced block dirty notifications (max 60 fps / 16 ms budget), and (5) debounce/backoff timers.
- **Decoupled frame rendering**: stream tasks ingest bytes into per-block `ghostty_vt::Terminal` behind a short mutex. On tick, the renderer copies only visible dirty panes into an **owned `Frame`** under the lock, immediately releases the lock, and then runs `ratatui` diffing + stdout flush. Slow outer-terminal I/O never blocks WebSocket ingestion or triggers `RESUME` backpressure drops.

### Signal and Terminal Teardown Lifecycle

A single RAII `TerminalGuard` owns outer-terminal state (raw mode, alt screen, mouse capture, bracketed paste, Kitty enhancement flags, BSU active flag):
- **Panic hook**: installed *before* entering raw mode; invokes `TerminalGuard::restore()` **first**, then delegates to the previous panic hook so backtraces print cleanly to the normal screen.
- **`SIGINT` / `SIGTERM` / `prefix+q`**: stop stream tasks, close control sockets cleanly (server automatically releases block ownership), run `TerminalGuard::restore()`, exit 0.
- **`SIGTSTP` / `SIGCONT`**: on suspend, end any active BSU bracket, pop Kitty keyboard flags, disable mouse/bracketed paste, leave alt screen, restore raw mode, and re-raise `SIGTSTP` to pause cleanly. On `SIGCONT`, re-enter alt screen, re-apply probed modes, force full `ratatui` clear + repaint, and check outer terminal size for pending resizes.

---

## 8. Configuration, Autostart, and Multi-Host

Stored at `${XDG_CONFIG_HOME:-~/.config}/rtui/config.toml` (all keys optional; `--print-config` prints effective defaults, `--check` validates syntax and keybindings):

```toml
[connection]
default_server = "local"     # Host label or address; falls back to Rex's default local socket
autostart = true             # Run `rex server start` if local socket probe fails

[ui]
mouse_capture = true
sidebar_visible = true
sidebar_width = 24
sidebar_auto_collapse_cols = 90
pane_headers = "auto"        # "auto" | "always" | "hidden"
tab_numbers = true
close_confirm = "if_running" # "always" | "if_running" | "never"
push_theme_to_server = false # Local theming by default; avoid mutating server palette for other clients
osc52_clipboard = true
forward_notifications = true

[keys]
prefix = "ctrl+b"
# Optional prefix-free direct chords:
# focus_pane_left = ["prefix+h", "ctrl+alt+h"]
```

### Autostart and Multi-Host Discovery

- **Local startup**: probe Rex's default local Unix socket. If absent and `autostart = true`, invoke `rex server start` with a bounded timeout and poll until `server.status` succeeds. If `rex` is missing or startup fails, render a clear non-hanging "No Rex server available" screen with diagnostic error and Retry/Quit keys.
- **Multi-host**: query `hosts.list` on the local control connection to discover configured SSH, HTTPS/WSS, and Tailscale Rex servers. Each host runs an independent control connection with its own `client_id`, `seq` tracker, and reconnect backoff; unpaired hosts surface pairing status (`server.pairing.open` / `confirm` instructions) cleanly in the sidebar.

---

## 9. Phased Implementation Plan

### Phase 1: Vertical Slice (Attach, Stream, Safe Lifecycle)
- Cargo workspace setup (`rexrs` rev 37 pinned, `ghostty-vt =0.8.0`, `ratatui`, `crossterm`, `tokio`, `tokio-tungstenite`).
- Local socket probe + `autostart` fallback screen; `session.bootstrap(event_scope="all", ...)` with `seq` tracking, `event_dropped` resync, and mandatory `client_prompt_requested` auto-reply handler.
- `rex.data.terminal.v1` handshake (`HELLO`/`RESUME`/`REJECT`, 8 s timeout), `GHOSTSNP` decode with all preconditions, `ApcParser`, and owned-`Frame` rendering.
- Logical `client.key` forwarding (with Kitty enhancement probing), `session.own_block` + `resize` (`columns`/`rows`/`cell_*_px`) + authoritative `resize` APC, and full `TerminalGuard` (panic, `SIGINT`/`SIGTERM`, `SIGTSTP`/`SIGCONT`, `prefix+q`).

### Phase 2: Herdr Layout, Chrome, and Mouse
- Split-tree rendering with thin dividers, pane headers (`auto`/`always`/`hidden`), server-backed zoom (`tiled_zoomed_block_id`), top tab strip (`1..9`, `Tab` last window, `+`, rename, close with `undoable_for_secs`, `client.undo_close`), and collapsible sidebar.
- Full Prefix mode bindings (`c`, `v`, `-`, `h/j/k/l`, `H/J/K/L`, `z`, `x`, `u`, `n/p`, `b`, `N/W/D`, `T`, `?`) and sanitization of all server-supplied labels.
- Shared `Rect → block-cell` transform, mouse click-focus/claim, serialized divider drag-resize, wheel scrollback vs. app forwarding, and memory-bounded warm-LRU stream cache.

### Phase 3: Agent Workflow (Status Rollups & Goto)
- Initial hydration (`program_status`, `process`, `title`, `pwd`) and live handling of `program_status_changed`/`removed`, `progress_report`, `process_changed`, `title_changed`, `desktop_notification` (sanitized OSC 9/777), and `bell`.
- `(BlockId, RecordId)` per-client unseen `Done` tracking and `Blocked > Error > Working > Done > Idle` + progress rollups in pane headers, tabs, and sidebar.
- Goto picker (`prefix+g`) with `/` fuzzy search, `s` session filter, `b/e/w/d/i/a` state filters, section jumps, and location footer.

### Phase 4: Power Features and Multi-Host
- Copy mode (`prefix+[`) via `ghostty_vt` search/selection, alt-screen viewport handling + screen-switch epoch, OSC 133 prompt jumps, `terminal.format` + `blob_read` for large yanks, and mouse drag-select (`Shift+drag` override).
- Navigate (`prefix+w`) and Resize (`prefix+r`) modes, right-click context menus, inline prompt/confirm dialogs, interactive `rex.ui` prompts, and `focus_history.reverse` (`prefix+o`).
- Rex floating layers overlay rendering and manipulation.
- Multi-host sidebar grouping (`hosts.list`, SSH/WSS/Tailscale connections, per-host reconnect/pairing UI) and `--print-config`/`--check`.

---

## 10. Explicit Non-Goals (v1)

- **Custom background server or local session persistence**: Rex owns sessions, PTYs, and restore; `rtui` stores only config and ephemeral UI preferences.
- **Screen-scraping agent detectors**: rely on Rex's native OSC 7501 `program_status` records and process/bell events; add heuristic adapters only if a critical agent lacks OSC 7501 support.
- **Inline Kitty/Sixel image passthrough inside tiled splits**: incompatible with cell-diff TUI composition (the Kitty decoder is still installed in `ghostty-vt` so snapshots decode cleanly); defer passthrough until single/zoomed pane support is warranted.
- **Built-in git worktree manager or agent-integration installer**: invoke via normal shells or Rex actions rather than duplicating `git`/`herdr` tooling inside the TUI client.
