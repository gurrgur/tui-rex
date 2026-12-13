# tui-rex: Herdr-like TUI Client for Rex

## 1. Purpose and Core Thesis

`tui-rex` is a terminal user interface client for the [Rex](https://www.superlogical.com/rex) terminal multiplexer that brings [Herdr](https://herdr.dev/tui/)'s agent-centric workspace workflow to any terminal emulator.

Unlike Herdr—which runs its own background daemon, PTY manager, and `session.json` layout store—`tui-rex` is a **thin client with zero custom server**. Process persistence, PTY ownership, split layouts, multi-host routing, undo-close, and program/agent status tracking remain entirely in the Rex server. Detaching `tui-rex` cleanly exits the TUI while every session, window, and block keeps running on Rex.

### Concept Mapping

`tui-rex` adopts the 1:1 mapping established by `herdr2rex`:

| Herdr Concept | Rex Primitive | Notes |
| --- | --- | --- |
| Workspace | `session` | Top-level project container in the sidebar (grouped by host in multi-host mode). |
| Tab | `window` | Split layout inside a session, rendered in the top tab strip in server order. |
| Pane | `block` (`com.superlogical.terminal` + fallback for non-terminal blocks) | Terminal blocks use Rex's libghostty core; non-terminal blocks (`fs`, `onboarding`, `tunnel`) render as placeholder panes preserving split geometry. |
| Agent state | `program_status` (OSC 7501 record tree) + OSC 9;4 + bell + `process` | Native Rex `block_event`s and block methods; no screen-scraping in v1. |
| Multi-client sizing | `session.own_block` / `session.disown_block` | Explicit block ownership lets each client size the blocks it actively owns. |
| Detach | Process exit | Server keeps running; connection drop hands ownership to the next waiting client. |

---

## 2. Technology Stack

Implemented in **Rust** to match Rex's ecosystem (`rexrs`, `ghostty-vt`) and guarantee low-latency cell diffing:

- **`rexrs` (`tokio`)**: Pinned/vendored at the same revision as `rex-rune` (API revision 37), configured with `ClientBuilder::api_revisions(0..=37)`. Capabilities are gated on the negotiated server API revision (`data_tickets` ≥ 8, floating layers ≥ 13, `client_prompt_requested` ≥ 17, `focus_history` ≥ 19, `undoable` removal ≥ 33, `format` area ≥ 37).
- **`ghostty-vt` (`=0.8.0`, vendored with `rex-rune` patches)**: Client-side VT state machine ingesting Rex's `GHOSTSNP\x01\x00` snapshot envelope and live VT bytes. Upstream crates.io `0.8.0` rejects image-bearing snapshots; `tui-rex` vendors the `rex-rune` patchset (history + Kitty image record consumption, PNG normalization, 64 MiB/terminal image cap, `DeltaPrompt` for optional OSC 133 prompt navigation). **All `ghostty-vt` handles are `!Send` and `!Sync`** and are confined to per-host single-threaded runtimes (see §7).
- **`tokio-tungstenite` + `rustls`**: Per-block binary WebSocket connections for `rex.data.terminal.v1` data streams.
- **`ratatui` + `crossterm`**: Alternate-screen cell buffer renderer, SGR 1006 mouse tracking, bracketed paste, and Kitty keyboard protocol (`PushKeyboardEnhancementFlags` when probed as supported).
- **`arboard`** (optional clipboard fallback, enabled with target-appropriate backends: both `wayland-data-control` and X11 on Linux).
- **`serde` / `toml` / `clap`**: Configuration (`~/.config/tui-rex/config.toml`), ephemeral UI state (`${XDG_STATE_HOME:-~/.local/state}/tui-rex/state.json`), and CLI flags (`--server`, `--session`, `--config`, `--print-config`, `--check`).

> **Reuse path:** Wire, transport, snapshot, and activity modules mirror `rex-rune`'s headless core (`--no-default-features`). `tui-rex` starts as a standalone crate decoupled from GUI dependencies, with clean boundaries so shared Rex protocol crates can be factored out later.

---

## 3. Connection, Streaming, and Sizing Pipeline

```
Rex Server (1+ hosts)
 ├── Control Channel (1 per host, on host's LocalSet thread)
 │    ├── Bootstrap: session.bootstrap(event_scope="all", attach_session_ids=[...],
 │    │                data_tickets=[{creator_name:"com.superlogical.terminal",
 │    │                               data_ref_id:"terminal",
 │    │                               subprotocol:"rex.data.terminal.v1"}])
 │    ├── Ongoing attach: session.attach(session_id) before data.connect / own_block / client.key
 │    ├── Server events (seq-ordered, no gaps, 8 MiB server lag cap):
 │    │                session_*, active_window_changed, block_owner_changed,
 │    │                block_event, event_dropped, client_prompt_requested, client_prompt_ended
 │    └── Mutations: session.* / block.close / client.key (pipelined) / block.event / client.reply
 │
 └── Data Channels (rex.data.terminal.v1, active window only, on host's LocalSet thread)
      ├── Ticket: data.connect(session_id, block_id, data_ref_id="terminal",
      │                        subprotocol="rex.data.terminal.v1")
      ├── Handshake (8 s timeout):
      │    HELLO  0x01 || 16B ticket  (or RESUME 0x02 || 16B token || u64 LE offset)
      │    → WELCOME 0x81 || 16B token || 3B pad || u32 LE retention_ms || u64 LE nonce (32 B)
      │    → REJECT  0x82 || u8 reason
      ├── Initial state: thread-local Kitty decoder installed BEFORE first decode;
      │                  multi-frame GHOSTSNP\x01\x00 scanned to FINISH (tag 6, ≤256 MiB)
      │                  with decoder.source_offset() == Some(end) → ghostty_vt::Terminal
      ├── Live stream: ApcParser splits raw VT bytes from nonce-matched Rex APC metadata
      │                (\x1b_rex1;<nonce>;<json>\x1b\\)
      └── Render handoff: owned Frame snapshot (per-pane SYNC_OUTPUT hold ≤1 s)
                          ──(bounded latest-wins channel)──► dedicated Render OS Thread
                          ──► ratatui::Buffer → outer terminal (BSU/ESU \x1b[?2026h/l)
```

### Key Protocol Invariants

1. **Session attachment, `event_scope: "all"`, and event pruning:**
   - `data.connect`, `session.own_block`, `session.disown_block`, and `client.key` require explicit session attachment via `session.attach` or `session.bootstrap`. (`session.attach_all` may be combined with `session.attach`, but does not itself attach sessions.)
   - `event_scope: "all"` is required to receive `block_event` (`program_status_changed`, `bell`, `progress_report`, etc.) and client prompt events. Because `event_scope: "all"` delivers events for every session on the host, `tui-rex` processes lightweight sidebar/activity metadata across all sessions, attaches lazily when a session is opened/rendered (plus the initial restored session in `bootstrap`), and immediately drops irrelevant detail for unattached sessions so ingestion stays well below Rex's **8 MiB server-side lag disconnect threshold**.
   - Note that `session.bootstrap` ignores `preferred_session_id` when `attach_session_ids` is set, and `data_tickets` is capped at 8 entries (issuing tickets only for visible blocks in attached sessions).

2. **Per-value `seq` floors and `event_dropped` recovery:**
   Server events arrive strictly in order without sequence gaps (if a client falls >8 MiB behind, the server closes the connection). Drops are signaled explicitly by `event_dropped` carrying `{ event_type, session_id, block_id, block_event_name, drop_seq }`.
   - **Per-value floors (no blanket drop):** `session.view` and `session.attach` carry layout only—never `title`, `process`, or `program_status`. Dropping all events with `seq <= reply.seq` would discard live agent updates. Instead, `tui-rex` maintains separate sequence floors:
     - **Layout floor** per session, advanced by `session.view` / `session.attach` `reply.seq` (applied only to layout events).
     - **Per-block value floors** for `title`, `process`, and `program_status`, updated independently by their own read-back replies and live events (`>=` accepts read-back replies; `>` accepts live reports).
   - **Targeted `event_dropped` recovery:**
     - `session_view_changed` / layout drop → re-fetch `session.view` for `session_id`.
     - `block_event` drop → re-read only the affected block's `program_status` / `title` / `process` (honoring per-value floors).
     - `ports_changed` / `program_resume_changed` → trigger their targeted reads if subscribed.
     - Control reconnect → mark host `STALE`, re-bootstrap, re-hydrate attached sessions, clear `STALE`.

3. **Data handshake, `REJECT` handling, and active-window streaming (no LRU in v1):**
   - Tickets are base64url-encoded 16-byte single-use tokens bounded by `expires_in_ms` (~60 s), user identity, and subprotocol. Handshakes enforce an 8 s timeout, and consumed tickets are never re-sent.
   - `RESUME` is attempted only within `WELCOME.retention_ms` after a transport drop and verifies `resumed.nonce == previous.nonce` while preserving `ApcParser` state across the boundary. Any expired window, nonce mismatch, or retryable `REJECT` (including `0x01` unknown/used/expired/revoked ticket) falls back **once** to a fresh `data.connect` ticket + snapshot rather than looping. Subprotocol mismatch (`0x07`), post-handshake WebSocket close `1008` (block lacks `terminal` ref), or a failed retry surfaces an inline pane error with manual Retry.
   - `ApcParser` matches the per-channel `\x1b_rex1;<nonce>;` prefix (a framing discriminator against inner PTY output, not cryptographic authentication).
   - **Active-window streams only (v1):** Rex already retains terminal state on the server, and snapshots can be up to 256 MiB. To keep memory bounded and avoid background decode jank, `tui-rex` opens `rex.data.terminal.v1` streams only for visible terminal blocks in the active window. Switching tabs closes prior window streams and shows a lightweight `"Restoring..."` placeholder while the new window's snapshots decode off the render thread.

4. **Snapshot decode ordering and preconditions:**
   - **Before the first snapshot on any VT thread**, install the thread-local Kitty graphics decoder (`ghostty-vt`'s `snapshot::Decoder` aborts on image records otherwise) and configure its per-terminal 64 MiB storage limit.
   - `SnapshotBuffer` scans `GHOSTSNP\x01\x00` record-by-record across WebSocket frames until the `FINISH` record (tag `6`, hard cap 256 MiB), and **asserts `decoder.source_offset()? == Some(end)`** so truncated snapshots are rejected rather than installed.
   - Immediately after installing a decoded `ghostty_vt::Terminal` and before feeding live bytes:
     1. Call `set_clipboard_write_policy(Deny)` (prevents duplicate client-side OSC 52 writes alongside Rex clipboard events).
     2. Call `set_size_reports(false)` (prevents dead-end client-side size replies).
     3. Drain `terminal.events()`.
     4. Apply default cursor style only when non-`Block`.

5. **Multi-client focus, ownership, and pane sizing (no ping-pong):**
   `session.focus_block` and `active_window_changed` are server-global state shared across all attached clients (e.g., Rex desktop + `tui-rex`).
   - `tui-rex` maintains a **client-local active session and window** for rendering, decoupled from other clients' navigation.
   - On viewing a window, `tui-rex` queries `com.superlogical.terminal.size` (`owner`, `desired[]`) and calls `session.own_block(session_id, block_ids, mode="request")` so it claims unowned blocks without stealing blocks owned by another client.
   - `session.focus_block` and `session.own_block(..., mode="take")` are sent **only on explicit user intent** (clicking a pane, typing into it, or committing a Goto/navigation jump). Self-initiated `active_window_changed` and `block_owner_changed` events are echo-suppressed.
   - For owned blocks, `tui-rex` sends `com.superlogical.terminal.resize` with `{ columns, rows }` and optional `{ cell_width_px, cell_height_px }`. **Pixel dimensions must be sent together in `1..=65535` or both omitted** (many SSH/tmux/screen environments report `ws_xpixel = 0`, which triggers `bad_request` if sent); when available, prefer the server's `cell_*_px` from `terminal.size`/`resize` APC over `TIOCGWINSZ` for consistency. Resize requests are debounced 16–33 ms during drags, and the server's `resize` APC (`{type:"resize", cols, rows, cell_width_px, cell_height_px}`) is **authoritative** for local viewport dimensions.
   - For blocks owned by another client, `tui-rex` renders the server's dimensions clipped/cropped to the pane viewport with a subtle size badge in the header. On reattach after a prior detach (which hands ownership to the next client in line), `tui-rex` always reads `terminal.size` before sending resizes.
   - `tui-rex` does **not** call `session.disown_block` on every tab switch (which invites another client's `mode="request"` to steal and reflow hidden panes).

6. **Inner/outer sync output, theming, sanitization, and `rex.ui` prompts:**
   - **Inner synchronized output (mode 2026):** when a pane has `Mode::SYNC_OUTPUT` set in `ghostty_vt`, `tui-rex` holds frame publication for that pane until the program clears mode 2026, capped at **1 second** (prevents blank flashes during full-screen app redraws/resizes). Outer flushes remain wrapped in `\x1b[?2026h` ... `\x1b[?2026l`.
   - **Grapheme & wide-cell fidelity:** map `ghostty_vt` cells using `graphemes_utf8()`, `CellWide::{Narrow, Wide, SpacerTail, SpacerHead}`, and `ghostty_vt::unicode::grapheme_width` (mode 2027 aware, never `unicode-width`). Write each wide symbol once at its head cell, leave `SpacerTail`/`SpacerHead` blank, and never push pane output through `ratatui`'s `set_stringn`.
   - **Sanitization (security boundary):** before emitting outer OSC 9/777 notifications or drawing server-supplied labels/titles/paths in chrome, strip all C0/C1 control bytes (`\x07`, `\x1b`, `\x9c`), remove bidi override codepoints, cap length, and truncate with `grapheme_width`.
   - **Theming & color degradation:** `tui-rex` themes its own chrome locally, maps default terminal background to `Color::Reset` (or configured card fill), and respects each block's `theme` APC. `com.superlogical.terminal.set_theme` (which replaces a block's default colors once owned) stays off by default for consistent local theming (`[ui] push_theme_to_server = false`). Detect truecolor (`COLORTERM=truecolor|24bit` / terminfo `Tc`) and quantize RGB to the 256-color cube otherwise.
   - **Mandatory `rex.ui` prompt handling (API ≥ 17):** handle `client_prompt_requested` (`call_id`, `kind: input|pick`, `timeout_ms`) and `client_prompt_ended` from Phase 1. Until interactive prompt dialogs land, immediately reply via `client.reply` with `error: { code: "not_supported", message: "..." }` (never `{ "cancelled": true }`, which would cancel the prompt on the user's other Rex devices); once interactive dialogs land, show the `Prompt` chip, support re-offers with rejection messages, and clear the chip on `client_prompt_ended`.

---

## 4. UI Layout and Visual Hierarchy

```
┌─ Sessions ─────────────┬─ [1:agents ●] [2:logs] [3:server] [+] ────── [LOCAL] [RESIZE] ┐
│ ▾ local                │ ┌─ claude · working ──────────┬─ bash ──────────────────────┐ │
│   ! tui-rex     blocked   │ │                             │                             │ │
│   ◐ rex-rune working   │ │   ghostty_vt cell grid      │   ghostty_vt cell grid      │ │
│   ✓ dotfiles done      │ │                             │                             │ │
│   · scratch            │ │                             ├─────────────────────────────┤ │
│ ▸ devbox (tailnet)     │ │                             │   cargo test · failed       │ │
│                        │ └─────────────────────────────┴─────────────────────────────┘ │
└────────────────────────┴───────────────────────────────────────────────────────────────┘
```

### Chrome Regions

1. **Workspace Sidebar** (left, collapsible via `ctrl+shift+b`, draggable width, default 24 cols; auto-collapses below `sidebar_auto_collapse_cols`, default 90):
   - Groups Rex sessions by host (single-host omits the host header row).
   - Displays sanitized session label + rolled-up agent status badge and attention count.
   - Supports session create/rename/destroy via the command palette or context menu.

2. **Top Tab Strip** (1 row):
   - Active session's Rex windows in server order (`1..9` index prefix, configurable).
   - Tabs show a custom name or an automatic title from the tiled panes' shared working directory, first available directory, or app/process. Colliding automatic titles add parent directories where possible. `Rename Tab` with a blank name restores automatic naming. Tabs retain activity markers; progress and zoom stay in the pane header and status bar.
   - Trailing `+` creates a window (`session.new_window`).
   - (Moved to the status bar, right-aligned before `⌘ Commands`.) Chips in fixed order: active mode (`RESIZE`, `COPY`, `PALETTE`, …), server-backed zoom chip (`ZOOM`, derived solely from `window.tiled_zoomed_block_id`), waiting `rex.ui` prompt chip, input-stall notice, and connection health (`STALE` / `RECONNECTING` / `OFFLINE`).

3. **Pane Viewport**:
   - Renders Rex's split tree with thin single-cell dividers (`│`, `─`, `┼`)—no double borders around panes.
   - **Non-terminal blocks** (`com.superlogical.fs`, `onboarding`, `tunnel`, etc.): retained in split-tree geometry and rendered as a clean placeholder pane showing block label, creator flavor, and summary from `session.describe_block` (so mixed windows never break layout math or disappear).
   - **Pane header** (1 row, `auto` / `always` / `hidden`; `auto` hides for a single unzoomed pane): block label or foreground process, activity state (`blocked: permission`, `working`, `done`, `error`), OSC 9;4 progress indicator, unowned crop size badge when applicable, and compact `[z]`/`[x]` click targets.
   - **Cursor & focus cue**: inspect `ghostty_vt::render::Cursor` (`visible`, `blinking`, `at_wide_tail`, `password_input`, `visual_style`). Hide the outer cursor when `!visible`, the cursor cell falls outside an unowned pane's crop, or `password_input` is set; snap `at_wide_tail` to the wide-character head cell; map `(visual_style, blinking)` to `SetCursorStyle::{Steady,Blinking}{Block,Underline,Bar}`. Pair with an accented pane header/divider segment.
   - **Zoom (`ctrl+shift+z`)**: calls `session.zoom_block` and renders strictly from `window.tiled_zoomed_block_id`.
   - **Floating layers**: Rex floating layers (`session.float_block`, `session.new_layer`, API ≥ 13) render as z-ordered bordered overlays above tiled panes, supporting move/resize (`session.resize_layer`) and raise/minimize (`session.raise_layer`, `session.set_layer_state`).

4. **Overlays**:
   - **Command Palette (`ctrl+shift+p` / `alt+shift+p`)**: `>` lists every registry command with its chord; deleting `>` (or `ctrl+shift+g`) switches to the goto view of every pane across hosts and sessions (fuzzy search, `Tab` cycles the state filter, location footer). Destination pickers back "Move Pane to…" / "Move Tab to Session…". See `REDESIGN.md` §4.
   - **Context Menu**: right-click popup tailored to target (Pane: Split right/down, Zoom, Rename, Float, Disown, Yank/Copy, Close, Undo close; Tab: Rename, Move, Transfer to session, Close; Session: New tab, Rename, Destroy).
   - **Shadowed server bindings**: on connect, `client.keymap` is compared against every bound chord; shadowed Lua bindings are flagged in the status bar and listed in the palette footer.
   - **Inline Prompt / Confirm Dialog**: single-line cursor-editable field (Emacs/readline shortcuts, grapheme-aware) for renames, new sessions, and close confirmation. Note that `block.close` replies return `{ block_id, revision }` (not undo metadata), and servers ≥ API 33 ignore the legacy `undoable` flag; `tui-rex` tracks undo eligibility client-side, coalesces close against in-flight focus/layout RPCs, handles `keep_last` `bad_request` cleanly on the last pane, and surfaces a brief undo hint naming the `pane.undo_close` chord.

---

## 5. Input Handling and Modes

### Mouse-First Interaction

Enabled by default (`[ui] mouse_capture = true`; disableable for pure keyboard workflows):

- **Shared `Rect → block-cell` transform**: a single mapping function translates outer terminal `(col, row)` into block-relative `(x, y)` cells for rendering and mouse forwarding, applying unowned crop offsets, viewport clipping, and wide-cell snapping.
  - **New hit-tests outside the cropped pane region are dropped**, never clamped.
  - **Active selection drags and divider drags clamp** coordinates to the pane/split edges so dragging past a border stays smooth.
- **Modal overlay capture**: while any overlay (palette, context menu, prompt) is open, pane mouse forwarding is completely suppressed so clicks/wheels never leak through.
- **Click**: focuses sidebar session, tab, pane, or overlay item. Pressing inside a pane claims ownership (`mode="take"`) and focuses (`session.focus_block`); motion, release, and wheel events do **not** claim ownership or steal focus.
- **Drag divider**: hit-testing a divider resolves `(direction, before_block_id, after_block_id)` directly from the layout tree. Target `ratio ∈ (0, 1)` is computed from split geometry minus divider/header cells, sent via `session.resize_pane` with at most **one in-flight request per border per frame**, deduplicating stale replies by `revision`.
- **Buttons**: pane headers carry split right / split down / maximize / close (`[ui] icons`), the sidebar header has `+` new-session buttons, and the status bar has the `⌘ Commands` palette button. The active session, tab and pane header share one highlight (bold white on deep steel blue, xterm-256 colour 24). Hovering shows the command and chord in the status bar.
- **Tab close**: every full-width tab shows a `×` (red on hover, "Close Tab · name" hint); truncated tabs omit it. Middle-click closes any tab. Closing follows `close_confirm`.
- **Scrollbars** (herdr-style): terminal panes reserve a 1-column lane at the right edge; while there is scrollback it shows a `▕` track and a thumb sized to the visible share of history. Clicking jumps, dragging the thumb scrolls. Alternate-screen apps and non-terminal blocks get the column back.
- **Drag to arrange** (REDESIGN.md §5.3–§5.6): tab pills, sidebar sessions and pane titles act on release when not dragged; dragged, they reorder tabs and sessions, transfer tabs to sessions, and insert or swap panes (hovering another tab peeks at it locally). Esc or right-click cancels.
- **Wheel (three routes, matching `rex-rune`)**:
  1. If hovered over sidebar/tab/overlay → scroll that widget.
  2. Over a pane with mouse reporting enabled (from local `ghostty_vt` modes, with `com.superlogical.terminal.modes` as fallback) → forward `block.event(type="wheel", { x, y, delta_x, delta_y })` with `±1` per step, capped at ≤8 repeats per gesture.
  3. Over a pane on the alternate screen with DECSET 1007 (`Mode::ALT_SCROLL`) active → synthesize Up/Down keys via the normal key pipeline.
  4. Otherwise → scroll local `ghostty_vt` scrollback.
- **Drag-select & `Shift` rule**: dragging inside a pane creates a live coordinate-anchored selection (survives output redraws; clears on resize or alt-screen flip) and copies on release via OSC 52 (+ optional `arboard`, capped with honest `"copied (truncated)"` feedback when exceeding safe OSC 52 size limits). `Shift+drag` overrides pane mouse reporting; **forwarded mouse `mods` (`"+"`-joined string, never a bitmask) must always strip `shift`** because forwarding Shift leaves server button reporting stuck for the block.

### Keyboard Model (prefix-free)

There is no prefix key. Superseded design: see `REDESIGN.md` §3.

```
  ┌───────────┐  bound chord (ctrl+shift+…)  ──► run registry command (src/commands.rs)
  │ Terminal  │  palette / menu "Resize Pane…" ──► Resize mode   (Esc/Enter back)
  └───────────┘  palette / menu "Copy Mode"    ──► Copy mode     (Esc back)
        │        anything else                 ──► forwarded to the pane
        └── overlays: Palette, ContextMenu, Prompt, Confirm, RexPrompt
```

1. **Terminal Mode (default):**
   - Matches the keymap (`src/input/keymap.rs`): registry defaults overridden by `[keys]`. Kitty's alternate-key reporting drops SHIFT from shifted letters, so `restore_shift` re-adds it before matching and forwarding. Without the kitty protocol, `ctrl+shift+<char>` chords are disabled (they are the same byte as `ctrl+<char>`); `alt+shift+p` and modified arrows/pgup/pgdn still work. `pane.send_next_key` forwards one bound chord to the pane.
   - **Pipelined logical `client.key` forwarding:** Normal keys are sent through `client.key` (requiring active session attachment) via a **bounded fire-and-forward queue (`MAX_IN_FLIGHT = 64`)**—never awaiting each keystroke synchronously, because Rex Lua handlers can run up to 5 s before timing out. An 8 s staleness timer aborts wedged in-flight input and surfaces an `"input stalled"` chip without replaying keys. Reserve `block.event(type="key")` strictly for explicit `send_key` bypasses.
   - **Logical payload & `crossterm` reality:** Send `{ key, mods, consumed_mods, text, unshifted_codepoint, composing: false, action: "press|repeat|release" }`, letting **Rex's server-side libghostty** encode Kitty keyboard, application cursor, and application keypad bytes. Because `crossterm` exposes logical `KeyCode` rather than physical scancodes or IME composition events, `tui-rex` sends `composing: false`, uses `key: "unidentified"` for unmapped keys, and populates `text` + `unshifted_codepoint` for accurate layout-dependent typing (noting that Rex Lua bindings keyed on physical W3C codes are best-effort under non-US layouts).
   - **Outer Kitty protocol negotiation:** Probe `crossterm::terminal::supports_keyboard_enhancement()` at startup; push enhancement flags only when supported, forward `release` events only when the outer terminal reports them, and pop flags on every exit/suspend path.
   - Bracketed pastes forward via `block.event(type="paste")`.

2. **Default chords** (every command is also in the palette; see `src/commands.rs`):

   | Chord | Command |
   | --- | --- |
   | `ctrl+shift+p`, `alt+shift+p` | Command palette |
   | `ctrl+shift+g` | Go to pane |
   | `ctrl+shift+t` / `ctrl+shift+n` | New tab / new session |
   | `ctrl+shift+w` | Close pane |
   | `ctrl+shift+d` / `ctrl+shift+e` | Split right / down |
   | `ctrl+shift+z` | Maximize / restore pane |
   | `ctrl+shift+←↑↓→` | Focus pane |
   | `ctrl+shift+pageup` / `pagedown` | Previous / next tab |
   | `ctrl+shift+a` | Jump to pane needing attention |
   | `ctrl+shift+b` | Toggle sidebar |
   | `ctrl+shift+space` | Copy mode |
   | `ctrl+shift+u` | Undo close |
   | `ctrl+shift+q` | Detach |

   **Terminal setup.** Many emulators bind `ctrl+shift+t/n/w/p/…` themselves (kitty's `kitty_mod`, Windows Terminal, GNOME Terminal, Konsole, Ghostty on Linux); an intercepted chord never reaches tui-rex, so unbind it in the emulator or remap it in `[keys]`. Inside tmux, set `extended-keys on` and `extended-keys-format csi-u`, otherwise tui-rex sees legacy input. `alt+shift+p` and the palette always work.

3. **Resize Mode ("Resize Pane…"):**
   Resolves the adjacent `(direction, before_block_id, after_block_id)` border for the focused pane from the layout tree and steps `ratio` (`5%` per press, `1%` with Shift, clamped `(0.05, 0.95)`) via serialized `session.resize_pane` calls. `Esc`/`Enter` exits.

4. **Copy / Yank Mode ("Copy Mode", `ctrl+shift+space`):**
   Delivered incrementally to keep v1 lean:
   - **v1 baseline:** quick yank of screen or scrollback via `com.superlogical.terminal.format` (`area`, API ≥ 37) + `blob_read` for large payloads, plus mouse drag-select (`Shift+drag` override) and scrollback paging (`PgUp`/`PgDn`/`Ctrl+u`/`Ctrl+d`) with alt-screen viewport awareness (`scrollback: None` on alt screen, auto-exit on screen-switch epoch).
   - **Phase 4 extension (if needed):** full vim motions (`h/j/k/l/w/b/e/{/}`), smart-case `/` / `?` search via `ghostty_vt` primitives, and OSC 133 prompt jumps (`[`/`]`, backed by the vendored `DeltaPrompt` patch).

---

## 6. Agent Activity and Unseen-Completion Model

Rex's `com.superlogical.terminal` natively tracks a **hierarchical tree of status records** per block (root record for the primary program plus nested child ids like `build/test` for subagents/tasks).

### Exact Events and Hydration

- **Initial hydration** (on session attach / targeted `event_dropped` resync): batch `block.method` calls to `com.superlogical.terminal.program_status` (returns `records[]`), `process`, `title`, and `pwd`, recording each reply's `seq` in its per-value floor.
- **Live events** (received under `event_scope: "all"`):
  - `program_status_changed`: `{ id?: string, record: { state, kind?, app?, effective_app?, title?, msg?, progress?, updated_at } }` — missing `id` normalizes to `""` (root record); `effective_app` wins over `app`; unknown `state` normalizes to `idle`; `progress` is nullable and valid only for `working`/`blocked`; `live` is tracked client-side (`true` for live events, `false` for read-back hydration).
  - `program_status_removed`: `{ ids: string[] }`.
  - `progress_report`: `{ state ∈ { set, indeterminate, pause, remove, error }, progress?: 0..=100 }`.
  - `process_changed`, `title_changed`, `desktop_notification`, `bell`.
- **Coding harnesses:** interactive Pi 1.10.0 reports working, blocked, done, and error through OSC 7501. Run `pi` directly in a Rex pane; no extension is needed. If an intermediate terminal layer prevents capability detection but passes OSC through, try `PI_PROGRAM_STATUS=1 pi`. Other harnesses can report status through the same protocol; no tui-rex allowlist is required.
- **Fallback for non-OSC-7501 programs**: surface foreground `process`, `bell`, and `desktop_notification` cues without scraping screen text.

### Tree Rollup and Per-Client Unseen `Done` Tracking

- **Record-tree rollup per block** (prevents a finished child subagent from marking a still-working parent `Done`):
  - Any descendant in `Blocked` (`permission | question | auth`) or `Error` escalates the block (`Blocked > Error`).
  - Otherwise, if the root record or any descendant is `Working`, the block is `Working`.
  - A block rolls up to `Done` **only when the root record reports `done`** (and no descendant is `Blocked`/`Error`/`Working`).
  - Otherwise `Idle`.
- **Window / Session rollup**: `Blocked > Error > Working > Done (unseen) > Idle`.
- **Progress rollup** (multiple blocks reporting OSC 9;4): `error > pause > set / indeterminate`.
- **Per-client unseen `Done` tracking:**
  Keyed by `(BlockId, RecordId) → (updated_at, ProgramState)`:
  - Hydration records (`live = false`) initialize as already seen so reattaching never floods the sidebar with stale completions.
  - A `live = true` transition into `Done` while that block is **not** locally visible/focused marks `(BlockId, RecordId)` unseen and lights up the `Done` badge (subject to optional TTL decay so abandoned tabs don't stay green forever).
  - Viewing/focusing that block in *this* client advances its local seen map, clearing `Done → Idle` locally without affecting any other attached Rex client.

---

## 7. Internal Module Structure, Threading, and Lifecycle

```
src/
├── main.rs            # CLI (--server, --session, --config, --print-config, --check), signals, teardown
├── config.rs          # TOML config, keybinding parser, truecolor/256 detection, state.json persistence
├── rex/
│   ├── host.rs        # Per-host current-thread tokio Runtime + LocalSet owning !Send ghostty_vt handles
│   ├── client.rs      # rexrs control conn, autostart/probe, bootstrap, per-value seq floors, event_dropped
│   ├── stream.rs      # rex.data.terminal.v1 WS, HELLO/RESUME/REJECT, GHOSTSNP + Kitty decoder + ApcParser
│   ├── input_queue.rs # Pipelined client.key queue (MAX_IN_FLIGHT=64, 8 s staleness abort)
│   ├── state.rs       # Host → Session → Window → LayoutTree → Block (terminal + placeholder) & ownership
│   └── activity.rs    # Hierarchical ProgramState tree rollup, progress rollup, (BlockId, RecordId) seen map
├── input/
│   ├── keys.rs        # Terminal / Resize / Copy / Palette / Menu / Prompt state machine
│   ├── keys.rs        # crossterm KeyEvent → logical client.key payload + Kitty enhancement probe
│   └── mouse.rs       # Shared Rect→block-cell transform, hit-testing, 3-route wheel, divider/select drag
└── ui/
    ├── thread.rs      # Dedicated Render OS thread consuming latest-wins owned Frames, BSU/ESU stdout flush
    ├── terminal.rs    # ghostty_vt::RenderState → owned Frame (CellWide + grapheme_width + SYNC_OUTPUT hold)
    ├── sidebar.rs     # Host/session tree with rolled-up agent badges
    ├── tabs.rs        # Window tab strip + mode / server-zoom / prompt / stall / stale chips
    └── overlays.rs    # command palette, context menu, dialogs
```

### Threading and Backpressure Model (Eliminating `!Send` & 8 MiB Lag Hazards)

1. **Per-host single-threaded runtime (`LocalSet`):** Because `ghostty_vt::Terminal` and `RenderState` are `!Send`/`!Sync`, each connected Rex host runs on its own OS thread hosting a `tokio::runtime::Builder::new_current_thread()` + `tokio::task::LocalSet` (matching `rex-rune`). That thread installs the thread-local Kitty graphics decoder once before decoding any snapshot and owns the host's control WebSocket, active-window data WebSockets, and `ghostty_vt::Terminal` instances with zero mutexes.
2. **Dedicated Render OS thread (decoupled stdout I/O):** The host `LocalSet` extracts compact, owned `Frame` snapshots (respecting per-pane `Mode::SYNC_OUTPUT` 1 s hold cap) at most at 60 fps and pushes them into a **bounded latest-wins channel** to a dedicated Render OS thread. The Render thread performs `ratatui` cell diffing, 256-color quantization if needed, cursor placement, and BSU/ESU stdout flushes. If stdout stalls (e.g., slow SSH link or nested `tmux`), intermediate frames are dropped at the channel boundary—**WebSocket ingestion never stalls and never trips Rex's 8 MiB server disconnect limit**.
3. **Input OS thread / task:** Reads `crossterm` events and OS signals, runs the lightweight UI state machine, sends render invalidations to the Render thread, and dispatches non-blocking commands (including pipelined `client.key` sends) to the active host's `LocalSet`.

### Signal and Terminal Teardown Lifecycle

A single RAII `TerminalGuard` owns outer-terminal state (raw mode, alt screen, mouse capture, bracketed paste, Kitty enhancement flags, BSU active flag):
- **Panic hook**: installed *before* entering raw mode; calls `TerminalGuard::restore()` **first**, then delegates to the previous panic hook so backtraces print cleanly to the normal screen.
- **`SIGINT` / `SIGTERM` / `ctrl+shift+q`**: stop host runtimes cleanly (closing sockets lets the server hand off block ownership cleanly), persist last active `host / session / window` to `state.json`, run `TerminalGuard::restore()`, exit 0.
- **`SIGTSTP` / `SIGCONT`**: on suspend, end any active BSU bracket, pop Kitty keyboard flags, disable mouse/bracketed paste, leave alt screen, restore raw mode, and re-raise `SIGTSTP`. On `SIGCONT`, re-enter alt screen, re-apply probed modes, force full `ratatui` clear + repaint, and check outer terminal size for pending resizes.

---

## 8. Configuration, Autostart, State Persistence, and Multi-Host

Config at `${XDG_CONFIG_HOME:-~/.config}/tui-rex/config.toml` (`--print-config` prints effective config, `--check` validates syntax/keybindings); ephemeral last-location state at `${XDG_STATE_HOME:-~/.local/state}/tui-rex/state.json` (remembers last `host`, `session_id`, and `window_id` so startup reopens where the user left off).

```toml
[connection]
default_server = "local"     # Host label or address; falls back to Rex's default local socket
autostart = true             # Run `rex server start` if local socket probe fails

[ui]
mouse_capture = true
sidebar_visible = true
sidebar_width = 24
sidebar_auto_collapse_cols = 90
pane_headers = "always"      # "auto" | "always" | "hidden"
icons = "nerd"               # header button glyphs: "nerd" | "unicode" | "ascii"
pane_scrollbars = true       # 1-column scrollbar lane per terminal pane (shown with scrollback)
tab_numbers = true
close_confirm = "if_running" # "always" | "if_running" | "never"
done_badge_ttl_secs = 3600   # 0 = no decay
push_theme_to_server = false # Local theming by default
osc52_clipboard = true
osc52_max_bytes = 65536      # Fallback to arboard / report "(truncated)" above cap
forward_notifications = true

[keys]
# Command id -> chords; replaces that command's defaults. [] unbinds.
# "pane.split_right" = ["ctrl+shift+d", "alt+shift+d"]
# "host.detach" = []
```

### Autostart and Multi-Host Discovery

- **Local startup**: probe Rex's default local Unix socket. If absent and `autostart = true`, run `rex server start` with a bounded timeout and poll until `server.status` succeeds. If `rex` is missing or startup fails, render a non-hanging `"No Rex server available"` view with diagnostic details and Retry/Quit keys.
- **Multi-host**: query `hosts.list` on the local control connection to discover configured SSH, HTTPS/WSS, and Tailscale Rex servers. Each host spawns its own `LocalSet` thread with independent `client_id`, per-value `seq` floors, and reconnect backoff; unpaired hosts surface pairing state (`server.pairing.open` / `confirm` guidance) in the sidebar.

---

## 9. Phased Implementation Plan

> Phases 1–4 record the original prefix-based build. The prefix, Navigate mode, Help overlay and Goto picker have since been replaced by the command palette and keymap (`REDESIGN.md`).

### Phase 1: Vertical Slice (Attach, Stream, Safe Lifecycle)
- Cargo workspace setup (`rexrs` rev 37 pinned, vendored patched `ghostty-vt =0.8.0`, `ratatui`, `crossterm`, `tokio`, `tokio-tungstenite`).
- Per-host current-thread `LocalSet` + dedicated Render OS thread (latest-wins owned `Frame` channel) + `TerminalGuard` (panic, `SIGINT`/`SIGTERM`, `SIGTSTP`/`SIGCONT`, `prefix+q`).
- Local socket probe + `autostart` fallback screen; `session.bootstrap(event_scope="all", ...)` with per-value `seq` floors, targeted `event_dropped` resync, and mandatory `client_prompt_requested` (`{cancelled:true}`) / `client_prompt_ended` handling.
- `rex.data.terminal.v1` handshake (`HELLO`/`RESUME`/`REJECT`, 8 s timeout), thread-local Kitty decoder installed before first snapshot, `GHOSTSNP` decode with `source_offset == Some(end)` + preconditions, `ApcParser`, and `Mode::SYNC_OUTPUT` 1 s hold.
- Pipelined logical `client.key` queue (`MAX_IN_FLIGHT=64`, 8 s stall detection, Kitty enhancement probe), `session.own_block` + `terminal.size`/`resize` (both-or-neither `cell_*_px`) + authoritative `resize` APC, and `CellWide` + `grapheme_width` rendering with cursor gating.

### Phase 2: Herdr Layout, Chrome, and Mouse
- Split-tree rendering with thin dividers, non-terminal block placeholders (`session.describe_block`), pane headers (`auto`/`always`/`hidden`), server-backed zoom (`tiled_zoomed_block_id`), top tab strip (`1..9`, `Tab` last window, `+`, rename, close + `keep_last` handling + `client.undo_close`), and collapsible sidebar with `state.json` last-location restore.
- Full Prefix mode bindings (`c`, `v`, `-`, `h/j/k/l`, `H/J/K/L`, `z`, `x`, `u`, `n/p`, `Tab`, `b`, `N/W/D`, `T`, `?`), `client.keymap` shadow warnings, and C0/C1/bidi sanitization of all server labels.
- Shared `Rect → block-cell` transform (drop new out-of-pane hits, clamp active drags), press-only claim, Shift-stripped mouse forwarding, 3-route wheel handling (`block.event wheel` / `ALT_SCROLL` / local scrollback), and serialized divider drag-resize (`before_block_id`, `after_block_id`, `direction`, `ratio`).

### Phase 3: Agent Workflow (Status Rollups, Attention Jump & Goto)
- Initial hydration (`program_status`, `process`, `title`, `pwd`) and live handling of `program_status_changed` (nested `{id, record}`, `effective_app`), `program_status_removed` (`ids[]`), `progress_report`, `process_changed`, `title_changed`, sanitized `desktop_notification` (OSC 9/777), and `bell`.
- Record-tree block rollup (`Blocked > Error > Working > root Done > Idle`), OSC 9;4 progress rollup (`error > pause > set/indeterminate`), `(BlockId, RecordId)` per-client unseen `Done` tracking with TTL, and `prefix+a` jump-to-next-attention.
- Goto picker (`prefix+g`) with `/` fuzzy search, `s` session filter, `b/e/w/d/i/a` state filters, section jumps, and location footer.

### Phase 4: Power Features and Multi-Host
- Copy/Yank workflow (`prefix+[`): `terminal.format` (`area`, API ≥ 37) + `blob_read` yank, OSC 52 cap + `arboard` fallback + honest truncation notice, mouse drag-select (`Shift+drag`), scrollback paging with alt-screen epoch handling, and optional vim motions / `ghostty_vt` search / OSC 133 prompt jumps.
- Navigate (`prefix+w`) and Resize (`prefix+r`) modes, right-click context menus, inline prompt/confirm dialogs, interactive `rex.ui` prompt dialogs, and `focus_history.reverse` (`prefix+o`).
- Rex floating layers overlay rendering and manipulation.
- Multi-host sidebar grouping (`hosts.list`, SSH/WSS/Tailscale per-host `LocalSet` threads, pairing UI) and `--print-config`/`--check`.

---

## 10. Explicit Non-Goals (v1)

- **Custom background server or local session persistence**: Rex owns sessions, PTYs, and restore; `tui-rex` persists only config and last-viewed `host/session/window` in `state.json`.
- **Warm background LRU of inactive-window terminal streams**: Rex retains terminal state server-side; active-window streaming with a brief `"Restoring..."` placeholder avoids 256 MiB snapshot memory bloat and background decode jank.
- **Screen-scraping agent detectors**: rely on Rex's native OSC 7501 `program_status` record trees and process/bell events; add heuristic adapters only if a critical agent lacks OSC 7501 support.
- **Inline Kitty/Sixel image passthrough inside tiled splits**: incompatible with cell-diff TUI composition (the vendored Kitty decoder is still installed per VT thread so snapshots decode cleanly); defer passthrough until single/zoomed pane support is warranted.
- **Built-in git worktree manager or agent-integration installer**: invoke via normal shells or Rex actions rather than duplicating `git`/`herdr` tooling inside the TUI client.
