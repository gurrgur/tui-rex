use crate::rex::wire::{ApcParser, BackgroundImageJob, Chunk, SnapshotBuffer};
use anyhow::Result;
use ghostty_vt::{
    RenderState, Terminal,
    alloc::Allocator,
    fmt::{Format as VtFormat, Formatter, FormatterOptions},
    kitty::graphics::{
        self, DecodePng, DecodedImage, ImageFormat, PlacementIterator, RustPngDecoder,
    },
    render::{CellIterator, CursorVisualStyle, RowIterator},
    screen::{CellWide, Screen, TrackedGridRef},
    search::{Scroll as SearchScroll, Search},
    selection::{FormatOptions as SelectionFormatOptions, Selection},
    style::{RgbColor, Style, StyleColor},
    terminal::{ClipboardWritePolicy, Mode, Point, PointCoordinate, PointSpace, ScrollViewport},
};
use serde_json::Value;
use std::{
    collections::HashMap,
    sync::Arc,
    time::{Duration, Instant},
};

pub const KITTY_IMAGE_LIMIT: u64 = 64 * 1024 * 1024;
pub const SYNC_OUTPUT_HOLD_LIMIT: Duration = Duration::from_secs(1);

#[derive(Default)]
struct BoundedPng(RustPngDecoder);

impl DecodePng for BoundedPng {
    fn decode_png(&mut self, alloc: &Allocator, data: &[u8]) -> Option<DecodedImage> {
        png_allocation_size(data)?;
        self.0.decode_png(alloc, data)
    }
}

fn png_allocation_size(data: &[u8]) -> Option<usize> {
    if data.len() < 24 || &data[..8] != b"\x89PNG\r\n\x1a\n" || &data[12..16] != b"IHDR" {
        return None;
    }
    let width = u32::from_be_bytes(data[16..20].try_into().ok()?);
    let height = u32::from_be_bytes(data[20..24].try_into().ok()?);
    let bytes = u64::from(width)
        .checked_mul(u64::from(height))?
        .checked_mul(4)?;
    (width > 0 && height > 0 && bytes <= KITTY_IMAGE_LIMIT).then_some(bytes as usize)
}

/// Must be called once on every VT thread *before* decoding the first `GHOSTSNP` snapshot.
pub fn install_thread_local_kitty_decoder() -> Result<()> {
    graphics::set_png_decoder(Some(Box::<BoundedPng>::default()))?;
    Ok(())
}

pub fn configure_kitty_limits(terminal: &mut Terminal) -> Result<()> {
    terminal.set_kitty_image_storage_limit(KITTY_IMAGE_LIMIT)?;
    terminal.set_kitty_image_from_file_allowed(false)?;
    terminal.set_kitty_image_temp_directory(None)?;
    terminal.set_kitty_image_from_shared_mem_allowed(false)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CursorShape {
    Block,
    Bar,
    Underline,
    Hollow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CursorInfo {
    pub x: u16,
    pub y: u16,
    pub at_wide_tail: bool,
    pub visible: bool,
    pub blinking: bool,
    pub password_input: bool,
    pub shape: CursorShape,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellWidthKind {
    Narrow,
    Wide,
    SpacerTail,
    SpacerHead,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub text: String,
    pub wide: CellWidthKind,
    pub explicit_fg: bool,
    pub explicit_bg: bool,
    pub fg: u32,
    pub bg: u32,
    pub underline_color: Option<u32>,
    pub bold: bool,
    pub italic: bool,
    pub faint: bool,
    pub strikethrough: bool,
    pub underline: bool,
    pub overline: bool,
}

/// Fully owned, `Send` terminal frame handed from the per-host `LocalSet` VT thread to the
/// dedicated Render OS thread.
#[derive(Clone, Debug, Default)]
pub struct Frame {
    pub cols: u16,
    pub rows: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    pub cells: Vec<Vec<Cell>>,
    pub fg: u32,
    pub bg: u32,
    pub bg_from_program: bool,
    pub reverse_colors: bool,
    pub cursor: Option<CursorInfo>,
    pub mouse_tracking: bool,
    pub alt_screen: bool,
    pub alternate_scroll: bool,
    pub exit_code: Option<i64>,
    /// Lines scrolled back above the live bottom (`0` = pinned at live bottom).
    pub scrollback_offset: u64,
    /// Total scrollback history lines available above the viewport (`0` on alt screen).
    pub scrollback_total: u64,
    /// Monotonic counter incremented whenever `alt_screen` transitions (for Copy mode auto-exit).
    pub screen_epoch: u64,
    /// Per-row selected `(start_x, end_x)` inclusive column range in viewport coordinates.
    pub selection_rows: Vec<Option<(u16, u16)>>,
    /// Active local `ghostty_vt::search::Search` total matches and current match index.
    pub search_total: usize,
    pub search_index: Option<usize>,
    /// Viewport `(x, y)` of the currently selected search match, if visible in the viewport.
    pub search_cursor: Option<(u16, u16)>,
    /// Visible Kitty graphics placements in this pane's viewport.
    pub placements: Vec<FramePlacement>,
    /// `(decoded_images, total_images)` while snapshot Kitty images are still decoding lazily.
    pub images_loading: Option<(usize, usize)>,
}

/// Decoded Kitty image pixel payload shared via `Arc` across frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KittyImageData {
    pub width: u32,
    pub height: u32,
    /// Kitty graphics `f=` format code: `24` (RGB), `32` (RGBA), or `100` (PNG).
    pub format: u8,
    pub pixels: Vec<u8>,
}

/// One visible Kitty graphics placement in viewport coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FramePlacement {
    /// Distinguishes live stream images from background snapshot images and across reconnects.
    pub source_id: u64,
    pub image_id: u32,
    pub placement_id: u32,
    pub image_generation: u64,
    /// Viewport-relative top-left cell (may be negative if scrolled partly off the top).
    pub col: i32,
    pub row: i32,
    /// Rendered grid size in cells.
    pub cols: u32,
    pub rows: u32,
    /// Source crop rectangle in image pixels.
    pub src_x: u32,
    pub src_y: u32,
    pub src_w: u32,
    pub src_h: u32,
    pub z: i32,
    pub image: Arc<KittyImageData>,
}

/// Per-block `!Send` terminal stream state: snapshot decode, live VT feed, APC handling, and
/// mode 2026 (`SYNC_OUTPUT`) hold tracking.
pub struct TerminalStream {
    snapshot: SnapshotBuffer,
    parser: ApcParser,
    stream_nonce: u64,
    terminal: Option<Terminal>,
    pending_bg_job: Option<BackgroundImageJob>,
    bg_placements: Vec<FramePlacement>,
    bg_base_scrollback_total: u64,
    bg_images_loading: Option<(usize, usize)>,
    search: Option<Search>,
    /// Tracked selection anchor pinned to text (not viewport row/col) so selections survive
    /// scrolling, `PgUp`/`Ctrl+u`/`g`, and live output at the bottom of the terminal.
    selection_anchor: Option<TrackedGridRef>,
    search_cursor: Option<(u16, u16)>,
    held_since: Option<Instant>,
    last_alt_screen: Option<bool>,
    pub screen_epoch: u64,
    pub received_bytes: u64,
    pub exit_code: Option<i64>,
    pub last_resize_px: Option<(u32, u32)>,
}

impl TerminalStream {
    pub fn new(nonce: u64) -> Self {
        Self {
            snapshot: SnapshotBuffer::default(),
            parser: ApcParser::new(nonce),
            stream_nonce: nonce,
            terminal: None,
            pending_bg_job: None,
            bg_placements: Vec::new(),
            bg_base_scrollback_total: 0,
            bg_images_loading: None,
            search: None,
            selection_anchor: None,
            search_cursor: None,
            held_since: None,
            last_alt_screen: None,
            screen_epoch: 0,
            received_bytes: 0,
            exit_code: None,
            last_resize_px: None,
        }
    }

    pub fn terminal(&self) -> Option<&Terminal> {
        self.terminal.as_ref()
    }

    pub fn terminal_mut(&mut self) -> Option<&mut Terminal> {
        self.terminal.as_mut()
    }

    pub fn is_ready(&self) -> bool {
        self.terminal.is_some()
    }

    /// Take the pending background image decode job (if the snapshot carried Kitty images).
    pub fn take_background_image_job(&mut self) -> Option<BackgroundImageJob> {
        self.pending_bg_job.take()
    }

    /// Apply progress/placements decoded on the background OS thread.
    pub fn set_background_images(
        &mut self,
        placements: Vec<FramePlacement>,
        loading: Option<(usize, usize)>,
    ) {
        self.bg_placements = placements;
        self.bg_images_loading = loading;
    }

    pub fn image_loading_progress(&self) -> Option<(usize, usize)> {
        self.bg_images_loading
    }

    /// Scroll the local `ghostty_vt` viewport into scrollback (`delta < 0` scrolls up, `> 0` down).
    pub fn scroll_viewport(&mut self, delta: isize) -> bool {
        let Some(terminal) = self.terminal.as_mut() else {
            return false;
        };
        terminal.scroll_viewport(ScrollViewport::Delta(delta));
        true
    }

    pub fn scroll_top(&mut self) -> bool {
        let Some(terminal) = self.terminal.as_mut() else {
            return false;
        };
        terminal.scroll_viewport(ScrollViewport::Top);
        true
    }

    pub fn scroll_bottom(&mut self) -> bool {
        let Some(terminal) = self.terminal.as_mut() else {
            return false;
        };
        terminal.scroll_viewport(ScrollViewport::Bottom);
        true
    }

    /// Jump across OSC 133 semantic prompts (`delta < 0` older, `> 0` newer).
    pub fn scroll_prompt(&mut self, delta: isize) -> bool {
        let Some(terminal) = self.terminal.as_mut() else {
            return false;
        };
        terminal.scroll_viewport(ScrollViewport::DeltaPrompt(delta));
        true
    }

    /// Pin a tracked selection anchor at viewport `(x, y)` so scrolling/new output never drifts
    /// the start of the selection, and install the initial 1-cell (or 1-line) selection.
    pub fn start_tracked_selection(
        &mut self,
        start: (u16, u16),
        linewise: bool,
        rectangular: bool,
    ) -> bool {
        let Some(terminal) = self.terminal.as_ref() else {
            return false;
        };
        let Ok(tracked) = terminal.track_grid_ref(Point::Viewport(PointCoordinate {
            x: start.0,
            y: u32::from(start.1),
        })) else {
            return false;
        };
        self.selection_anchor = Some(tracked);
        self.update_tracked_selection(start, linewise, rectangular)
    }

    /// Extend the active tracked selection anchor to viewport `(x, y)`.
    pub fn update_tracked_selection(
        &mut self,
        end: (u16, u16),
        linewise: bool,
        rectangular: bool,
    ) -> bool {
        let Some(terminal) = self.terminal.as_ref() else {
            return false;
        };
        let Some(anchor_tracked) = self.selection_anchor.as_ref() else {
            return self.set_viewport_selection(end, end, rectangular);
        };
        let Ok(Some(anchor_ref)) = anchor_tracked.snapshot(terminal) else {
            return false;
        };
        if linewise {
            let max_col = terminal.cols().unwrap_or(1).saturating_sub(1);
            let anchor_screen = terminal
                .point_from_grid_ref(&anchor_ref, PointSpace::Screen)
                .ok()
                .flatten();
            let end_ref = match terminal.grid_ref(Point::Viewport(PointCoordinate {
                x: end.0,
                y: u32::from(end.1),
            })) {
                Ok(r) => r,
                Err(_) => return false,
            };
            let end_screen = terminal
                .point_from_grid_ref(&end_ref, PointSpace::Screen)
                .ok()
                .flatten();
            if let (Some(a_pt), Some(e_pt)) = (anchor_screen, end_screen) {
                let top_y = a_pt.y.min(e_pt.y);
                let bot_y = a_pt.y.max(e_pt.y);
                if let (Ok(g1), Ok(g2)) = (
                    terminal.grid_ref(Point::Screen(PointCoordinate { x: 0, y: top_y })),
                    terminal.grid_ref(Point::Screen(PointCoordinate {
                        x: max_col,
                        y: bot_y,
                    })),
                ) {
                    let sel = Selection::new(g1, g2, false);
                    return terminal.set_selection(Some(&sel)).is_ok();
                }
            }
        }
        let Ok(end_ref) = terminal.grid_ref(Point::Viewport(PointCoordinate {
            x: end.0,
            y: u32::from(end.1),
        })) else {
            return false;
        };
        let sel = Selection::new(anchor_ref, end_ref, rectangular);
        terminal.set_selection(Some(&sel)).is_ok()
    }

    /// Set the local terminal selection between two viewport `(x, y)` points.
    pub fn set_viewport_selection(
        &mut self,
        start: (u16, u16),
        end: (u16, u16),
        rectangular: bool,
    ) -> bool {
        let Some(terminal) = self.terminal.as_ref() else {
            return false;
        };
        let Ok(g1) = terminal.grid_ref(Point::Viewport(PointCoordinate {
            x: start.0,
            y: u32::from(start.1),
        })) else {
            return false;
        };
        let Ok(g2) = terminal.grid_ref(Point::Viewport(PointCoordinate {
            x: end.0,
            y: u32::from(end.1),
        })) else {
            return false;
        };
        let sel = Selection::new(g1, g2, rectangular);
        terminal.set_selection(Some(&sel)).is_ok()
    }

    pub fn clear_selection(&mut self) -> bool {
        self.selection_anchor = None;
        self.search_cursor = None;
        let Some(terminal) = self.terminal.as_ref() else {
            return false;
        };
        terminal.set_selection(None).is_ok()
    }

    /// Extract the currently selected text from the local terminal, unwrapping soft wraps and
    /// trimming trailing cell padding (matching `rex-rune` and avoiding broken URLs/commands).
    pub fn format_selection(&self) -> Option<String> {
        let terminal = self.terminal.as_ref()?;
        let bytes = terminal
            .format_selection_alloc(
                SelectionFormatOptions::new()
                    .with_unwrap(true)
                    .with_trim(true),
            )
            .ok()??;
        Some(String::from_utf8_lossy(bytes.as_ref()).into_owned())
    }

    /// Extract plain trimmed text for a single viewport row `y`.
    pub fn format_viewport_line(&self, y: u16) -> Option<String> {
        let terminal = self.terminal.as_ref()?;
        let cols = terminal.cols().ok()?.saturating_sub(1);
        let g1 = terminal
            .grid_ref(Point::Viewport(PointCoordinate {
                x: 0,
                y: u32::from(y),
            }))
            .ok()?;
        let g2 = terminal
            .grid_ref(Point::Viewport(PointCoordinate {
                x: cols,
                y: u32::from(y),
            }))
            .ok()?;
        let sel = Selection::new(g1, g2, false);
        let mut fmt = Formatter::new(
            terminal,
            FormatterOptions::new()
                .with_format(VtFormat::Plain)
                .with_trim(true)
                .with_unwrap(false)
                .with_selection(&sel),
        )
        .ok()?;
        let bytes = fmt.format_alloc().ok()?;
        Some(String::from_utf8_lossy(bytes.as_ref()).into_owned())
    }

    /// Extract plain trimmed text of the visible viewport (fallback when server lacks `area` API 37).
    pub fn format_viewport_screen(&self) -> Option<String> {
        let terminal = self.terminal.as_ref()?;
        let cols = terminal.cols().ok()?.saturating_sub(1);
        let rows = terminal.rows().ok()?.saturating_sub(1);
        let g1 = terminal
            .grid_ref(Point::Viewport(PointCoordinate { x: 0, y: 0 }))
            .ok()?;
        let g2 = terminal
            .grid_ref(Point::Viewport(PointCoordinate {
                x: cols,
                y: u32::from(rows),
            }))
            .ok()?;
        let sel = Selection::new(g1, g2, false);
        let mut fmt = Formatter::new(
            terminal,
            FormatterOptions::new()
                .with_format(VtFormat::Plain)
                .with_trim(true)
                .with_unwrap(true)
                .with_selection(&sel),
        )
        .ok()?;
        let bytes = fmt.format_alloc().ok()?;
        Some(String::from_utf8_lossy(bytes.as_ref()).into_owned())
    }

    /// Extract plain trimmed text of the full screen + scrollback from the local VT buffer,
    /// capped at `max_bytes` so huge scrollbacks never exhaust memory. Returns `(text, truncated)`.
    pub fn format_all_local(&self, max_bytes: usize) -> Option<(String, bool)> {
        let terminal = self.terminal.as_ref()?;
        let mut fmt = Formatter::new(
            terminal,
            FormatterOptions::new()
                .with_format(VtFormat::Plain)
                .with_trim(true)
                .with_unwrap(true),
        )
        .ok()?;
        let bytes = fmt.format_alloc().ok()?;
        let s = String::from_utf8_lossy(bytes.as_ref());
        if s.len() > max_bytes {
            let cut = crate::clipboard::truncate_utf8_bytes(&s, max_bytes).to_owned();
            Some((cut, true))
        } else {
            Some((s.into_owned(), false))
        }
    }

    /// Set or clear a local `ghostty_vt::search::Search` needle and jump to the first match.
    pub fn search_set(&mut self, needle: Option<&str>, backward: bool) -> (usize, Option<usize>) {
        let Some(terminal) = self.terminal.as_ref() else {
            self.search = None;
            self.search_cursor = None;
            return (0, None);
        };
        let cleaned = needle.filter(|s| !s.is_empty());
        if cleaned.is_none() {
            let had_search = self.search.take().is_some();
            self.search_cursor = None;
            // Only clear selection when clearing an active search (never wipe a user's visual selection).
            if had_search && self.selection_anchor.is_none() {
                let _ = terminal.set_selection(None);
            }
            return (0, None);
        }
        if self.search.is_none() {
            match Search::new(terminal) {
                Ok(mut s) => {
                    let _ = s.set_select_scroll(Some(SearchScroll::IfNeeded));
                    self.search = Some(s);
                }
                Err(_) => return (0, None),
            }
        }
        let Some(search) = self.search.as_mut() else {
            return (0, None);
        };
        if search.set_needle(terminal, cleaned).is_err() || search.run(terminal).is_err() {
            return (0, None);
        }
        let _ = if backward {
            search.select_next(terminal)
        } else {
            search.select_prev(terminal)
        };
        self.search_cursor = if let Ok(Some(sel)) = search.selected_match(terminal) {
            let _ = terminal.set_selection(Some(&sel));
            terminal
                .point_from_grid_ref(&sel.start(), PointSpace::Viewport)
                .ok()
                .flatten()
                .map(|pt| (pt.x, pt.y as u16))
        } else {
            let _ = terminal.set_selection(None);
            None
        };
        self.search_stats()
    }

    /// Step the active `ghostty_vt::search::Search` to the next (`older = true`) or previous match.
    pub fn search_step(&mut self, older: bool) -> (usize, Option<usize>) {
        let (Some(terminal), Some(search)) = (self.terminal.as_ref(), self.search.as_mut()) else {
            return (0, None);
        };
        let _ = search.run(terminal);
        let _ = if older {
            search.select_next(terminal)
        } else {
            search.select_prev(terminal)
        };
        self.search_cursor = if let Ok(Some(sel)) = search.selected_match(terminal) {
            let _ = terminal.set_selection(Some(&sel));
            terminal
                .point_from_grid_ref(&sel.start(), PointSpace::Viewport)
                .ok()
                .flatten()
                .map(|pt| (pt.x, pt.y as u16))
        } else {
            None
        };
        self.search_stats()
    }

    pub fn search_stats(&self) -> (usize, Option<usize>) {
        let Some(search) = self.search.as_ref() else {
            return (0, None);
        };
        let total = search.total_matches().unwrap_or(0);
        let idx = search.selected_index().ok().flatten();
        (total, idx)
    }

    /// Update `screen_epoch` whenever the terminal transitions between primary and alternate screens.
    pub fn sync_screen_epoch(&mut self) {
        let Some(terminal) = self.terminal.as_ref() else {
            return;
        };
        if let Ok(screen) = terminal.active_screen() {
            let is_alt = screen == Screen::Alternate;
            if let Some(prev) = self.last_alt_screen
                && prev != is_alt
            {
                self.screen_epoch = self.screen_epoch.saturating_add(1);
                self.search = None;
                self.selection_anchor = None;
                self.search_cursor = None;
                let _ = terminal.set_selection(None);
            }
            self.last_alt_screen = Some(is_alt);
        }
    }

    /// Returns `true` if the pane is currently holding output inside DEC mode 2026 (`SYNC_OUTPUT`)
    /// within the 1-second safety cap. Once the cap expires, clears the mode so the frame draws.
    pub fn render_held(&mut self, now: Instant) -> Result<bool> {
        let Some(terminal) = self.terminal.as_mut() else {
            return Ok(false);
        };
        if !terminal.mode(Mode::SYNC_OUTPUT)? {
            self.held_since = None;
            return Ok(false);
        }
        let since = *self.held_since.get_or_insert(now);
        if now.duration_since(since) < SYNC_OUTPUT_HOLD_LIMIT {
            return Ok(true);
        }
        terminal.set_mode(Mode::SYNC_OUTPUT, false)?;
        self.held_since = None;
        Ok(false)
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Result<()> {
        self.received_bytes = self.received_bytes.saturating_add(bytes.len() as u64);
        let tail;
        let live_bytes = if self.terminal.is_none() {
            let Some((mut terminal, bg_job, rest)) = self.snapshot.push(bytes)? else {
                return Ok(());
            };
            // Post-decode preconditions (must run before feeding any live bytes).
            terminal.set_clipboard_write_policy(ClipboardWritePolicy::Deny);
            terminal.set_size_reports(false);
            configure_kitty_limits(&mut terminal)?;
            drop(terminal.events());
            self.search = None;
            self.selection_anchor = None;
            self.search_cursor = None;
            let new_alt = terminal
                .active_screen()
                .ok()
                .map(|s| s == Screen::Alternate);
            if let (Some(prev), Some(curr)) = (self.last_alt_screen, new_alt)
                && prev != curr
            {
                self.screen_epoch = self.screen_epoch.saturating_add(1);
            }
            self.last_alt_screen = new_alt;
            self.bg_images_loading = bg_job.as_ref().map(|j| (0, j.total_images));
            self.bg_placements.clear();
            self.bg_base_scrollback_total = match terminal.scrollbar() {
                Ok(bar) if bar.total > bar.len => bar.total.saturating_sub(bar.len),
                _ => 0,
            };
            self.pending_bg_job = bg_job;
            self.terminal = Some(terminal);
            tail = rest;
            &tail[..]
        } else {
            bytes
        };

        let terminal = self.terminal.as_mut().expect("terminal installed");
        let parser = &mut self.parser;
        let exit_code = &mut self.exit_code;
        let last_resize_px = &mut self.last_resize_px;
        let last_alt_screen = &mut self.last_alt_screen;
        let screen_epoch = &mut self.screen_epoch;
        let mut screen_changed = false;
        let mut resized = false;

        let res = parser.feed_with(live_bytes, |chunk| {
            let value = match chunk {
                Chunk::Output(output) => {
                    for part in output.chunks(4096) {
                        terminal.vt_write(part);
                        drop(terminal.events());
                        if let Ok(screen) = terminal.active_screen() {
                            let is_alt = screen == Screen::Alternate;
                            if let Some(prev) = *last_alt_screen
                                && prev != is_alt
                            {
                                *screen_epoch = screen_epoch.saturating_add(1);
                                screen_changed = true;
                            }
                            *last_alt_screen = Some(is_alt);
                        }
                    }
                    return Ok(());
                }
                Chunk::Metadata(v) => v,
            };
            if value["type"].as_str() == Some("resize") {
                resized = true;
            }
            apply_apc_metadata(terminal, &value, exit_code, last_resize_px)
        });
        if resized {
            self.bg_placements.clear();
        }
        if screen_changed {
            self.search = None;
            self.selection_anchor = None;
            self.search_cursor = None;
            if let Some(t) = self.terminal.as_ref() {
                let _ = t.set_selection(None);
            }
        }
        res
    }
}

fn apply_apc_metadata(
    terminal: &mut Terminal,
    value: &Value,
    exit_code: &mut Option<i64>,
    last_resize_px: &mut Option<(u32, u32)>,
) -> Result<()> {
    match value["type"].as_str() {
        Some("resize") => {
            // Skip malformed resize metadata instead of killing the terminal stream.
            let Some(cols) = value["cols"]
                .as_u64()
                .filter(|v| (1..=65535).contains(v))
                .map(|v| v as u16)
            else {
                return Ok(());
            };
            let Some(rows) = value["rows"]
                .as_u64()
                .filter(|v| (1..=65535).contains(v))
                .map(|v| v as u16)
            else {
                return Ok(());
            };
            let cw = value["cell_width_px"].as_u64().unwrap_or(0) as u32;
            let ch = value["cell_height_px"].as_u64().unwrap_or(0) as u32;
            if cw > 0 && ch > 0 {
                *last_resize_px = Some((cw, ch));
            }
            let res = terminal.resize(cols, rows, cw, ch);
            drop(terminal.events());
            res?;
        }
        Some("theme") => {
            terminal.set_default_fg_color(parse_hex_color(value["foreground"].as_str()))?;
            terminal.set_default_bg_color(parse_hex_color(value["background"].as_str()))?;
            terminal.set_default_cursor_color(parse_hex_color(value["cursor"].as_str()))?;
            terminal.set_default_color_palette(None)?;
            if let Some(entries) = value["palette"].as_array() {
                let mut palette = terminal.color_palette()?;
                for entry in entries.iter().filter_map(Value::as_str) {
                    if let Some((idx, color)) = entry.split_once('=')
                        && let (Ok(idx), Some(color)) =
                            (idx.parse::<u8>(), parse_hex_color(Some(color)))
                    {
                        palette.0[idx as usize] = color;
                    }
                }
                terminal.set_default_color_palette(Some(palette))?;
            }
        }
        Some("child_exited") => {
            *exit_code = value["exit_code"].as_i64();
        }
        _ => {}
    }
    Ok(())
}

fn parse_hex_color(value: Option<&str>) -> Option<RgbColor> {
    let hex = value?.trim_start_matches('#');
    if hex.len() != 6 {
        return None;
    }
    let n = u32::from_str_radix(hex, 16).ok()?;
    Some(RgbColor {
        r: ((n >> 16) & 0xff) as u8,
        g: ((n >> 8) & 0xff) as u8,
        b: (n & 0xff) as u8,
    })
}

fn rgb_u32(c: RgbColor) -> u32 {
    (u32::from(c.r) << 16) | (u32::from(c.g) << 8) | u32::from(c.b)
}

/// `!Send` extractor turning a `ghostty_vt::Terminal` into an owned, `Send` [`Frame`].
pub struct FrameExtractor {
    state: RenderState,
    rows: RowIterator,
    cells: CellIterator,
    placements: PlacementIterator,
    image_cache: HashMap<(u32, u64), Arc<KittyImageData>>,
}

impl FrameExtractor {
    pub fn new() -> Result<Self> {
        Ok(Self {
            state: RenderState::new()?,
            rows: RowIterator::new()?,
            cells: CellIterator::new()?,
            placements: PlacementIterator::new()?,
            image_cache: HashMap::new(),
        })
    }

    pub fn extract(&mut self, stream: &TerminalStream) -> Result<Option<Frame>> {
        let Some(terminal) = stream.terminal() else {
            return Ok(None);
        };
        let snapshot = self.state.update(terminal)?;
        let colors = snapshot.colors()?;
        let default_bg = terminal.default_bg_color()?;
        let term_bg = terminal.bg_color()?;
        let term_fg = terminal.fg_color()?;
        let reverse_colors = terminal.mode(Mode::REVERSE_COLORS)?;

        let mut base_fg = term_fg.map(rgb_u32).unwrap_or(0xffffff);
        let mut base_bg = term_bg.map(rgb_u32).unwrap_or(0x000000);
        if reverse_colors {
            std::mem::swap(&mut base_fg, &mut base_bg);
        }
        let bg_from_program = !reverse_colors && term_bg.is_some_and(|c| Some(c) != default_bg);

        let cols = snapshot.cols()?;
        let row_count = snapshot.rows()?;
        let cursor = snapshot.cursor()?;
        let cursor_info = cursor.viewport.map(|vp| CursorInfo {
            x: vp.x,
            y: vp.y,
            at_wide_tail: vp.at_wide_tail,
            visible: cursor.visible,
            blinking: cursor.blinking,
            password_input: cursor.password_input,
            shape: match cursor.visual_style {
                CursorVisualStyle::Bar => CursorShape::Bar,
                CursorVisualStyle::Underline => CursorShape::Underline,
                CursorVisualStyle::BlockHollow => CursorShape::Hollow,
                _ => CursorShape::Block,
            },
        });

        let mut out_rows = Vec::with_capacity(usize::from(row_count));
        let mut selection_rows = Vec::with_capacity(usize::from(row_count));
        let mut rows = self.rows.update(&snapshot)?;
        while let Some(row) = rows.next() {
            selection_rows.push(row.selection()?.map(|s| (s.start_x, s.end_x)));
            let mut cells = self.cells.update(row)?;
            let mut line = Vec::with_capacity(usize::from(cols));
            while let Some(cell) = cells.next() {
                let mut text = String::new();
                cell.graphemes_utf8(&mut text)?;
                let style: Style = cell.style()?;
                let explicit_fg = cell.fg_color()?;
                let mut fg = explicit_fg.map(rgb_u32).unwrap_or(base_fg);
                let explicit_bg = cell.bg_color()?;
                let mut bg = explicit_bg.map(rgb_u32).unwrap_or(base_bg);
                if style.inverse {
                    std::mem::swap(&mut fg, &mut bg);
                }
                if style.invisible {
                    text.clear();
                }
                let raw = cell.raw_cell()?;
                let wide = match raw.wide()? {
                    CellWide::Narrow => CellWidthKind::Narrow,
                    CellWide::Wide => CellWidthKind::Wide,
                    CellWide::SpacerTail => CellWidthKind::SpacerTail,
                    CellWide::SpacerHead => CellWidthKind::SpacerHead,
                };
                let underline_color = match style.underline_color {
                    StyleColor::None => None,
                    StyleColor::Palette(idx) => Some(rgb_u32(colors.palette[idx.0 as usize])),
                    StyleColor::Rgb(color) => Some(rgb_u32(color)),
                };
                line.push(Cell {
                    text,
                    wide,
                    explicit_fg: explicit_fg.is_some() || style.inverse,
                    explicit_bg: explicit_bg.is_some() || style.inverse,
                    fg,
                    bg,
                    underline_color,
                    bold: style.bold,
                    italic: style.italic,
                    faint: style.faint,
                    strikethrough: style.strikethrough,
                    underline: style.underline != ghostty_vt::style::Underline::None,
                    overline: style.overline,
                });
            }
            out_rows.push(line);
        }

        let cell_width_px = terminal.width_px()? / u32::from(cols).max(1);
        let cell_height_px = terminal.height_px()? / u32::from(row_count).max(1);
        let mouse_tracking = terminal.is_mouse_tracking()?;
        let alt_screen = terminal.active_screen()? == Screen::Alternate;
        let alternate_scroll = terminal.mode(Mode::ALT_SCROLL)?;
        let (scrollback_offset, scrollback_total) = if alt_screen {
            (0, 0)
        } else {
            match terminal.scrollbar() {
                Ok(bar) if bar.total > bar.len => (
                    bar.total.saturating_sub(bar.offset.saturating_add(bar.len)),
                    bar.total.saturating_sub(bar.len),
                ),
                _ => (0, 0),
            }
        };
        let (search_total, search_index) = stream.search_stats();
        snapshot.clean()?;
        let mut placements = self.extract_placements(terminal, stream.stream_nonce);
        if !alt_screen && !stream.bg_placements.is_empty() {
            let new_lines = scrollback_total.saturating_sub(stream.bg_base_scrollback_total);
            let row_delta = (scrollback_offset as i64).saturating_sub(new_lines as i64);
            let row_delta = row_delta.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
            for p in &stream.bg_placements {
                let mut shifted = p.clone();
                shifted.row = shifted.row.saturating_add(row_delta);
                if shifted.row + shifted.rows as i32 > 0 && shifted.row < i32::from(row_count) {
                    placements.push(shifted);
                }
            }
        }

        Ok(Some(Frame {
            cols,
            rows: row_count,
            cell_width_px,
            cell_height_px,
            cells: out_rows,
            fg: base_fg,
            bg: base_bg,
            bg_from_program,
            reverse_colors,
            cursor: cursor_info,
            mouse_tracking,
            alt_screen,
            alternate_scroll,
            exit_code: stream.exit_code,
            scrollback_offset,
            scrollback_total,
            screen_epoch: stream.screen_epoch,
            selection_rows,
            search_total,
            search_index,
            search_cursor: stream.search_cursor,
            placements,
            images_loading: stream.image_loading_progress(),
        }))
    }

    fn extract_placements(&mut self, terminal: &Terminal, source_id: u64) -> Vec<FramePlacement> {
        extract_placements_with_cache(
            terminal,
            source_id,
            &mut self.placements,
            &mut self.image_cache,
        )
    }
}

/// Extract visible Kitty graphics placements from `terminal`, caching decoded image payloads in
/// `image_cache`. Usable both on the host VT thread and on background snapshot decode threads.
pub fn extract_placements_with_cache(
    terminal: &Terminal,
    source_id: u64,
    placement_iter: &mut PlacementIterator,
    image_cache: &mut HashMap<(u32, u64), Arc<KittyImageData>>,
) -> Vec<FramePlacement> {
    let Ok(graphics) = terminal.kitty_graphics() else {
        return Vec::new();
    };
    let Ok(mut iter) = placement_iter.update(&graphics) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut live_keys = Vec::new();
    while let Some(p) = iter.next() {
        if p.is_virtual().unwrap_or(true) {
            continue;
        }
        let Ok(image_id) = p.image_id() else {
            continue;
        };
        let Some(img) = graphics.image(image_id) else {
            continue;
        };
        let Ok(info) = p.placement_render_info(&img, terminal) else {
            continue;
        };
        if !info.viewport_visible || info.grid_cols == 0 || info.grid_rows == 0 {
            continue;
        }
        let img_gen = img.generation().unwrap_or(0);
        let key = (image_id, img_gen);
        live_keys.push(key);
        let data = if let Some(cached) = image_cache.get(&key) {
            Arc::clone(cached)
        } else {
            let Some(built) = build_kitty_image_data(&img) else {
                continue;
            };
            let arc = Arc::new(built);
            image_cache.insert(key, Arc::clone(&arc));
            arc
        };
        out.push(FramePlacement {
            source_id,
            image_id,
            placement_id: p.placement_id().unwrap_or(0),
            image_generation: img_gen,
            col: info.viewport_col,
            row: info.viewport_row,
            cols: info.grid_cols,
            rows: info.grid_rows,
            src_x: info.source_x,
            src_y: info.source_y,
            src_w: info.source_width,
            src_h: info.source_height,
            z: p.z().unwrap_or(0),
            image: data,
        });
    }
    if image_cache.len() > 64 {
        image_cache.retain(|k, _| live_keys.contains(k));
    }
    out
}

fn build_kitty_image_data(img: &graphics::Image<'_>) -> Option<KittyImageData> {
    let width = img.width().ok()?;
    let height = img.height().ok()?;
    let raw = img.data().ok()?;
    if width == 0 || height == 0 || raw.is_empty() {
        return None;
    }
    let (format, pixels) = match img.format().ok()? {
        ImageFormat::Rgb => (24, raw.to_vec()),
        ImageFormat::Rgba => (32, raw.to_vec()),
        ImageFormat::Png => (100, raw.to_vec()),
        ImageFormat::Gray => {
            let mut rgb = Vec::with_capacity(raw.len() * 3);
            for &g in raw {
                rgb.extend_from_slice(&[g, g, g]);
            }
            (24, rgb)
        }
        ImageFormat::GrayAlpha => {
            let mut rgba = Vec::with_capacity(raw.len() * 2);
            for chunk in raw.chunks_exact(2) {
                rgba.extend_from_slice(&[chunk[0], chunk[0], chunk[0], chunk[1]]);
            }
            (32, rgba)
        }
        _ => return None,
    };
    Some(KittyImageData {
        width,
        height,
        format,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghostty_vt::snapshot;

    fn make_stream_with_output(cols: u16, rows: u16, output: &[u8]) -> TerminalStream {
        install_thread_local_kitty_decoder().unwrap();
        let term = Terminal::new(ghostty_vt::terminal::Options {
            cols,
            rows,
            max_scrollback: 100,
        })
        .unwrap();
        let snap = snapshot::encode(&term).unwrap();
        let mut stream = TerminalStream::new(12345);
        stream.feed(snap.as_ref()).unwrap();
        stream.feed(output).unwrap();
        stream
    }

    #[test]
    fn extracts_ascii_and_wide_cells_and_cursor() {
        let stream = make_stream_with_output(12, 3, "A界B".as_bytes());
        let mut extractor = FrameExtractor::new().unwrap();
        let frame = extractor.extract(&stream).unwrap().unwrap();
        assert_eq!(frame.cols, 12);
        assert_eq!(frame.rows, 3);
        let row0 = &frame.cells[0];
        assert_eq!(row0[0].text, "A");
        assert_eq!(row0[0].wide, CellWidthKind::Narrow);
        assert_eq!(row0[1].text, "界");
        assert_eq!(row0[1].wide, CellWidthKind::Wide);
        assert_eq!(row0[2].wide, CellWidthKind::SpacerTail);
        assert_eq!(row0[3].text, "B");
        assert_eq!(frame.cursor.unwrap().x, 4);
        assert_eq!(frame.cursor.unwrap().y, 0);
        assert!(frame.cursor.unwrap().visible);
    }

    #[test]
    fn sync_output_holds_then_releases_after_cap() {
        let mut stream = make_stream_with_output(10, 3, b"\x1b[?2026hhello");
        let t0 = Instant::now();
        assert!(stream.render_held(t0).unwrap());
        assert!(stream.render_held(t0 + Duration::from_millis(500)).unwrap());
        assert!(!stream.render_held(t0 + Duration::from_secs(2)).unwrap());
        assert!(!stream.render_held(t0 + Duration::from_secs(3)).unwrap());
    }

    #[test]
    fn resize_apc_updates_terminal_dimensions_and_px() {
        let mut stream = make_stream_with_output(10, 3, b"hi");
        stream
            .feed(b"\x1b_rex1;12345;{\"type\":\"resize\",\"cols\":40,\"rows\":12,\"cell_width_px\":9,\"cell_height_px\":18}\x1b\\")
            .unwrap();
        let mut extractor = FrameExtractor::new().unwrap();
        let frame = extractor.extract(&stream).unwrap().unwrap();
        assert_eq!(frame.cols, 40);
        assert_eq!(frame.rows, 12);
        assert_eq!(stream.last_resize_px, Some((9, 18)));
    }

    #[test]
    fn selection_search_scrollback_and_alt_screen_epoch() {
        let mut out = Vec::new();
        for i in 0..10 {
            out.extend_from_slice(format!("line {i} needle\r\n").as_bytes());
        }
        let mut stream = make_stream_with_output(20, 4, &out);
        let mut extractor = FrameExtractor::new().unwrap();

        // Scroll up and confirm scrollback_offset > 0.
        assert!(stream.scroll_viewport(-3));
        let f = extractor.extract(&stream).unwrap().unwrap();
        assert!(f.scrollback_offset > 0);
        assert!(f.scrollback_total > 0);

        // Selection formatting & row highlight (unwrapped & trimmed).
        assert!(stream.start_tracked_selection((0, 0), false, false));
        assert!(stream.update_tracked_selection((5, 0), false, false));
        let sel_text = stream.format_selection().unwrap();
        assert!(sel_text.starts_with("line "));
        assert!(!sel_text.ends_with(' '));
        let f_sel = extractor.extract(&stream).unwrap().unwrap();
        assert!(f_sel.selection_rows[0].is_some());

        // Scrolling up by 2 moves the tracked anchor down from viewport row 0 to row 2:
        // updating to (6, 2) selects on the same line, while (6, 0) spans 3 lines across scroll!
        assert!(stream.scroll_viewport(-2));
        assert!(stream.update_tracked_selection((6, 2), false, false));
        let same_line = stream.format_selection().unwrap();
        assert!(!same_line.contains('\n'));
        assert!(stream.update_tracked_selection((6, 0), false, false));
        let multi_text = stream.format_selection().unwrap();
        assert!(multi_text.contains('\n'));

        // Search finds matches across scrollback.
        let (total, idx) = stream.search_set(Some("needle"), true);
        assert!(total >= 10);
        assert!(idx.is_some());
        let (total2, idx2) = stream.search_step(true);
        assert_eq!(total2, total);
        assert_ne!(idx2, idx);

        // Switching to alt screen increments screen_epoch.
        let epoch0 = stream.screen_epoch;
        stream.feed(b"\x1b[?1049h").unwrap();
        assert_eq!(stream.screen_epoch, epoch0 + 1);
    }
}
