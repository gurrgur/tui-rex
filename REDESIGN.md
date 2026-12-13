# rtui Input Redesign: Prefix-Free, Mouse-First, Discoverable

Status: proposal. Supersedes `DESIGN.md` §5 "Keyboard State Machine" and the prefix-related parts of §4 and §8.

## 1. Goals

- **No prefix key.** Remove `ctrl+b`, the `Prefix` mode, and the one-shot prefix tables entirely.
- **One command palette** (`ctrl+shift+p`, VS Code style) that reaches every action. Trivial actions get direct `ctrl+shift+…` chords, for example `ctrl+shift+t` opens a new tab.
- **Keep and extend herdr-style mouse control.** Right-click menus stay. Panes can be arranged by dragging, including into other tabs and sessions.
- **Discoverable buttons.** Pane headers carry window buttons (split, maximize, menu, move, close). Sidebar and tab bar get `+` buttons. Hovering a button shows what it does and its shortcut.

Non-goals: a general multi-key or chord-sequence keymap, and vim-style modal navigation. Copy mode stays, because it is a real tool and not a prefix.

## 2. Command Registry (the backbone)

New `src/commands.rs` holds a single `Command` enum plus a static table:

```rust
struct CommandSpec {
    id: &'static str,             // "pane.split_right", stable, used in config
    title: &'static str,          // "Split Pane Right"
    category: Category,           // Pane | Tab | Session | View | Host | Copy
    default_keys: &'static [&'static str],
    icon: Option<Icon>,           // shared with header buttons
}
impl Command {
    fn enabled(&self, ctx: &CommandCtx) -> bool; // ctx: HostState + focused/target block
    fn run(&self, ctx: &CommandCtx) -> InputAction;
}
```

Everything that triggers an action goes through this table:
- the palette
- the keymap
- right-click menus
- pane-header buttons and the burger menu
- the Help overlay
- hover hints

This replaces three things:
- the prefix table in `handle_prefix_key`
- `ContextMenuAction`
- the hardcoded Help text

Context menus become lists of `Command`s bound to a target (a block, tab or session). The registry is the only place an action is defined, so no action can be reachable one way but not another.

Commands that need input do not take it directly:
- Rename and new session open the existing `Prompt` overlay.
- Close and destroy go through `Confirm`, as decided by `ui.close_confirm`.

## 3. Keyboard

### 3.1 Modes after the redesign

| Mode | Fate |
|---|---|
| `Terminal` | default. Matches the keymap; everything else goes to the pane |
| `Prefix` | **removed** |
| `Navigate` | **removed**. Its actions become palette commands and mouse actions |
| `Resize` | **removed**. Use mouse drag or the palette commands `pane.resize_*` |
| `Copy` | kept. Entered via `ctrl+shift+space`, the palette, or the burger menu |
| `ContextMenu`, `Help`, `Prompt`, `Confirm`, `RexPrompt` | kept |
| `Goto` | becomes `Palette` (§4) |
| `Drag` (new, internal) | active while a pane or tab drag is in progress (§5.3) |

This is expected to delete about 600–800 LOC from `input/keys.rs`.

### 3.2 Default bindings

All defaults use `ctrl+shift`, which programs inside panes practically never receive.

| Chord | Command |
|---|---|
| `ctrl+shift+p`, `F1` | `palette.commands` |
| `ctrl+shift+g` | `palette.goto` (sessions, tabs and panes) |
| `ctrl+shift+t` | `tab.new` |
| `ctrl+shift+n` | `session.new` |
| `ctrl+shift+w` | `pane.close` |
| `ctrl+shift+d` | `pane.split_right` |
| `ctrl+shift+e` | `pane.split_down` |
| `ctrl+shift+z` | `pane.toggle_zoom` |
| `ctrl+shift+←↑↓→` | `pane.focus_{left,up,down,right}` |
| `ctrl+shift+pgup` / `pgdn` | `tab.prev` / `tab.next` |
| `alt+1` … `alt+9` | `tab.select_{n}` |
| `ctrl+shift+a` | `pane.next_attention` |
| `ctrl+shift+b` | `view.toggle_sidebar` |
| `ctrl+shift+space` | `copy.enter` |
| `ctrl+shift+u` | `pane.undo_close` |
| `ctrl+shift+q` | `host.detach` |

Everything else is palette-only by default: swap, resize, float, minimize, disown, rename, destroy, transfer, retry and focus history.

### 3.3 Config

```toml
[keys]
"tab.new"          = ["ctrl+shift+t"]
"pane.split_right" = ["ctrl+shift+d", "alt+shift+d"]
"host.detach"      = []            # unbind
```

- Each key is a command id and each value is a list of chords.
- Unknown ids are config errors.
- Duplicate chords produce a warning, and the first binding wins.
- The chord grammar is extended beyond `DirectChord`'s single ASCII character:
  - named keys: arrows, `pgup`/`pgdn`, `home`/`end`, `space`, `tab`, `enter`, `f1`–`f12`
  - modifiers: `ctrl`, `alt`, `shift`, `super`
- The old `prefix` key and `prefix+…` entries produce a one-time deprecation warning and are otherwise ignored.

### 3.4 Terminal protocol gotcha

Telling `ctrl+shift+t` apart from `ctrl+t` needs the kitty keyboard protocol. rtui already pushes `DISAMBIGUATE_ESCAPE_CODES` when supported (`ui/thread.rs`). Without kitty support, ctrl+shift chords would steal the plain ctrl chords from programs in the pane, so:

- every chord whose meaning depends on `shift`+`ctrl` is **disabled**
- `F1` and the clickable palette button still work
- the status bar shows a one-time notice: `legacy terminal: ctrl+shift shortcuts off. F1 for commands`

Crossterm may report `Char('T')` + SHIFT or `Char('t')` + SHIFT. The matcher normalizes letter case before comparing, as `match_direct_chord` already does.

## 4. Command Palette

The Goto overlay is extended into a single palette with two views, as in VS Code's `ctrl+p` / `ctrl+shift+p`:

- **`>` commands view**:
  - Every enabled `Command`, plus a dynamic entry for each other tab and session, such as "Move pane to tab 3: logs" and "Move tab to session rtui".
  - Each row shows the icon, title, category and bound chord, aligned to the right. This is how users learn the shortcuts.
- **Goto view** (no `>`): the current Goto entries (blocks across hosts and sessions) together with sessions and tabs.

Behaviour:
- Typing or deleting a leading `>` switches between the two views.
- Fuzzy filtering reuses `filtered_goto_entries` (substring first, then subsequence).
- The most recently used commands come first. This list is kept in memory only.
- Mouse support (wheel, hover, click) reuses the Goto row slots.
- `Enter` runs the selected entry and `Esc` closes the palette.

## 5. Mouse

### 5.1 Pane header (window title bar)

Each tiled and floating pane gets a 1-row header bar:

```
 ✥  claude · working ◐ ▓▓▓░ 62%                    ◫  ⊟  □  ≡  ×
 │  └ label / state / progress (existing)          │  │  │  │  └ close
 │                                                 │  │  │  └─── burger menu
 └ move handle                                     │  │  └────── maximize / restore
                                                   │  └───────── split down
                                                   └──────────── split right
```

| Button | Nerd Font glyph | Unicode fallback | ASCII | Click | Command |
|---|---|---|---|---|---|
| move | `U+F0B2` nf-fa-up_down_left_right | `✥` | `+` | drag: arrange (§5.3). Click: "Move to…" menu | `pane.move` |
| split right | `U+EB56` nf-cod-split_horizontal | `◫` | `\|` | split side by side | `pane.split_right` |
| split down | `U+EB57` nf-cod-split_vertical | `⊟` | `-` | split stacked | `pane.split_down` |
| maximize | `U+EB4C` nf-cod-screen_full / `U+EB4D` nf-cod-screen_normal | `□` / `▣` | `z` | toggle zoom | `pane.toggle_zoom` |
| menu | `U+EB94` nf-cod-menu | `≡` | `=` | open the pane menu (§5.2) | n/a |
| close | `U+EA76` nf-cod-close | `×` | `x` | close (with confirm) | `pane.close` |

- These codepoints were checked against the installed JetBrainsMono Nerd Font Mono.
- The split icons follow VS Code's codicon convention and rex's direction names, where `horizontal` means side by side.

**Icon set:**
- Set with `ui.icons = "nerd" | "unicode" | "ascii"`, default `nerd`.
- A terminal cannot report whether a Nerd Font is installed, so this has to be configured.
- Each glyph is assumed to be 1 cell wide and is followed by a space. Users of proportional `Nerd Font Propo` fonts should choose `unicode`.

**Header behaviour:**
- Hovering highlights the button. The status bar then shows the button's title and chord, for example `Split Right · ctrl+shift+d`.
- Double-clicking the header title toggles zoom, like a window title bar.
- Right-clicking the header opens the pane menu, the same as the burger.
- The focused pane's header uses the accent colour. Unfocused headers are dimmed.

**Narrow panes:** buttons fold into the burger in this order: split down, split right, maximize. `move`, `menu` and `close` stay as long as the header is at least 8 cells wide. Below that only `≡` remains.

**Header visibility:** the default for `ui.pane_headers` changes from `auto` to `always`, so a single pane still shows the split buttons. Without that, a new user has no visible way to split. `auto` and `hidden` remain available. When headers are hidden, the interactions in §5.4 fall back to dividers.

### 5.2 Burger and right-click menus

All menus are generated from the registry and filtered by `enabled()`.

**Pane (burger, header right-click, or content right-click when the pane has no mouse tracking):**
1. Split Right, Split Down, Maximize/Restore. These are shown only when folded out of the header.
2. Float Pane / Dock Pane, Minimize (for floating panes)
3. Swap ▸ (Left/Right/Up/Down, only the directions that have a neighbour)
4. Move to ▸ (New Tab, Tab *n: name*…, Session *name*…)
5. Copy Mode, Yank Visible Screen
6. Disown Pane
7. Undo Close, Close Pane
8. More Commands… (opens the palette filtered to `Pane`)

**Tab pill:** Rename, Move Left/Right, Move to Session ▸, Close, More Commands…

**Session row:** New Tab, Rename, Destroy, More Commands…

**Sidebar empty area or host header:** New Session, Retry Connection (host), Toggle Collapse

**Tab bar empty area:** New Tab, Rename Session

Menus get **one level of submenu** (`▸`), which opens on hover or `→`. This needs a small extension to `draw_context_menu`, because the "Transfer → …" entries currently capped at 4 sessions don't scale.

### 5.3 Arranging panes by dragging (move handle `✥`)

A drag that starts on `✥` enters the internal `Drag` mode. It only begins after the pointer has moved 2 cells; a click without a drag opens the "Move to…" menu.

**Drop targets** (highlighted while hovering, with a ghost label following the pointer):

| Drop on | Effect | API |
|---|---|---|
| another pane, edge quarter (L/R/T/B) | insert beside it on that side | `session.move_block {anchor, direction, side}` |
| another pane, centre | swap | `SwapBlocks` |
| tab pill | move into that tab, beside its focused block | `session.move_block` (works across windows) |
| tab-bar `+` | move into a new tab | `NewWindow`, then `move_block`, then close the placeholder (see caveat) |
| sidebar session (same host) | move to that session | **needs a new rex API** (see caveat) |
| own original position, or `Esc` / right-click | cancel | n/a |

**Floating panes:**
- The floating layer's `✥` moves the layer, which replaces the current title-bar drag.
- Dropping it on a tiled pane's edge zone docks it with `move_block`, which already handles moving across layers.
- **Tiled → floating** goes through the burger's "Float Pane". There is no drag gesture for it, so drop zones stay unambiguous.

**API caveats:**
- `session.move_block` only works within one session. There is no cross-session block move and no "move block into a new window".
- Requested upstream: `session.move_block` should accept a `new_window: true` target, and a cross-session `session.transfer_block` should be added.
- Until those exist:
  - "Move to new tab" uses the non-atomic placeholder sequence above. It is marked best-effort and its partial failure is reported as a notice.
  - "Move to session" for a single pane is disabled, with the hint "move the whole tab instead".
- Whole tabs can already move across sessions (`TransferWindow`).

### 5.4 Resizing without split lines

The pane header doubles as a resize handle. Dragging the title area (not a button) moves the pane's **top-left corner**:
- Vertical motion resizes the border above the pane: the split whose `after` side contains this pane and whose direction is `vertical`.
- Horizontal motion resizes the border to the left: the same rule for `horizontal` splits.
- The axis locks after 2 cells of motion. Holding `alt` frees both axes.
- If there is no border on an axis (a top-row or left-column pane), that axis does nothing.
- It goes through the existing `ratio_from_drag` and `ResizePane` path with the existing one-in-flight-per-border throttling.

Effect on the layout:
- **Horizontal divider lines (`─`) between stacked panes are removed.** The lower pane's header row is the separator, which saves one row per stacked split.
- **Vertical separators (`│`) stay** as 1-column visual separators, because side-by-side content would otherwise run together. They remain draggable, since a pane on the right side of a split can resize via its header but the left neighbour's right edge has no other handle.
- The `┼`/`├` junction glyphs go away. A `│` simply ends at the header row below it.
- With `ui.pane_headers = "hidden"`, both kinds of divider come back unchanged as the fallback.

Double-clicking a separator or header resets its split to a 0.5 ratio.

### 5.5 Other drags

| Drag | Effect | API |
|---|---|---|
| tab pill → tab bar | reorder | `MoveWindow` |
| tab pill → sidebar session | transfer tab | `TransferWindow` |
| sidebar session → sidebar (same host) | reorder sessions | `session.move` |
| sidebar border | resize sidebar | existing |

## 6. Buttons and Chrome

```
┌─ Sessions ─────── [+] ┬─ [1:agents ●] [2:logs] [3:server] [+] ───────────── [≡] ┐
│ ▾ local           [+] │ ✥ claude · working  ◫ ⊟ □ ≡ ×│✥ bash        ◫ ⊟ □ ≡ × │
│   ! rtui    blocked   │                              │                         │
│   ◐ rex-rune working  │   ghostty_vt cell grid       │                         │
│   ✓ dotfiles done     │                              │✥ cargo test  ◫ ⊟ □ ≡ × │
│ ▸ devbox (tailnet)[+] │                              │                         │
│ + New session         │                              │                         │
└───────────────────────┴──────────────────────────────┴─────────────────────────┘
 rtui · agents · claude                       Split Right · ctrl+shift+d   ⌘ Commands
```

- **Sidebar:**
  - `[+]` on each host header creates a session on that host. On a single host it sits in the sidebar title.
  - A `+ New session` row at the bottom does the same.
- **Tab bar:**
  - `+` creates a new tab (existing).
  - `[≡]` at the right edge opens the palette.
  - Mode and health chips stay to the left of `[≡]`. The `PREFIX`, `NAV` and `RESIZE` chips go away.
- **Status bar:**
  - On the left: the location.
  - In the middle: the hover hint or notice.
  - On the right: the clickable `⌘ Commands` (palette).
  - In copy mode it shows `COPY · Esc to exit`.

Implementation: each button is a `Rect` in `ComputedLayout`, plus one branch in `MouseController::handle_press` and a `hover` field for the highlight and hint, following the `new_tab_btn` pattern. `PaneSlot`'s `zoom_btn`/`close_btn` become `buttons: Vec<(Rect, HeaderButton)>`.

## 7. Implementation Plan (one commit each)

1. **Command registry.** Port the context menus and the prefix table onto `Command`, with no behaviour change.
2. **Palette.** Turn Goto into Palette with the `>` commands view, chord hints and MRU ordering.
3. **Keymap.** Chord parser with named keys, the `[keys]` command-id config, ctrl+shift defaults, and the legacy-terminal guard.
4. **Remove modes.** Delete `Prefix`, `Navigate` and `Resize`, and update Help, `DESIGN.md` and the README.
5. **Header buttons.** Icon sets, folding, hover hints, the default `pane_headers = "always"`, and double-click zoom.
6. **Burger menu and submenus.** Pane menu with Swap ▸ and Move to ▸, plus the sidebar and tab-bar `+` and `[≡]` buttons.
7. **Header-drag resize.** Remove horizontal dividers.
8. **Tab drags.** Reorder and transfer to another session, plus session reorder.
9. **Pane drag.** Move handle, drop zones, `move_block` and swap, and floating dock.
10. **Cross-session and new-tab pane moves**, once the rex API exists (or the best-effort fallback for new tab).

Steps 1–6 deliver the keyboard and discoverability redesign by themselves. Steps 7–10 are the drag-to-arrange work and each is independent of the others.

## 8. Open Questions

- Should `ctrl+shift+w` close the pane or the tab? The proposal says pane, since tab close is in the palette and on tab right-click.
- Should `alt+1…9` be the default for tab selection? It conflicts with readline's `alt+digit` argument prefix. The alternative is `ctrl+shift+1…9`, which needs kitty and whose shifted digits are layout-dependent.
- Should the icon set auto-switch to `unicode` when `TERM_PROGRAM`/`TERM` suggests a terminal that rarely ships Nerd Fonts? The proposal says no; keep it explicit.
