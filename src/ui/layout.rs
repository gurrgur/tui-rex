use crate::rex::{
    state::FloatingLayerInfo,
    terminal::{CellWidthKind, Frame},
};
use ratatui::layout::Rect;
use rexrs::api::{Direction as SplitDirection, session::ViewLayoutNode};
use std::collections::HashMap;

pub const MIN_SIDEBAR_WIDTH: u16 = 14;
pub const MAX_SIDEBAR_WIDTH: u16 = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaneHeaderMode {
    Auto,
    Always,
    Hidden,
}

impl PaneHeaderMode {
    pub fn parse(s: &str) -> Self {
        match s {
            "always" => Self::Always,
            "hidden" => Self::Hidden,
            _ => Self::Auto,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChromeLayoutConfig {
    pub sidebar_visible: bool,
    pub sidebar_width: u16,
    pub sidebar_auto_collapse_cols: u16,
    pub pane_headers: PaneHeaderMode,
    /// Reserve a scrollbar lane at each pane's right edge.
    pub pane_scrollbars: bool,
    /// Show only the heading of the sidebar's agents list.
    pub agents_collapsed: bool,
}

/// Window buttons in a pane header, left to right.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderButton {
    SplitRight,
    SplitDown,
    Zoom,
    Close,
}

impl HeaderButton {
    /// Display order, left to right.
    pub const ORDER: [HeaderButton; 4] =
        [Self::SplitRight, Self::SplitDown, Self::Zoom, Self::Close];
    /// Which buttons survive as the header narrows (first = last to go); the right-click pane
    /// menu always has them all.
    const KEEP: [HeaderButton; 4] = [Self::Close, Self::Zoom, Self::SplitRight, Self::SplitDown];
}

/// Cells per header button: the glyph centred between two spaces, so the hover tile is
/// symmetric around it.
pub const HEADER_BUTTON_W: u16 = 3;
/// Title cells kept before buttons fold away.
const HEADER_MIN_TITLE: u16 = 6;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaneSlot {
    pub block_id: String,
    pub outer_rect: Rect,
    pub header_rect: Option<Rect>,
    /// Header area left of the buttons: click focuses, drag moves, double-click zooms.
    pub title_rect: Option<Rect>,
    pub content_rect: Rect,
    pub buttons: Vec<(HeaderButton, Rect)>,
    /// Buttons that would show if the pointer were on this pane.
    pub hidden_buttons: Vec<(HeaderButton, Rect)>,
    /// 1-column lane right of the content, reserved even while there is no scrollback so the
    /// pane width doesn't change when history appears.
    pub scrollbar_rect: Option<Rect>,
}

impl PaneSlot {
    /// Give the scrollbar lane back to the content (alternate screen / non-terminal blocks).
    pub fn reclaim_scrollbar(&mut self) {
        if let Some(sb) = self.scrollbar_rect.take() {
            self.content_rect.width += sb.width;
        }
    }

    /// Give the buttons' space to the title.
    pub fn hide_buttons(&mut self) {
        self.hidden_buttons = std::mem::take(&mut self.buttons);
        self.title_rect = self.header_rect;
    }
}

/// Mouse feedback the render thread draws (hover, drag preview, tab peek).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PointerUi {
    /// Scrollbar lane under the pointer.
    pub hovered_scrollbar: Option<Rect>,
    /// Where the pointer is, at least to the pane and the button or row in it. The renderer works
    /// out what that is on every frame, so it stays right when the layout changes underneath.
    pub position: Option<(u16, u16)>,
    pub drop: Option<DropPreview>,
    /// Window drawn instead of the active one while a pane drag dwells on its tab (client-local).
    pub peek_window: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DropPreview {
    /// Area to shade (drop zone) or a 1-cell insertion marker.
    pub rect: Rect,
    pub marker: bool,
    pub valid: bool,
    /// Status-bar text: what releasing here does, or why it can't.
    pub label: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DividerSlot {
    pub direction: SplitDirection,
    pub before_block_id: String,
    pub after_block_id: String,
    pub split_rect: Rect,
    /// Column x (for Horizontal split) or row y (for Vertical split) of the 1-cell divider line.
    pub line_pos: u16,
    pub span_start: u16,
    pub span_end: u16,
    pub ratio: f64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TabSlot {
    pub window_id: String,
    pub rect: Rect,
    /// The pill's close button, omitted on truncated tabs.
    pub close_btn: Option<Rect>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarHostSlot {
    pub host_id: String,
    pub rect: Rect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarRowSlot {
    pub host_id: String,
    pub session_id: String,
    pub rect: Rect,
}

/// An agent in the sidebar; clicking it jumps to the pane.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SidebarAgentSlot {
    pub host_id: String,
    pub session_id: String,
    pub window_id: String,
    pub block_id: String,
    /// The untruncated row, for the status bar while hovering.
    pub description: String,
    pub rect: Rect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteRowSlot {
    /// `PaletteEntry::key` of the row.
    pub key: String,
    pub rect: Rect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SettingsRowSlot {
    pub setting: crate::settings::Setting,
    pub rect: Rect,
    /// Clickable parts, first match wins; the rest of the row is the label.
    pub controls: Vec<(crate::input::settings::Part, Rect)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextMenuRowSlot {
    pub index: usize,
    pub rect: Rect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MinimizedLayerChipSlot {
    pub layer_id: String,
    pub rect: Rect,
}

/// Geometry of one visible Rex floating layer (API >= 13), rendered as a bordered overlay above
/// tiled panes in back-to-front z-order.
#[derive(Clone, Debug)]
pub struct FloatingLayerSlot {
    pub layer_id: String,
    pub title: String,
    pub outer_rect: Rect,
    pub inner_rect: Rect,
    pub title_bar_rect: Rect,
    pub minimize_btn: Option<Rect>,
    pub resize_handle: Option<Rect>,
    pub bounds: [f64; 4],
    pub panes: Vec<PaneSlot>,
    pub dividers: Vec<DividerSlot>,
}

/// Complete, shared screen geometry consumed by BOTH rendering (`ui/`) and mouse hit-testing
/// (`input/mouse.rs`), guaranteeing pixel/cell-exact agreement between visuals and clicks.
#[derive(Clone, Debug, Default)]
pub struct ComputedLayout {
    pub total: Rect,
    pub sidebar_rect: Option<Rect>,
    pub sidebar_border_x: Option<u16>,
    pub tab_bar_rect: Rect,
    pub new_tab_btn: Option<Rect>,
    /// `+` buttons creating a session (`None` = active host).
    pub new_session_btns: Vec<(Rect, Option<String>)>,
    /// `⌘` buttons opening the command palette.
    pub palette_btns: Vec<Rect>,
    pub viewport_rect: Rect,
    pub status_bar_rect: Rect,
    pub panes: Vec<PaneSlot>,
    pub dividers: Vec<DividerSlot>,
    /// Visible floating layers in back-to-front z-order.
    pub floating_layers: Vec<FloatingLayerSlot>,
    /// Clickable tab-bar chips for minimized floating layers.
    pub minimized_layer_chips: Vec<MinimizedLayerChipSlot>,
    pub tabs: Vec<TabSlot>,
    pub sidebar_hosts: Vec<SidebarHostSlot>,
    pub sidebar_rows: Vec<SidebarRowSlot>,
    /// Heading that collapses / expands the agents list.
    pub agents_header: Option<Rect>,
    pub sidebar_agents: Vec<SidebarAgentSlot>,
    /// `+N more` rows for sidebar entries that don't fit; they open "Go to Pane".
    pub sidebar_more: Vec<Rect>,
    /// Status-bar count of panes needing attention; clicking it jumps to the next one.
    pub attention_btn: Option<Rect>,
    pub palette_rows: Vec<PaletteRowSlot>,
    pub settings_rect: Option<Rect>,
    pub settings_rows: Vec<SettingsRowSlot>,
    /// Status-bar button opening the settings dialog.
    pub settings_btn: Option<Rect>,
    /// Scrollbar of the open palette or settings dialog, when its rows overflow the visible list.
    pub list_scrollbar: Option<ListScrollbarSlot>,
    /// First visible row of the palette / context menu in this frame (fed back to the router so
    /// hovering never re-scrolls the list under the pointer).
    pub overlay_scroll: usize,
    /// Drawn from a peeked tab during a pane drag: pane slots are not the active window's.
    pub peeked: bool,
    /// True when `draw_workspace` actually rendered pane contents (false on disconnect/empty notices).
    pub panes_rendered: bool,
    /// Rendered dialog identity, primary button, and cancel button.
    pub dialog_buttons: Option<(DialogId, Rect, Rect)>,
    pub context_menu_rect: Option<Rect>,
    pub context_menu_rows: Vec<ContextMenuRowSlot>,
}

/// Scrollbar track and row counts of a dialog's list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListScrollbarSlot {
    pub track: Rect,
    pub total_rows: usize,
    pub visible_rows: usize,
}

/// Identify which dialog the last frame's button hitboxes belong to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DialogId {
    Confirm(std::time::Instant),
    Prompt(crate::input::keys::PromptKind),
    Rex(String, String),
}

impl DialogId {
    pub fn from_mode(mode: &crate::input::keys::UiMode) -> Option<Self> {
        use crate::input::keys::UiMode;
        match mode {
            UiMode::Confirm { opened_at, .. } => Some(Self::Confirm(*opened_at)),
            UiMode::Prompt { kind, .. } => Some(Self::Prompt(kind.clone())),
            UiMode::RexPrompt {
                host_id,
                call_id,
                pending: false,
                ..
            } => Some(Self::Rex(host_id.clone(), call_id.clone())),
            _ => None,
        }
    }
}

impl ComputedLayout {
    /// What lights up quietly when the pointer is on `rect`: the sidebar row, tab or pane header
    /// that is, or that has it as a button. `true` for the ones on the tab bar's background.
    pub fn hover_surface(&self, rect: Rect) -> Option<(Rect, bool)> {
        let tab = self
            .tabs
            .iter()
            .find(|t| t.rect == rect || t.close_btn == Some(rect))
            .map(|t| t.rect);
        let floating = self.floating_layers.iter().flat_map(|l| &l.panes);
        let header = || {
            self.panes
                .iter()
                .chain(floating)
                .find(|p| {
                    let mut buttons = p.buttons.iter().chain(&p.hidden_buttons);
                    p.title_rect == Some(rect) || buttons.any(|(_, r)| *r == rect)
                })
                .and_then(|p| p.header_rect)
        };
        let row = self.agents_header == Some(rect)
            || self.sidebar_more.contains(&rect)
            || self.sidebar_agents.iter().any(|a| a.rect == rect)
            || self.sidebar_rows.iter().any(|s| s.rect == rect)
            || self.sidebar_hosts.iter().any(|h| h.rect == rect);
        if row {
            return Some((rect, false));
        }
        tab.or_else(header).map(|r| (r, true))
    }

    /// Whether `rect` is such a row, tab or title itself rather than a button.
    pub fn is_hover_surface(&self, rect: Rect) -> bool {
        self.hover_surface(rect).is_some()
            && !self.tabs.iter().any(|t| t.close_btn == Some(rect))
            && !self
                .floating_layers
                .iter()
                .flat_map(|l| &l.panes)
                .chain(&self.panes)
                .any(|p| p.buttons.iter().any(|(_, r)| *r == rect))
    }

    pub fn pane_for_block(&self, block_id: &str) -> Option<&PaneSlot> {
        for layer in self.floating_layers.iter().rev() {
            if let Some(p) = layer.panes.iter().find(|p| p.block_id == block_id) {
                return Some(p);
            }
        }
        self.panes.iter().find(|p| p.block_id == block_id)
    }

    pub fn pane_at(&self, col: u16, row: u16) -> Option<&PaneSlot> {
        // Check floating layers top-to-bottom first; a floating layer occludes tiled panes behind it.
        for layer in self.floating_layers.iter().rev() {
            if rect_contains(layer.outer_rect, col, row) {
                return layer
                    .panes
                    .iter()
                    .find(|p| rect_contains(p.outer_rect, col, row));
            }
        }
        self.panes
            .iter()
            .find(|p| rect_contains(p.outer_rect, col, row))
    }

    pub fn floating_layer_at(&self, col: u16, row: u16) -> Option<&FloatingLayerSlot> {
        self.floating_layers
            .iter()
            .rev()
            .find(|l| rect_contains(l.outer_rect, col, row))
    }

    pub fn divider_at(&self, col: u16, row: u16) -> Option<&DividerSlot> {
        for layer in self.floating_layers.iter().rev() {
            if rect_contains(layer.outer_rect, col, row) {
                return layer.dividers.iter().find(|d| match d.direction {
                    SplitDirection::Vertical => {
                        row == d.line_pos && col >= d.span_start && col < d.span_end
                    }
                    _ => col == d.line_pos && row >= d.span_start && row < d.span_end,
                });
            }
        }
        self.dividers.iter().find(|d| match d.direction {
            SplitDirection::Vertical => {
                row == d.line_pos && col >= d.span_start && col < d.span_end
            }
            _ => col == d.line_pos && row >= d.span_start && row < d.span_end,
        })
    }

    /// Collect computed `(cols, rows)` content dimensions for every visible pane (tiled + floating).
    pub fn all_pane_viewports(&self) -> HashMap<String, (u16, u16)> {
        let mut rects = HashMap::new();
        for p in &self.panes {
            rects.insert(
                p.block_id.clone(),
                (p.content_rect.width, p.content_rect.height),
            );
        }
        for layer in &self.floating_layers {
            for p in &layer.panes {
                rects.insert(
                    p.block_id.clone(),
                    (p.content_rect.width, p.content_rect.height),
                );
            }
        }
        rects
    }
}

/// Scrollbar thumb `(top row, length)` in `track` for a terminal with `max_offset` lines of history
/// above a `viewport`-row screen, scrolled `offset` lines up from the live bottom (herdr's math).
pub fn scrollbar_thumb(
    max_offset: u64,
    offset: u64,
    viewport: u16,
    track: Rect,
) -> Option<(u16, u16)> {
    if max_offset == 0 || track.height == 0 {
        return None;
    }
    let h = f64::from(track.height);
    let total = max_offset as f64 + f64::from(viewport);
    let len = (f64::from(viewport) * h / total).round().clamp(1.0, h) as u16;
    let max_top = track.height - len;
    let from_top = max_offset.saturating_sub(offset) as f64;
    let top = (from_top * f64::from(max_top) / max_offset as f64)
        .round()
        .clamp(0.0, f64::from(max_top)) as u16;
    Some((track.y + top, len))
}

/// Scroll offset (lines up from the bottom) that puts the thumb's top at `row - grab`.
pub fn scrollbar_offset_at(
    max_offset: u64,
    viewport: u16,
    track: Rect,
    row: u16,
    grab: u16,
) -> u64 {
    let Some((_, len)) = scrollbar_thumb(max_offset, 0, viewport, track) else {
        return 0;
    };
    let max_top = track.height.saturating_sub(len);
    if max_top == 0 {
        return 0;
    }
    let row = row.clamp(track.y, track.y + track.height - 1);
    let top = (row - track.y).saturating_sub(grab).min(max_top);
    let from_top = (f64::from(top) * max_offset as f64 / f64::from(max_top)).round() as u64;
    max_offset.saturating_sub(from_top)
}

/// Scrollbar thumb `(top row, length)` in `track` for a top-down list of `total_rows` items,
/// `visible_rows` visible at a time, scrolled `top_row` items down from the top.
pub fn list_scrollbar_thumb(
    total_rows: usize,
    top_row: usize,
    visible_rows: usize,
    track: Rect,
) -> Option<(u16, u16)> {
    let max_scroll = total_rows.saturating_sub(visible_rows);
    scrollbar_thumb(
        max_scroll as u64,
        max_scroll.saturating_sub(top_row.min(max_scroll)) as u64,
        visible_rows.min(usize::from(u16::MAX)) as u16,
        track,
    )
}

/// Top row index for a top-down list that puts the thumb's top at `row - grab`.
pub fn list_scrollbar_top_at(
    total_rows: usize,
    visible_rows: usize,
    track: Rect,
    row: u16,
    grab: u16,
) -> usize {
    let max_scroll = total_rows.saturating_sub(visible_rows);
    let offset = scrollbar_offset_at(
        max_scroll as u64,
        visible_rows.min(usize::from(u16::MAX)) as u16,
        track,
        row,
        grab,
    );
    max_scroll.saturating_sub(offset as usize)
}

pub fn rect_contains(r: Rect, col: u16, row: u16) -> bool {
    r.width > 0
        && r.height > 0
        && col >= r.x
        && col < r.x.saturating_add(r.width)
        && row >= r.y
        && row < r.y.saturating_add(r.height)
}

/// Compute top-level chrome + tiled pane layout + dividers from a Rex window's tiled layout tree.
pub fn compute_layout(
    total: Rect,
    chrome: ChromeLayoutConfig,
    root: Option<&ViewLayoutNode>,
    zoomed_block_id: Option<&str>,
    fallback_block_id: Option<&str>,
) -> ComputedLayout {
    compute_layout_with_layers(
        total,
        chrome,
        root,
        zoomed_block_id,
        None,
        &[],
        fallback_block_id,
    )
}

/// Full workspace layout including Rex floating layers (API >= 13) and floating-layer zoom.
pub fn compute_layout_with_layers(
    total: Rect,
    chrome: ChromeLayoutConfig,
    root: Option<&ViewLayoutNode>,
    tiled_zoomed_block_id: Option<&str>,
    floating_zoomed_block_id: Option<&str>,
    floating_layers: &[FloatingLayerInfo],
    fallback_block_id: Option<&str>,
) -> ComputedLayout {
    let mut out = ComputedLayout {
        total,
        ..Default::default()
    };
    if total.width == 0 || total.height == 0 {
        return out;
    }

    // Reserve 1-row bottom status bar when height >= 3.
    let (main_area, status_bar_rect) = if total.height >= 3 {
        (
            Rect::new(total.x, total.y, total.width, total.height - 1),
            Rect::new(total.x, total.y + total.height - 1, total.width, 1),
        )
    } else {
        (total, Rect::default())
    };
    out.status_bar_rect = status_bar_rect;

    // Optional collapsible left sidebar (auto-collapses below `sidebar_auto_collapse_cols`).
    let show_sidebar = chrome.sidebar_visible
        && main_area.width >= chrome.sidebar_auto_collapse_cols
        && main_area.width >= MIN_SIDEBAR_WIDTH + 20;

    let right_area = if show_sidebar {
        let max_w = MAX_SIDEBAR_WIDTH.min(main_area.width.saturating_sub(20));
        let sw = chrome.sidebar_width.clamp(MIN_SIDEBAR_WIDTH, max_w);
        out.sidebar_rect = Some(Rect::new(main_area.x, main_area.y, sw, main_area.height));
        let border_x = main_area.x + sw;
        out.sidebar_border_x = Some(border_x);
        Rect::new(
            border_x + 1,
            main_area.y,
            main_area.width.saturating_sub(sw + 1),
            main_area.height,
        )
    } else {
        main_area
    };

    // Reserve 1-row top tab strip inside right_area when height >= 2.
    if right_area.height >= 2 {
        out.tab_bar_rect = Rect::new(right_area.x, right_area.y, right_area.width, 1);
        out.viewport_rect = Rect::new(
            right_area.x,
            right_area.y + 1,
            right_area.width,
            right_area.height - 1,
        );
    } else {
        out.viewport_rect = right_area;
    }

    if out.viewport_rect.width == 0 || out.viewport_rect.height == 0 {
        return out;
    }

    // A zoomed floating block covers the entire viewport in front of every layer.
    if let Some(fzoom) = floating_zoomed_block_id {
        let show_header = should_show_header(chrome.pane_headers, 1, true);
        out.panes.push(build_pane_slot(
            fzoom.to_owned(),
            out.viewport_rect,
            show_header,
            chrome.pane_scrollbars,
        ));
        return out;
    }

    // Tiled layer (full-viewport if zoomed, otherwise split tree).
    if let Some(zoomed) = tiled_zoomed_block_id {
        let show_header = should_show_header(chrome.pane_headers, 1, true);
        out.panes.push(build_pane_slot(
            zoomed.to_owned(),
            out.viewport_rect,
            show_header,
            chrome.pane_scrollbars,
        ));
    } else {
        let mut raw_panes: Vec<(String, Rect)> = Vec::new();
        if let Some(tree) = root {
            layout_node(tree, out.viewport_rect, &mut raw_panes, &mut out.dividers);
        } else if floating_layers.iter().all(|l| l.minimized)
            && let Some(bid) = fallback_block_id
        {
            raw_panes.push((bid.to_owned(), out.viewport_rect));
        }

        let pane_count = raw_panes.len();
        let show_header = should_show_header(chrome.pane_headers, pane_count, false);
        for (block_id, rect) in raw_panes {
            out.panes.push(build_pane_slot(
                block_id,
                rect,
                show_header,
                chrome.pane_scrollbars,
            ));
        }
    }

    // Non-minimized floating layers in back-to-front z-order above the tiled layer.
    let vp = out.viewport_rect;
    for layer in floating_layers {
        if layer.minimized || vp.width < 12 || vp.height < 6 {
            continue;
        }
        let [bx, by, bw, bh] = layer.bounds;
        let w = ((f64::from(vp.width) * bw).round() as u16).clamp(10, vp.width);
        let h = ((f64::from(vp.height) * bh).round() as u16).clamp(5, vp.height);
        let x = vp.x + ((f64::from(vp.width) * bx).round() as u16).min(vp.width.saturating_sub(w));
        let y =
            vp.y + ((f64::from(vp.height) * by).round() as u16).min(vp.height.saturating_sub(h));
        let outer_rect = Rect::new(x, y, w, h);
        let inner_rect = Rect::new(x + 1, y + 1, w.saturating_sub(2), h.saturating_sub(2));
        let title_bar_rect = Rect::new(x, y, w, 1);
        let minimize_btn = (w >= 14).then(|| Rect::new(x + w - 5, y, 3, 1));
        let resize_handle = Some(Rect::new(x + w - 1, y + h - 1, 1, 1));

        let mut raw_panes = Vec::new();
        let mut dividers = Vec::new();
        if let Some(ref tree) = layer.layout_root {
            layout_node(tree, inner_rect, &mut raw_panes, &mut dividers);
        } else if let Some(first_bid) = layer.block_ids.first() {
            raw_panes.push((first_bid.clone(), inner_rect));
        }
        let show_hdr = raw_panes.len() > 1 || chrome.pane_headers == PaneHeaderMode::Always;
        let panes = raw_panes
            .into_iter()
            .map(|(bid, rect)| build_pane_slot(bid, rect, show_hdr, chrome.pane_scrollbars))
            .collect();

        out.floating_layers.push(FloatingLayerSlot {
            layer_id: layer.layer_id.clone(),
            title: layer.title.clone(),
            outer_rect,
            inner_rect,
            title_bar_rect,
            minimize_btn,
            resize_handle,
            bounds: layer.bounds,
            panes,
            dividers,
        });
    }

    out
}

fn should_show_header(mode: PaneHeaderMode, pane_count: usize, zoomed: bool) -> bool {
    match mode {
        PaneHeaderMode::Always => true,
        PaneHeaderMode::Hidden => false,
        PaneHeaderMode::Auto => pane_count > 1 || zoomed,
    }
}

fn build_pane_slot(
    block_id: String,
    outer_rect: Rect,
    show_header: bool,
    scrollbar: bool,
) -> PaneSlot {
    let mut slot = build_pane_slot_inner(block_id, outer_rect, show_header);
    let c = slot.content_rect;
    if scrollbar && c.width > 4 {
        slot.content_rect.width -= 1;
        slot.scrollbar_rect = Some(Rect::new(c.x + c.width - 1, c.y, 1, c.height));
    }
    slot
}

fn build_pane_slot_inner(block_id: String, outer_rect: Rect, show_header: bool) -> PaneSlot {
    if !(show_header && outer_rect.height >= 2) {
        return PaneSlot {
            block_id,
            outer_rect,
            header_rect: None,
            title_rect: None,
            content_rect: outer_rect,
            buttons: Vec::new(),
            hidden_buttons: Vec::new(),
            scrollbar_rect: None,
        };
    }
    let header = Rect::new(outer_rect.x, outer_rect.y, outer_rect.width, 1);
    let content_rect = Rect::new(
        outer_rect.x,
        outer_rect.y + 1,
        outer_rect.width,
        outer_rect.height - 1,
    );
    // Fold buttons into the menu as the header narrows; close stays down to 4 cells.
    let fit = (header.width.saturating_sub(HEADER_MIN_TITLE) / HEADER_BUTTON_W) as usize;
    let count = if header.width >= HEADER_BUTTON_W + 2 {
        fit.clamp(1, 4)
    } else {
        0
    };
    let kept = &HeaderButton::KEEP[..count];
    let shown: Vec<HeaderButton> = HeaderButton::ORDER
        .into_iter()
        .filter(|b| kept.contains(b))
        .collect();
    let buttons_w = shown.len() as u16 * HEADER_BUTTON_W;
    let mut x = header.x + header.width - buttons_w;
    let buttons = shown
        .into_iter()
        .map(|b| {
            let r = Rect::new(x, header.y, HEADER_BUTTON_W, 1);
            x += HEADER_BUTTON_W;
            (b, r)
        })
        .collect();
    PaneSlot {
        block_id,
        outer_rect,
        header_rect: Some(header),
        title_rect: Some(Rect::new(header.x, header.y, header.width - buttons_w, 1)),
        content_rect,
        buttons,
        hidden_buttons: Vec::new(),
        scrollbar_rect: None,
    }
}

fn layout_node(
    node: &ViewLayoutNode,
    area: Rect,
    panes: &mut Vec<(String, Rect)>,
    dividers: &mut Vec<DividerSlot>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if let Some(ref bid) = node.block_id {
        panes.push((bid.clone(), area));
        return;
    }
    let Some(ref split) = node.split else {
        return;
    };
    let (Some(before), Some(after)) = (split.before.as_deref(), split.after.as_deref()) else {
        if let Some(b) = split.before.as_deref() {
            layout_node(b, area, panes, dividers);
        }
        if let Some(a) = split.after.as_deref() {
            layout_node(a, area, panes, dividers);
        }
        return;
    };

    let ratio = split.ratio.clamp(0.05, 0.95);
    match split.direction {
        SplitDirection::Vertical => {
            if area.height < 3 {
                // Too tight for a divider row; give space to `before`.
                layout_node(before, area, panes, dividers);
                return;
            }
            let usable = area.height - 1;
            let top_h = ((f64::from(usable) * ratio).round() as u16)
                .clamp(1, usable.saturating_sub(1).max(1));
            let bot_h = usable.saturating_sub(top_h);
            let div_y = area.y + top_h;
            let before_rect = Rect::new(area.x, area.y, area.width, top_h);
            let after_rect = Rect::new(area.x, div_y + 1, area.width, bot_h);

            if let (Some(b_id), Some(a_id)) = (last_block_id(before), first_block_id(after)) {
                dividers.push(DividerSlot {
                    direction: SplitDirection::Vertical,
                    before_block_id: b_id,
                    after_block_id: a_id,
                    split_rect: area,
                    line_pos: div_y,
                    span_start: area.x,
                    span_end: area.x + area.width,
                    ratio,
                });
            }
            layout_node(before, before_rect, panes, dividers);
            layout_node(after, after_rect, panes, dividers);
        }
        // Horizontal (and any unknown direction per Rex spec: "Draw a direction you don't know as 'horizontal'").
        _ => {
            if area.width < 3 {
                layout_node(before, area, panes, dividers);
                return;
            }
            let usable = area.width - 1;
            let left_w = ((f64::from(usable) * ratio).round() as u16)
                .clamp(1, usable.saturating_sub(1).max(1));
            let right_w = usable.saturating_sub(left_w);
            let div_x = area.x + left_w;
            let before_rect = Rect::new(area.x, area.y, left_w, area.height);
            let after_rect = Rect::new(div_x + 1, area.y, right_w, area.height);

            if let (Some(b_id), Some(a_id)) = (last_block_id(before), first_block_id(after)) {
                dividers.push(DividerSlot {
                    direction: SplitDirection::Horizontal,
                    before_block_id: b_id,
                    after_block_id: a_id,
                    split_rect: area,
                    line_pos: div_x,
                    span_start: area.y,
                    span_end: area.y + area.height,
                    ratio,
                });
            }
            layout_node(before, before_rect, panes, dividers);
            layout_node(after, after_rect, panes, dividers);
        }
    }
}

fn first_block_id(node: &ViewLayoutNode) -> Option<String> {
    if let Some(ref bid) = node.block_id {
        return Some(bid.clone());
    }
    let split = node.split.as_ref()?;
    split
        .before
        .as_deref()
        .and_then(first_block_id)
        .or_else(|| split.after.as_deref().and_then(first_block_id))
}

fn last_block_id(node: &ViewLayoutNode) -> Option<String> {
    if let Some(ref bid) = node.block_id {
        return Some(bid.clone());
    }
    let split = node.split.as_ref()?;
    split
        .after
        .as_deref()
        .and_then(last_block_id)
        .or_else(|| split.before.as_deref().and_then(last_block_id))
}

/// Convert a dragged mouse position on a split divider into a clamped Rex `session.resize_pane`
/// ratio in `(0.05, 0.95)`, accounting for the 1-cell divider column/row.
pub fn ratio_from_drag(divider: &DividerSlot, col: u16, row: u16) -> f64 {
    match divider.direction {
        SplitDirection::Vertical => {
            let usable = divider.split_rect.height.saturating_sub(1).max(2);
            let rel = row
                .saturating_sub(divider.split_rect.y)
                .clamp(1, usable.saturating_sub(1));
            (f64::from(rel) / f64::from(usable)).clamp(0.05, 0.95)
        }
        _ => {
            let usable = divider.split_rect.width.saturating_sub(1).max(2);
            let rel = col
                .saturating_sub(divider.split_rect.x)
                .clamp(1, usable.saturating_sub(1));
            (f64::from(rel) / f64::from(usable)).clamp(0.05, 0.95)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NavDirection {
    Left,
    Right,
    Up,
    Down,
}

/// Find the nearest neighboring pane in `dir` from `focused_id` (focus and swap commands).
pub fn find_neighbor_block(
    panes: &[PaneSlot],
    focused_id: &str,
    dir: NavDirection,
) -> Option<String> {
    let cur = panes.iter().find(|p| p.block_id == focused_id)?;
    let r = cur.outer_rect;
    let cx = f64::from(r.x) + f64::from(r.width) / 2.0;
    let cy = f64::from(r.y) + f64::from(r.height) / 2.0;

    let mut best: Option<(i64, String)> = None;
    for p in panes {
        if p.block_id == focused_id {
            continue;
        }
        let o = p.outer_rect;
        let ox = f64::from(o.x) + f64::from(o.width) / 2.0;
        let oy = f64::from(o.y) + f64::from(o.height) / 2.0;

        let valid = match dir {
            NavDirection::Left => o.x + o.width <= r.x + 1,
            NavDirection::Right => o.x + 1 >= r.x + r.width,
            NavDirection::Up => o.y + o.height <= r.y + 1,
            NavDirection::Down => o.y + 1 >= r.y + r.height,
        };
        if !valid {
            continue;
        }

        // Strongly prefer panes that overlap along the perpendicular axis.
        let (primary, perp_overlap) = match dir {
            NavDirection::Left => (
                (r.x.saturating_sub(o.x + o.width)) as i64,
                ranges_overlap(r.y, r.y + r.height, o.y, o.y + o.height),
            ),
            NavDirection::Right => (
                (o.x.saturating_sub(r.x + r.width)) as i64,
                ranges_overlap(r.y, r.y + r.height, o.y, o.y + o.height),
            ),
            NavDirection::Up => (
                (r.y.saturating_sub(o.y + o.height)) as i64,
                ranges_overlap(r.x, r.x + r.width, o.x, o.x + o.width),
            ),
            NavDirection::Down => (
                (o.y.saturating_sub(r.y + r.height)) as i64,
                ranges_overlap(r.x, r.x + r.width, o.x, o.x + o.width),
            ),
        };
        let dist2 = ((ox - cx).powi(2) + (oy - cy).powi(2)) as i64;
        let penalty = if perp_overlap { 0 } else { 1_000_000 };
        let score = penalty + primary * 10_000 + dist2;
        if best.as_ref().is_none_or(|(s, _)| score < *s) {
            best = Some((score, p.block_id.clone()));
        }
    }
    best.map(|(_, id)| id)
}

fn ranges_overlap(a0: u16, a1: u16, b0: u16, b1: u16) -> bool {
    a0 < b1 && b0 < a1
}

/// Target border resolved for keyboard Resize mode.
#[derive(Clone, Debug, PartialEq)]
pub struct ResizeStepTarget {
    pub direction: SplitDirection,
    pub before_block_id: String,
    pub after_block_id: String,
    pub next_ratio: f64,
}

/// Resolve the deepest split ancestor of `block_id` along `dir`'s axis and step its divider in
/// `dir` by `step` (`0.05` default, `0.01` with Shift), clamped to `[0.05, 0.95]`.
pub fn find_resize_border(
    root: &ViewLayoutNode,
    block_id: &str,
    dir: NavDirection,
    step: f64,
) -> Option<ResizeStepTarget> {
    let want_vertical = matches!(dir, NavDirection::Up | NavDirection::Down);
    let delta = match dir {
        NavDirection::Left | NavDirection::Up => -step.abs(),
        NavDirection::Right | NavDirection::Down => step.abs(),
    };
    let mut deepest: Option<ResizeStepTarget> = None;
    find_resize_border_rec(root, block_id, want_vertical, delta, &mut deepest);
    deepest
}

fn find_resize_border_rec(
    node: &ViewLayoutNode,
    block_id: &str,
    want_vertical: bool,
    delta: f64,
    deepest: &mut Option<ResizeStepTarget>,
) -> bool {
    if node.block_id.as_deref() == Some(block_id) {
        return true;
    }
    let Some(ref split) = node.split else {
        return false;
    };
    let in_before = split
        .before
        .as_deref()
        .is_some_and(|b| find_resize_border_rec(b, block_id, want_vertical, delta, deepest));
    let in_after = !in_before
        && split
            .after
            .as_deref()
            .is_some_and(|a| find_resize_border_rec(a, block_id, want_vertical, delta, deepest));
    if !in_before && !in_after {
        return false;
    }
    // Only record if no deeper matching split was already found in the subtree.
    if deepest.is_none() {
        let is_vertical = matches!(split.direction, SplitDirection::Vertical);
        if is_vertical == want_vertical
            && let (Some(before), Some(after)) = (split.before.as_deref(), split.after.as_deref())
            && let (Some(before_id), Some(after_id)) =
                (last_block_id(before), first_block_id(after))
        {
            let next_ratio =
                (((split.ratio + delta).clamp(0.05, 0.95)) * 10_000.0).round() / 10_000.0;
            // Reject steps that would move backwards (e.g. ratio 0.98 + 0.05 clamped to 0.95) or
            // emit repeated no-op RPCs at the clamp limit.
            let moved_intended = if delta > 0.0 {
                next_ratio > split.ratio + 1e-6
            } else {
                next_ratio < split.ratio - 1e-6
            };
            if moved_intended {
                *deepest = Some(ResizeStepTarget {
                    direction: if is_vertical {
                        SplitDirection::Vertical
                    } else {
                        SplitDirection::Horizontal
                    },
                    before_block_id: before_id,
                    after_block_id: after_id,
                    next_ratio,
                });
            }
        }
    }
    true
}

/// Choose the top source row of a cropped pane viewport so the visible cursor stays inside the
/// viewport near the bottom rather than pinned to row 0.
pub fn crop_row_start(frame: &Frame, vis_rows: usize) -> usize {
    let vis = vis_rows.max(1);
    let bottom = usize::from(frame.rows).saturating_sub(vis);
    match frame.cursor {
        Some(c) if c.visible => usize::from(c.y)
            .saturating_sub(vis.saturating_sub(1))
            .min(bottom),
        _ => bottom,
    }
}

/// Shared `Rect → block-cell` coordinate transform used by BOTH rendering and mouse forwarding.
///
/// - When `clamp` is `false` (new hits: clicks, wheels, hovers), coordinates outside the visible
///   cropped pane region or beyond the server frame's dimensions return `None` (dropped, never
///   clamped).
/// - When `clamp` is `true` (active drags), coordinates clamp cleanly to the visible frame bounds.
/// - Snaps `SpacerTail` cells to the wide-character head cell (`x - 1`).
pub fn pane_cell_at(
    content_rect: Rect,
    frame: &Frame,
    col: u16,
    row: u16,
    clamp: bool,
) -> Option<(u16, u16)> {
    if content_rect.width == 0 || content_rect.height == 0 || frame.cols == 0 || frame.rows == 0 {
        return None;
    }
    let vis_cols = usize::from(content_rect.width).min(usize::from(frame.cols));
    let vis_rows = usize::from(content_rect.height).min(usize::from(frame.rows));
    let row_start = crop_row_start(frame, usize::from(content_rect.height));

    let (rel_x, rel_y) = if clamp {
        let rx = col
            .saturating_sub(content_rect.x)
            .min((vis_cols.saturating_sub(1)) as u16) as usize;
        let ry = row
            .saturating_sub(content_rect.y)
            .min((vis_rows.saturating_sub(1)) as u16) as usize;
        (rx, ry)
    } else {
        if col < content_rect.x || row < content_rect.y {
            return None;
        }
        let rx = usize::from(col - content_rect.x);
        let ry = usize::from(row - content_rect.y);
        if rx >= vis_cols || ry >= vis_rows {
            return None;
        }
        (rx, ry)
    };

    let src_y = (row_start + rel_y).min(usize::from(frame.rows - 1));
    let mut src_x = rel_x.min(usize::from(frame.cols - 1));
    if let Some(cell_row) = frame.cells.get(src_y)
        && let Some(cell) = cell_row.get(src_x)
        && cell.wide == CellWidthKind::SpacerTail
    {
        src_x = src_x.saturating_sub(1);
    }
    Some((src_x as u16, src_y as u16))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrollbar_thumb_tracks_position_and_round_trips() {
        let track = Rect::new(10, 2, 1, 20);
        // 80 lines of history above a 20-row screen: thumb is 1/5 of the track.
        assert_eq!(
            scrollbar_thumb(80, 0, 20, track),
            Some((2 + 16, 4)),
            "live bottom"
        );
        assert_eq!(scrollbar_thumb(80, 80, 20, track), Some((2, 4)), "oldest");
        assert_eq!(
            scrollbar_thumb(0, 0, 20, track),
            None,
            "no history, no thumb"
        );
        for offset in [0, 20, 40, 80] {
            let (top, _) = scrollbar_thumb(80, offset, 20, track).unwrap();
            assert_eq!(scrollbar_offset_at(80, 20, track, top, 0), offset);
        }
        assert_eq!(
            scrollbar_offset_at(80, 20, track, 0, 0),
            80,
            "above the track clamps"
        );
    }

    #[test]
    fn scrollbar_lane_is_reserved_and_reclaimable() {
        let mut slot = build_pane_slot("b".into(), Rect::new(0, 0, 40, 10), true, true);
        assert_eq!(slot.content_rect.width, 39);
        assert_eq!(slot.scrollbar_rect, Some(Rect::new(39, 1, 1, 9)));
        slot.reclaim_scrollbar();
        assert_eq!((slot.content_rect.width, slot.scrollbar_rect), (40, None));
        assert!(
            build_pane_slot("b".into(), Rect::new(0, 0, 4, 10), true, true)
                .scrollbar_rect
                .is_none()
        );
    }

    #[test]
    fn header_buttons_fold_into_menu_as_header_narrows() {
        let shown = |w: u16| -> Vec<HeaderButton> {
            build_pane_slot("b".into(), Rect::new(0, 0, w, 5), true, false)
                .buttons
                .iter()
                .map(|(b, _)| *b)
                .collect()
        };
        use HeaderButton::*;
        assert_eq!(shown(40), vec![SplitRight, SplitDown, Zoom, Close]);
        assert_eq!(shown(15), vec![SplitRight, Zoom, Close]);
        assert_eq!(shown(12), vec![Zoom, Close]);
        assert_eq!(shown(5), vec![Close]);
        assert!(shown(4).is_empty());
        let slot = build_pane_slot("b".into(), Rect::new(5, 2, 40, 5), true, false);
        let last = slot.buttons.last().unwrap().1;
        assert_eq!(
            last.x + last.width,
            45,
            "buttons end at the header's right edge"
        );
        assert_eq!(slot.title_rect.unwrap().width, 40 - 12);
    }
    use crate::rex::terminal::Cell;
    use rexrs::api::session::Split;

    fn leaf(id: &str) -> ViewLayoutNode {
        ViewLayoutNode {
            block_id: Some(id.into()),
            ..Default::default()
        }
    }

    fn split_node(
        direction: SplitDirection,
        ratio: f64,
        before: ViewLayoutNode,
        after: ViewLayoutNode,
    ) -> ViewLayoutNode {
        ViewLayoutNode {
            split: Some(Split {
                split_id: None,
                direction,
                ratio,
                before: Some(Box::new(before)),
                after: Some(Box::new(after)),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn computes_nested_split_geometry_dividers_and_neighbors() {
        let tree = split_node(
            SplitDirection::Horizontal,
            0.5,
            leaf("b1"),
            split_node(SplitDirection::Vertical, 0.5, leaf("b2"), leaf("b3")),
        );
        let chrome = ChromeLayoutConfig {
            sidebar_visible: true,
            sidebar_width: 20,
            sidebar_auto_collapse_cols: 90,
            pane_headers: PaneHeaderMode::Auto,
            pane_scrollbars: false,
            agents_collapsed: false,
        };
        let layout = compute_layout(Rect::new(0, 0, 100, 30), chrome, Some(&tree), None, None);
        assert!(layout.sidebar_rect.is_some());
        assert_eq!(layout.panes.len(), 3);
        assert_eq!(layout.dividers.len(), 2);
        // Pane headers shown in Auto mode because pane_count > 1.
        assert!(layout.panes.iter().all(|p| p.header_rect.is_some()));

        assert_eq!(
            find_neighbor_block(&layout.panes, "b1", NavDirection::Right).as_deref(),
            Some("b2")
        );
        assert_eq!(
            find_neighbor_block(&layout.panes, "b2", NavDirection::Down).as_deref(),
            Some("b3")
        );
        assert_eq!(
            find_neighbor_block(&layout.panes, "b3", NavDirection::Left).as_deref(),
            Some("b1")
        );
    }

    #[test]
    fn auto_collapses_sidebar_on_narrow_terminal_and_handles_zoom() {
        let tree = split_node(SplitDirection::Horizontal, 0.5, leaf("b1"), leaf("b2"));
        let chrome = ChromeLayoutConfig {
            sidebar_visible: true,
            sidebar_width: 24,
            sidebar_auto_collapse_cols: 90,
            pane_headers: PaneHeaderMode::Auto,
            pane_scrollbars: false,
            agents_collapsed: false,
        };
        let narrow = compute_layout(Rect::new(0, 0, 80, 24), chrome, Some(&tree), None, None);
        assert!(narrow.sidebar_rect.is_none());

        let zoomed = compute_layout(
            Rect::new(0, 0, 100, 24),
            chrome,
            Some(&tree),
            Some("b2"),
            None,
        );
        assert_eq!(zoomed.panes.len(), 1);
        assert_eq!(zoomed.panes[0].block_id, "b2");
        assert!(zoomed.dividers.is_empty());
        assert!(zoomed.panes[0].header_rect.is_some());
    }

    #[test]
    fn find_resize_border_resolves_deepest_matching_axis_and_clamps() {
        let tree = split_node(
            SplitDirection::Horizontal,
            0.5,
            leaf("b1"),
            split_node(SplitDirection::Vertical, 0.4, leaf("b2"), leaf("b3")),
        );
        // Horizontal step from b2 adjusts the outer horizontal split (b1 | b2/b3).
        let h = find_resize_border(&tree, "b2", NavDirection::Right, 0.05).unwrap();
        assert_eq!(h.direction, SplitDirection::Horizontal);
        assert_eq!(h.before_block_id, "b1");
        assert_eq!(h.after_block_id, "b2");
        assert!((h.next_ratio - 0.55).abs() < 1e-6);

        // Vertical step from b3 adjusts the inner vertical split (b2 / b3).
        let v = find_resize_border(&tree, "b3", NavDirection::Up, 0.01).unwrap();
        assert_eq!(v.direction, SplitDirection::Vertical);
        assert_eq!(v.before_block_id, "b2");
        assert_eq!(v.after_block_id, "b3");
        assert!((v.next_ratio - 0.39).abs() < 1e-6);

        // b1 has no vertical split ancestor.
        assert!(find_resize_border(&tree, "b1", NavDirection::Down, 0.05).is_none());
    }

    #[test]
    fn pane_cell_at_drops_outside_crop_clamps_drag_and_snaps_wide_tail() {
        let mk = |w: CellWidthKind| Cell {
            text: String::new(),
            wide: w,
            explicit_fg: false,
            explicit_bg: false,
            fg: 0,
            bg: 0,
            underline_color: None,
            bold: false,
            italic: false,
            faint: false,
            strikethrough: false,
            underline: false,
            overline: false,
        };
        let frame = Frame {
            cols: 4,
            rows: 2,
            cell_width_px: 0,
            cell_height_px: 0,
            cells: vec![
                vec![
                    mk(CellWidthKind::Narrow),
                    mk(CellWidthKind::Wide),
                    mk(CellWidthKind::SpacerTail),
                    mk(CellWidthKind::Narrow),
                ],
                vec![mk(CellWidthKind::Narrow); 4],
            ],
            fg: 0,
            bg: 0,
            bg_from_program: false,
            reverse_colors: false,
            cursor: None,
            mouse_tracking: false,
            alt_screen: false,
            alternate_scroll: false,
            exit_code: None,
            scrollback_offset: 0,
            scrollback_total: 0,
            screen_epoch: 0,
            selection_rows: Vec::new(),
            search_total: 0,
            search_index: None,
            search_cursor: None,
            placements: Vec::new(),
            images_loading: None,
        };
        let rect = Rect::new(10, 5, 8, 4); // Larger than 4x2 server frame.
        // Wide tail at col 12 -> snaps to head x=1.
        assert_eq!(pane_cell_at(rect, &frame, 12, 5, false), Some((1, 0)));
        // Outside 4x2 frame -> dropped when clamp=false, clamped when clamp=true.
        assert_eq!(pane_cell_at(rect, &frame, 15, 5, false), None);
        assert_eq!(pane_cell_at(rect, &frame, 15, 8, true), Some((3, 1)));
    }
}
