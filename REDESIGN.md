# tui-rex Input Redesign: Prefix-Free, Mouse-First, Discoverable

Status: proposal, rev 2 (incorporates the GPT-6.3 Astra review). This supersedes `DESIGN.md` §5 "Keyboard State Machine" and the prefix-related parts of §4 and §8.

## 1. Goals

- **No prefix key.** Remove `ctrl+b`, `Prefix` mode and `Navigate` mode.
- **Command palette** (`ctrl+shift+p`, as in VS Code) reaches every action. Trivial actions get direct `ctrl+shift+…` chords, for example `ctrl+shift+t` for a new tab.
- **Keep and extend herdr-style mouse control.** Right-click menus stay. Dragging a pane header rearranges panes. Dragging separators resizes, as today.
- **Discoverable buttons.** Pane headers carry window buttons (split, maximize, menu, close). The sidebar and tab bar get `+` buttons. Hovering a button shows what it does and its chord.

Non-goals:
- multi-key sequences
- vim-style modal navigation
- MRU ordering in the palette
- hover submenus
- drag ghost labels
- drag-to-dock for floating layers

## 2. Command Registry

New `src/commands.rs` holds a `Command` enum and a static table. The table is shared metadata and execution, not a universal dispatch layer.

```rust
struct CommandSpec {
    id: &'static str,              // "pane.split_right", stable, used in config
    title: &'static str,           // "Split Pane Right"
    category: Category,            // Pane | Tab | Session | View | Host | Copy
    default_keys: &'static [&'static str],
    destructive: bool,             // routes through Confirm
}
impl Command {
    fn enabled(&self, target: &Target, state: &HostState) -> bool;
    fn run(&self, target: &Target) -> InputAction;
}
enum Target { Block(BlockRef), Window(WindowRef), Session(SessionRef), Host(HostId), Focused }
```

Rules:
- **Explicit targets.** A `Target` holds the IDs (host, session, window and block) captured at the moment a menu opens, the palette opens or a drag starts. It is re-checked against the current snapshot when the command runs. If the target has gone, the command does nothing and shows a notice.
  - Existing commands that act on whatever is focused, like `SwapBlocks`, which reads its source from `state.active_target()` at `host.rs:2149`, gain explicit block-ID variants. A menu or drag must never act on whichever pane happens to have focus.
- **Shared by keys, palette, menus and buttons.** The keymap, the palette's command view, context menus (as lists of command ids), header buttons and Help all read the registry. It replaces the prefix table and `ContextMenuAction`.
- **Not in the registry:** destination lists ("Move to tab 3", "Move tab to session X"), drag gestures and overlay transitions. Destinations are picker entries (§4).

## 3. Keyboard

### 3.1 Modes

| Mode | Fate |
|---|---|
| `Terminal` | default. Matches the keymap; anything else goes to the pane |
| `Prefix`, `Navigate` | **removed** |
| `Resize` | kept as a tool mode, entered via the palette or the pane menu ("Resize Pane…"). Arrows/hjkl resize repeatedly, `Esc`/`Enter` exit |
| `Copy` | kept. Entered via `ctrl+shift+space`, the palette or the pane menu |
| `Goto` | becomes `Palette` (§4) |
| `ContextMenu`, `Help`, `Prompt`, `Confirm`, `RexPrompt` | kept |

No new `UiMode` is needed for dragging. Drags extend `ActiveDrag` in `input/mouse.rs` (§5.3).

### 3.2 Default bindings

| Chord | Command |
|---|---|
| `ctrl+shift+p`, `alt+shift+p` | `palette.commands` |
| `ctrl+shift+g` | `palette.goto` |
| `ctrl+shift+t` | `tab.new` |
| `ctrl+shift+n` | `session.new` |
| `ctrl+shift+w` | `pane.close` |
| `ctrl+shift+d` / `ctrl+shift+e` | `pane.split_right` / `pane.split_down` |
| `ctrl+shift+z` | `pane.toggle_zoom` |
| `ctrl+shift+←↑↓→` | `pane.focus_{left,up,down,right}` |
| `ctrl+shift+pgup` / `pgdn` | `tab.prev` / `tab.next` |
| `ctrl+shift+a` | `pane.next_attention` |
| `ctrl+shift+b` | `view.toggle_sidebar` |
| `ctrl+shift+space` | `copy.enter` |
| `ctrl+shift+u` | `pane.undo_close` |
| `ctrl+shift+q` | `host.detach` |

Notes:
- **Reserved:** `ctrl+shift+c` and `ctrl+shift+v` are never bound by default. They belong to the emulator's copy and paste.
- **`alt+shift+p`** is the fallback palette chord. It survives legacy encoding as `ESC P`, so the palette is always reachable from the keyboard, including with `ui.mouse_capture = false`.
- **Opt-in only:** `tab.select_{1..9}` (`alt+digit` clashes with readline's numeric argument) and `F1` (htop and mc use it).
- **`pane.send_next_key`** (palette only) forwards the next key to the pane unchanged. It is the escape hatch for a chord tui-rex has taken.

### 3.3 Emulator conflicts

Many terminal emulators bind `ctrl+shift+t/n/w/p/…` themselves: kitty's default `kitty_mod`, Windows Terminal, GNOME Terminal, Konsole and Ghostty on Linux. A key the emulator intercepts never reaches tui-rex, and the kitty protocol cannot change that. Mitigations:
- The README documents how to unbind these in common emulators.
- Every chord can be remapped (§3.5).
- The palette is always reachable via `alt+shift+p` and the `⌘` buttons.

### 3.4 Decoding: kitty, legacy, tmux

- **Shift recovery (fixes a real bug):** tui-rex requests `REPORT_ALTERNATE_KEYS` (`ui/thread.rs:181`). With it, crossterm 0.29 replaces the key with the shifted character and **clears SHIFT** (`crossterm/src/event/sys/unix/parse.rs:594-605`). So `ctrl+shift+p` arrives as `Char('P') + CONTROL`.
  - The matcher must treat an uppercase ASCII letter with modifiers as having SHIFT, before it normalizes case.
  - The same applies to shifted symbols, which arrive as their shifted character.
  - The same loss affected forwarding: panes received `ctrl+shift+p` as `ctrl+p`. Fixed in step 0 by `restore_shift` at the `InputRouter::handle_key` entry, so the matcher and the pane both see SHIFT.
- **Legacy ctrl+letter:** a plain `ctrl+letter` byte carries no shift information. Without kitty, `ctrl+shift+<letter>` chords are disabled so they cannot steal `ctrl+<letter>` from pane programs. Shift is never inferred from plain control bytes.
- **Legacy, modifiers kept:** xterm-style modified arrows and pgup/pgdn (`CSI 1;6A`) do carry modifiers. Those chords stay enabled.
- **tmux:** tui-rex inside tmux needs `extended-keys on` with `extended-keys-format csi-u`. Otherwise it behaves as legacy. This is documented.
- **One-time notice when the protocol is missing:** `ctrl+shift letter shortcuts off (no kitty keyboard protocol); alt+shift+p for commands`.
- **Test matrix** (done in step 0, `tests/key_decoding.rs`): recorded byte sequences go through crossterm's real parser, by way of a child process reading from a raw pty. The test asserts both the decoded event and the matcher result. Covered:
  - kitty CSI-u, with and without alternate keys, plus repeat, caps lock and super
  - tmux `csi-u` (no alternate-key field)
  - legacy ctrl, alt and alt+shift
  - xterm modified arrows and pgup
- **Nested tui-rex** is not covered: the inner tui-rex receives whatever rex's terminal encodes, so it is tested against rex rather than crossterm.
- **Shifted symbols are layout-dependent.** `ctrl+shift+1` arrives as `ctrl+!` on a US layout, so chords on shifted symbols must name the shifted character.
- **Caps Lock on legacy terminals:** `ESC P` (alt+shift+p) can also come from caps lock plus alt+p. This is accepted.

### 3.5 Config and migration

```toml
[keys]
"tab.new"          = ["ctrl+shift+t"]
"pane.split_right" = ["ctrl+shift+d", "alt+shift+d"]
"host.detach"      = []             # unbind
```

- **Chord grammar:**
  - modifiers: `ctrl`, `alt`, `shift`, `super`
  - keys: ASCII characters or named keys (arrows, `pgup`/`pgdn`, `home`/`end`, `space`, `tab`, `enter`, `f1`–`f12`)
  - All modifiers are compared exactly.
- **Precedence:** user entries replace that command's defaults completely.
  - A chord bound to two commands is a config error that names both commands.
  - A chord from the defaults that a user entry reuses is silently dropped from the default.
- **Legacy names are translated with a one-time warning**, not rejected:

| Old `[keys]` name | New id |
|---|---|
| `focus_pane_{left,down,up,right}` | `pane.focus_*` |
| `toggle_sidebar` | `view.toggle_sidebar` |
| `goto` | `palette.goto` |
| `next_attention` | `pane.next_attention` |

  Old `prefix+…` entries are dropped and `prefix` is ignored, each with a warning. Explicit empty lists (unbinds) are kept as unbinds.
- Unknown ids in new-style entries are errors.

## 4. Palette

The Goto overlay becomes `Palette`, which has typed entries:

```rust
enum PaletteEntry {
    Command { cmd: Command, target: Target },
    Goto(BlockRef),                               // existing Goto rows
    Destination { kind: MoveKind, dest: DestRef }, // "Move pane to tab 3: logs"
}
```

- **Views:**
  - **commands** (`>` prefix): every enabled command plus its bound chords, aligned to the right.
  - **goto** (no `>`): blocks, tabs and sessions.
  - **destination picker**: opened by "Move to…" in menus. It lists valid destination tabs and sessions, plus "New tab" when supported.
  - Typing or deleting `>` switches between the commands and goto views.
- **Filtering:** reuses the existing `filtered_goto_entries` matcher, generalised to entry labels.
- **Stable selection:** selection is tracked by the entry's identity, not its row index, so a snapshot that reorders rows never runs a different entry. Editing the query resets the selection to the best match (first row), as in VS Code. Destructive entries are never auto-selected: a row that becomes first by filtering is highlighted, but `Enter` on a destructive entry still goes to Confirm.
- **Confirm hardening:** `Confirm` ignores `KeyEventKind::Repeat` and needs a fresh press after it opens. On legacy terminals, which send no key-release information, it ignores Enter for 200 ms after opening. This stops a held Enter from accepting a confirmation it just opened.
- **Mouse:** reuses the Goto row slots (wheel, hover, click).

## 5. Mouse

### 5.1 Pane header (window title bar)

```
 claude · working ◐ ▓▓▓░ 62%                       ◫  ⊟  □  ≡  ×
 └ title area: click focus, drag move, double-click zoom
                                                    │  │  │  │  └ close
                                                    │  │  │  └─── pane menu
                                                    │  │  └────── maximize / restore
                                                    │  └───────── split down
                                                    └──────────── split right
```

| Button | Nerd Font glyph | Unicode | ASCII | Command |
|---|---|---|---|---|
| split right | `◫` (JetBrains Mono box glyph) | `◫` | `\|` | `pane.split_right` |
| split down | `⊟` (JetBrains Mono box glyph) | `⊟` | `-` | `pane.split_down` |
| maximize / restore | `U+F0293` nf-md-fullscreen / `U+F0294` nf-md-fullscreen_exit | `□` / `⊡` | `z` | `pane.toggle_zoom` |
| close | `U+F0156` nf-md-close | `×` | `x` | `pane.close` |

Revised after use: the menu button was dropped (right-click opens the pane menu), each button is a 3-cell tile with the glyph centred, and the Nerd glyphs were re-picked to fit one cell in the non-Mono JetBrainsMono Nerd Font, which draws the codicon split icons wider than a cell and off-centre.

- **The whole title area is the move handle.** There is no separate move button.
- **Icon set:**
  - `ui.icons = "nerd" | "unicode" | "ascii"`, default `nerd`.
  - A terminal cannot report font coverage. Remote and SSH users without a Nerd Font set `unicode`, which the README says.
- **Widths:** label widths are measured with `unicode-width`, and labels are clipped before the buttons. The rectangles used for drawing and for hit-testing come from the same function, so they cannot drift apart. Each glyph is assumed to be 1 cell plus 1 space of padding.
- **Narrow headers:** buttons fold away in this order: split down, split right, maximize, then menu. Close stays when the header is at least 4 cells wide. Every folded action is always present in the pane menu, so it is never unreachable, even with headers hidden.
- **Hover:** highlights the button and shows `Split Right · ctrl+shift+d` in the status bar.
- **Header visibility:** the default `ui.pane_headers` becomes `always`, so a single pane still shows its split buttons. `auto` and `hidden` remain.
  - A pane shorter than 2 rows has no header. It can still be moved via its menu: right-click on content when the pane has no mouse tracking, or the palette.

### 5.2 Menus

Menus are generated from the registry and filtered by `enabled()`. They are flat, with no submenus. When a menu has more rows than fit, it scrolls; today the excess rows are silently truncated (`overlays.rs:610`).

**Pane** (burger, header right-click, or content right-click when the pane has no mouse tracking):
1. Split Right, Split Down, Maximize/Restore
2. Swap Left / Right / Up / Down (only directions that have a neighbour)
3. Move to… (opens the destination picker)
4. Resize Pane…
5. Float Pane / Dock Pane, Minimize (floating)
6. Copy Mode, Yank Visible Screen
7. Disown Pane
8. Undo Close, Close Pane
9. More Commands… (palette filtered to `Pane`)

**Other menus:**

| Target | Items |
|---|---|
| Tab pill | Rename, Move Left/Right, Move to Session…, Close, More Commands… |
| Session row | New Tab, Rename, Destroy, More Commands… |
| Sidebar empty area / host header | New Session, Retry Connection, Collapse |
| Tab bar empty area | New Tab, Rename Session |

### 5.3 Drag lifecycle (shared)

`ActiveDrag` (`mouse.rs:20`) gains a pending state:

```
press on draggable ──► Pending{source IDs, origin, hit}
   │ release before 2-cell move ──► click action (select tab/session, focus pane)
   │ move ≥ 2 cells ──► Dragging{source IDs, hover target}
        │ release on valid target ──► revalidate IDs ──► command with explicit IDs
        │ Esc / right-click / terminal resize / overlay opens / source vanishes ──► cancel
```

- **Click acts on release.** Tab pills, session rows and pane headers currently act on press. Deferring to release, or to "no drag happened", means starting a drag never switches away from its own source.
- **Locked to the source.** While dragging, hit-testing uses the currently shown layout (including a peeked tab, §5.4) plus live hover. The source is identified by the IDs captured at press, never by position. Drop targets only include the same host. Cross-host drags show as invalid.
- **Feedback:**
  - A valid target is highlighted with an exact preview of where the pane will land (§5.4).
  - An invalid target shows the status-bar hint `can't drop here: <reason>`.
- **Unchanged:** pane content drags, meaning mouse forwarded to applications (including the release) and Shift-drag selection, keep their current paths. Only header, tab and session presses enter this lifecycle.

### 5.4 Pane header drag: rearrange

**Drop zones on a target pane:**
- **Centre** (the inner 50% × 50%) → swap, via `SwapBlocks { a, b }` with explicit IDs.
- **Otherwise the nearest edge wins**, measured by distance normalised to the pane's width and height. Ties go to the left or right edge. → `session.move_block { block, anchor, direction, side }`.
- **Small targets:** panes narrower than 8 columns or shorter than 4 rows only offer the centre (swap).
- **Preview:** the target half that will receive the pane is shaded, with a label `◂ insert left of bash`.
- Dropping on the source pane cancels.

**Other drop targets:**

| Drop on | Effect | Status |
|---|---|---|
| tab pill, hovered for 400 ms | **peek** at that tab (below), then drop on its panes with the normal zones | available (`move_block` works across windows) |
| tab pill, released directly | `move_block` beside that tab's focused block | available |
| tab-bar `+` | move the pane into a new tab | **blocked on rex**: needs `move_block` to a new window |
| sidebar session, hovered | peek at that session (same mechanism) | **blocked on rex**: needs a cross-session `transfer_block`. Until then hovering the row shows it as invalid and it doesn't open |

**Peeking at another tab during a drag (spring-loading):**
- Hovering a tab pill for 400 ms switches the viewport to that tab, **locally only**. The 400 ms dwell avoids flicker when the pointer just passes over the tab bar.
- `session.focus_window` is not sent. The active window is session state shared by every attached client (`session.rs:1689`), so a drag must not flip it for other users.
- This works because the snapshot already holds every window's layout; only `active_window()` (`state.rs:618`) picks one.
- **What the peek shows:** the tab's real layout with the normal drop zones. Panes whose terminal frames aren't streamed render as labelled placeholders.
- **Where focus ends up:** dropping sends only `move_block`. The server moves focus with the block, and activates the target window, only if the dragged block had focus (`session.rs:2133`). Otherwise the viewport snaps back to the active tab after the drop.
- **Cancelling** (`Esc`, right-click, or releasing outside any target) drops the peek. Nothing is sent to the server.
- **The source tab stays reachable:** hovering it peeks back. If moving the pane would empty the source window, that window closes on drop (server behaviour). The pill gets a `closes` hint while the drag hovers elsewhere.
- **Full tabs:** hovering the pill shows it as an invalid target and it doesn't peek (rule below).

- **Floating layers:** dragging a floating layer's header moves the layer (the current title-bar move, `mouse.rs:267-312`). Floating layers cannot be dropped into the tiling. "Dock Pane" in the menu does that via `move_block`, anchored to the tab's focused tiled block.
- **Full windows are invalid targets.** As implemented, they are marked when hovered (red preview), not dimmed in advance. A tab, or a pane inside it, whose window can't take another block shows as an invalid target, with the hint `can't drop here: tab is full`.
  - The rex API doesn't expose the blocks-per-window limit; the docs only mention it, at `session.rs:2150` and `2426`.
  - Until rex exposes it, tui-rex learns it: when `move_block` or `split` returns `conflict` for window W, it records W's current block count as that host's limit. Windows at or above the limit are then greyed out.
  - The learned limit is discarded on reconnect.
  - Upstream request: report the block and window limits in the server or session info.
- **Server behaviour:** `move_block` closes a window it empties, removes a floating layer it empties, and moves focus with the block (`session.rs:2133`). The UI just follows the next snapshot.
- **While the two rex calls are missing:**
  - The two blocked targets show as invalid during the drag.
  - Moving a single-pane tab to another session works now, via tab transfer (§5.6).
  - The placeholder workaround (create a window, move, close the placeholder shell) is rejected: it starts a real process, and a partial failure leaves a stray shell behind or changes focus.

### 5.5 Separators: resize

- **No change:** both `│` and `─` separators stay, and dragging them resizes via the existing `ratio_from_drag` path.
- **New:** double-clicking a separator resets its split to 0.5.
- **Keyboard:** resizing goes through Resize mode (§3.1).

### 5.6 Tab and session drags

| Drag | Drop | Effect | Server semantics to respect |
|---|---|---|---|
| tab pill | between tabs | reorder | `MoveWindow{before_window_id}` inserts *before* a window. An insertion marker is drawn between pills, and the last slot maps to "after the last" |
| tab pill | sidebar session, same host | transfer | `TransferWindow`. The source session's streams for that window end. Focus follows the tab, as the existing handler does (`host.rs:1862-1900`). If the source session is left with no windows, it remains (server behaviour) |
| session row | between sessions, same host | reorder | `session.move{before_session_id}` changes the order **for every client**, requires attachment and rejects self-targets. An insertion marker is shown and the source row is excluded |
| sidebar border | n/a | sidebar width | existing |

If any of these calls is rejected (conflict or not found), the result is a notice. The next snapshot shows the true state, and tui-rex keeps no optimistic local state.

## 6. Buttons and Chrome

```
┌─ Sessions ───────── + ┬─ [1:agents ●] [2:logs] [3:server] +  ───────────────── ┐
│ ▾ local             + │ claude · working  ◫ ⊟ □ ≡ × │ bash           ◫ ⊟ □ ≡ × │
│   ! tui-rex    blocked   │                             │                          │
│   ◐ rex-rune working  │   ghostty_vt cell grid      ├──────────────────────────┤
│   ✓ dotfiles done     │                             │ cargo test     ◫ ⊟ □ ≡ × │
│ ▸ devbox (tailnet)  + │                             │                          │
│                       │                             │                          │
└───────────────────────┴─────────────────────────────┴──────────────────────────┘
 tui-rex · agents · claude                      Split Right · ctrl+shift+d  ⌘ Commands
```

- **Sidebar:**
  - `+` on each host header (or in the title when there is a single host) → new session on that host.
- **Tab bar:**
  - `+` → new tab.
  - The `PREFIX` and `NAV` chips are removed. `RESIZE`, `COPY`, `ZOOM` and the health chips stay, and now sit in the status bar left of `⌘ Commands`.
- **Status bar:** location on the left, hover hint or notice in the middle, clickable `⌘ Commands` on the right (the only palette button).
- **Active look:** the active session row, active tab and focused pane header share one style (`ACTIVE_STYLE`: bold white on xterm-256 colour 24, #005f87).
- **Implementation:** `PaneSlot.zoom_btn`/`close_btn` become `buttons: Vec<(Rect, HeaderButton)>` plus `title: Rect`. The sidebar and tab-bar buttons follow the `new_tab_btn` pattern, and a `hover` field drives highlights and hints.

## 7. Implementation Plan

| Step | Commit | Depends on |
|---|---|---|
| 0 | **Spikes.** Decoding test fixtures (§3.4) and the shift-recovery fix. Document the rex capabilities (`move_block`, `transfer_window`, `session.move` constraints) as tests against the live M4 test server. **Done:** `tests/key_decoding.rs` and `tests/live_rex_capabilities.rs`. Every assumption in §5 that these tests cover holds | none |
| 1 | **Registry.** Explicit-ID `HostCommand` variants. No behaviour change. **Done** (`src/commands.rs`); config migration moved to step 3, where the keymap lives | 0 |
| 2 | **Palette.** Typed entries, goto merged in, destination picker, Confirm hardening. **Done** (`src/input/palette.rs`). The goto view always types into the query, so the old `b/e/w/d/i/a` letter filters became `Tab` cycling, and the session filter and `←`/`→` section jumps were dropped | 1 |
| 3 | **Keymap defaults.** Legacy guard, `alt+shift+p` fallback, `pane.send_next_key`, `[keys]` migration. **Done** (`src/input/keymap.rs`) | 0, 1 |
| 4 | **Remove modes.** Drop `Prefix` and `Navigate`; Resize is entered from the palette and menus. **Done.** The Help overlay was removed instead of regenerated: the palette's commands view lists every command with its chord. There is no README, so the emulator and tmux notes went into `DESIGN.md` §5 | 2, 3 |
| 5 | **Header buttons and chrome buttons.** Icon sets, folding, hover hints, scrolling flat menus, `pane_headers = "always"`. **Done** (scrolling menus landed in step 2) | 1 |
| 6 | **Drag lifecycle.** Pending, threshold, cancel and revalidation; click-on-release for tabs, sessions and headers. **Done** (`src/input/drag.rs`, `src/input/mouse.rs`) | 5 |
| 7 | **Tab and session drags.** Reorder, transfer and insertion markers. **Done.** Session reorder shades the target row rather than drawing a line marker | 6 |
| 8 | **Pane header drag.** Drop zones, swap, `move_block` within the session, floating layer move, double-click separator reset. **Done**, including tab peeking and the learned block limit. Floating layers keep their existing title-bar move; panes inside floating layers are not draggable | 6 |
| 9 | **Cross-session and new-tab pane moves.** Upstream requests: `move_block` to a new window, `session.transfer_block`, and exposing the block and window limits | rex API, 8 |

Steps 0–4 are the keyboard redesign. Steps 5–8 are the mouse redesign. Step 9 is gated on rex.

## 8. Decisions

- `ctrl+shift+w` closes the **pane**. Closing a tab is available from the palette and the tab menu.
- The default icon set is **Nerd Font**. `unicode` and `ascii` are opt-in.
- Full windows are **invalid drop targets** during a drag, marked on hover (§5.4), using the learned limit until rex exposes it. The learned limit ignores `conflict`s on one-block windows and is dropped as soon as any window exceeds it.
