use crate::{
    rex::{
        host::HostSnapshot,
        terminal::{FramePlacement, KittyImageData},
    },
    ui::{layout::ComputedLayout, tabs::display_width},
};
use base64::Engine as _;
use ratatui::{
    backend::Backend,
    buffer::{Buffer, Cell},
    layout::Rect,
};
use std::{
    collections::{BTreeSet, HashMap, HashSet, VecDeque},
    io::{self, Write},
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_CACHED_IMAGES: usize = 64;
const MAX_SIXEL_CACHE_BYTES: usize = 16 * 1024 * 1024;
/// Only slow links wait this long: the caller has just seen the terminal answer DA1. Giving up
/// early would leave the replies to be read as typed keys. As long as crossterm's own probe.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_PROBE_BYTES: usize = 4096;
const CHUNK_BYTES: usize = 4096;
const MAX_SIXEL_DIM: u32 = 1920;
/// Assumed when the terminal doesn't report its cell size.
const SMALL_CELL_PX: (u16, u16) = (7, 14);

/// What a single startup probe learned about the outer terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TerminalCaps {
    pub kitty: bool,
    pub sixel: bool,
    /// Background colour, which decides between the light and dark theme.
    pub background: Option<(u8, u8, u8)>,
    pub foreground: Option<(u8, u8, u8)>,
    /// Size of a cell in pixels.
    pub cell_px: Option<(u16, u16)>,
}

/// Active image output protocol for the outer terminal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImageProtocol {
    #[default]
    None,
    Kitty,
    Sixel,
}

impl ImageProtocol {
    pub fn resolve(setting: &str, caps: TerminalCaps) -> Self {
        match setting {
            "kitty" => Self::Kitty,
            "sixel" => Self::Sixel,
            "none" => Self::None,
            _ => {
                if caps.kitty {
                    Self::Kitty
                } else if caps.sixel {
                    Self::Sixel
                } else {
                    Self::None
                }
            }
        }
    }
}

/// Ask the outer terminal for its colours (OSC 10 and 11), cell size (`CSI 16 t`), Kitty graphics (`a=q`) and Sixel (DA1 attr
/// `4`) support in a single round-trip. Must be called in raw mode before any stdin reader starts.
pub fn probe_terminal() -> TerminalCaps {
    let mut out = io::stdout();
    // Query Kitty graphics with an arbitrary ID (31337) and follow with DA1 so we learn both
    // Kitty and Sixel (`;4`) support in one round-trip and never hang on unsupported terminals.
    if out
        .write_all(
            b"\x1b]10;?\x1b\\\x1b]11;?\x1b\\\x1b_Gi=31337,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[16t\x1b[c",
        )
        .is_err()
        || out.flush().is_err()
    {
        return TerminalCaps::default();
    }

    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut buf = Vec::with_capacity(128);
    let mut tmp = [0u8; 64];
    let mut caps = TerminalCaps::default();
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            break;
        }
        let mut pfd = libc::pollfd {
            fd: libc::STDIN_FILENO,
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = rem.as_millis().max(1) as libc::c_int;
        let ready = unsafe { libc::poll(&raw mut pfd, 1, timeout_ms) };
        if ready < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if ready == 0 || (pfd.revents & libc::POLLIN) == 0 {
            break;
        }
        let n = unsafe { libc::read(libc::STDIN_FILENO, tmp.as_mut_ptr().cast(), tmp.len()) };
        if n < 0 {
            if io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            break;
        }
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n as usize]);
        if !caps.kitty && buf.windows(14).any(|w| w == b"\x1b_Gi=31337;OK\x1b") {
            caps.kitty = true;
        }
        // Wait for a complete DA1 response (`\x1b[?<digits/;>c`) so it never leaks into the first
        // key read (especially over SSH) and inspect Ps2.. for Sixel (`4`).
        if let Some(params) = find_da1_params(&buf) {
            caps.sixel = da1_reports_sixel(params);
            caps.foreground = find_color(&buf, 10);
            caps.background = find_color(&buf, 11);
            caps.cell_px = find_cell_px(&buf);
            break;
        }
        if buf.len() >= MAX_PROBE_BYTES {
            break;
        }
    }
    caps
}

/// The colour in an OSC 10 or 11 reply: `\x1b]11;rgb:RRRR/GGGG/BBBB`, with 1 to 4 digits per channel.
fn find_color(buf: &[u8], osc: u8) -> Option<(u8, u8, u8)> {
    let text = String::from_utf8_lossy(buf);
    let (_, reply) = text.split_once(&format!("\x1b]{osc};rgb"))?;
    // `rgb:` or `rgba:`
    let (_, reply) = reply.split_once(':')?;
    let reply = reply.split(['\x1b', '\x07']).next()?;
    let mut channels = reply.split('/').map(|digits| {
        let max = 16u32.checked_pow(digits.len() as u32)?.checked_sub(1)?;
        let value = u32::from_str_radix(digits, 16).ok()?;
        (digits.len() <= 4 && max > 0).then(|| (value * 255 / max) as u8)
    });
    Some((channels.next()??, channels.next()??, channels.next()??))
}

/// The cell size in a `CSI 16 t` reply: `\x1b[6;<height>;<width>t`.
fn find_cell_px(buf: &[u8]) -> Option<(u16, u16)> {
    let text = String::from_utf8_lossy(buf);
    let (size, _) = text.split_once("\x1b[6;")?.1.split_once('t')?;
    let (h, w) = size.split_once(';')?;
    let (w, h) = (w.parse().ok()?, h.parse().ok()?);
    (w > 0 && h > 0).then_some((w, h))
}

fn find_da1_params(buf: &[u8]) -> Option<&[u8]> {
    let mut i = 0;
    while i + 3 < buf.len() {
        if &buf[i..i + 3] == b"\x1b[?" {
            let start = i + 3;
            let mut j = start;
            while j < buf.len() && (buf[j].is_ascii_digit() || buf[j] == b';') {
                j += 1;
            }
            if j > start && j < buf.len() && buf[j] == b'c' {
                return Some(&buf[start..j]);
            }
        }
        i += 1;
    }
    None
}

fn da1_reports_sixel(params: &[u8]) -> bool {
    // Ps1 is the conformance class; Sixel (4) only appears in extension attributes Ps2..
    params.split(|&b| b == b';').skip(1).any(|p| p == b"4")
}

type ImageKey = (String, u64, u32, u64);

#[derive(Clone, Debug, PartialEq, Eq)]
struct OuterPlacement {
    key: ImageKey,
    outer_col: u16,
    outer_row: u16,
    cols: u32,
    rows: u32,
    src_x: u32,
    src_y: u32,
    src_w: u32,
    src_h: u32,
    z: i32,
}

type SixelCacheKey = (ImageKey, u32, u32, u32, u32, u32, u32);

/// Manages Kitty or Sixel graphics output on the outer terminal.
pub struct KittyGraphicsRenderer {
    protocol: ImageProtocol,
    next_id: u32,
    uploaded: HashMap<ImageKey, u32>,
    lru: VecDeque<ImageKey>,
    sixel_cache: HashMap<SixelCacheKey, String>,
    sixel_lru: VecDeque<SixelCacheKey>,
    sixel_cache_bytes: usize,
    last_placements: Vec<OuterPlacement>,
    /// Sixel: the cells drawn under `last_placements`.
    last_cells: Vec<(u16, u16, Cell)>,
    /// Sixel: the cell size `last_placements` were scaled for.
    last_cell_px: (u16, u16),
}

impl KittyGraphicsRenderer {
    pub fn new(protocol: ImageProtocol) -> Self {
        Self {
            protocol,
            next_id: 1,
            uploaded: HashMap::new(),
            lru: VecDeque::new(),
            sixel_cache: HashMap::new(),
            sixel_lru: VecDeque::new(),
            sixel_cache_bytes: 0,
            last_placements: Vec::new(),
            last_cells: Vec::new(),
            last_cell_px: (0, 0),
        }
    }

    /// Whether `sync` needs the drawn cells: Sixel images are pixels in the cells themselves.
    pub fn needs_cells(&self, snap: &HostSnapshot) -> bool {
        self.protocol == ImageProtocol::Sixel
            && (!self.last_placements.is_empty()
                || snap.frames.values().any(|f| !f.placements.is_empty()))
    }

    /// Synchronize outer terminal graphics (Kitty or Sixel) with the current rendered frame.
    /// Must be called inside `BSU`/`ESU` after `terminal.draw(...)`; `cells` is what that drew, if
    /// `needs_cells`.
    #[allow(clippy::too_many_arguments)]
    pub fn sync<W: Write + Backend>(
        &mut self,
        out: &mut W,
        cells: Option<&Buffer>,
        snap: &HostSnapshot,
        layout: &ComputedLayout,
        cell_px: Option<(u16, u16)>,
        overlay_active: bool,
        force_clear: bool,
    ) -> io::Result<()> {
        if self.protocol == ImageProtocol::None {
            return Ok(());
        }
        if force_clear {
            if self.protocol == ImageProtocol::Kitty {
                out.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\")?;
            }
            self.uploaded.clear();
            self.lru.clear();
            self.last_placements.clear();
            self.last_cells.clear();
        }

        let mut desired: Vec<(OuterPlacement, Arc<KittyImageData>)> = Vec::new();
        if !overlay_active && !layout.peeked && layout.panes_rendered {
            let occluders: Vec<Rect> = layout
                .floating_layers
                .iter()
                .map(|l| l.outer_rect)
                .collect();
            for pane in &layout.panes {
                if let Some(frame) = snap.frames.get(&pane.block_id) {
                    collect_pane_placements(
                        &pane.block_id,
                        pane.content_rect,
                        &frame.placements,
                        &occluders,
                        &mut desired,
                    );
                }
            }
            for (idx, layer) in layout.floating_layers.iter().enumerate() {
                let upper: Vec<Rect> = layout.floating_layers[idx + 1..]
                    .iter()
                    .map(|l| l.outer_rect)
                    .collect();
                for pane in &layer.panes {
                    if let Some(frame) = snap.frames.get(&pane.block_id) {
                        collect_pane_placements(
                            &pane.block_id,
                            pane.content_rect,
                            &frame.placements,
                            &upper,
                            &mut desired,
                        );
                    }
                }
            }
        }

        let desired_meta: Vec<OuterPlacement> = desired.iter().map(|(p, _)| p.clone()).collect();
        match self.protocol {
            ImageProtocol::None => Ok(()),
            ImageProtocol::Kitty => {
                if desired_meta == self.last_placements {
                    return Ok(());
                }
                // Clear previous placements (lowercase `a` keeps cached image data in the outer terminal).
                if !self.last_placements.is_empty() {
                    out.write_all(b"\x1b_Ga=d,d=a,q=2\x1b\\")?;
                }
                if !desired.is_empty() {
                    let protected: HashSet<ImageKey> =
                        desired.iter().map(|(pl, _)| pl.key.clone()).collect();
                    // Save/restore outer cursor around CUP + `a=p` so `terminal.show_cursor()`
                    // stays on the pane's actual cursor instead of the last image's top-left cell.
                    out.write_all(b"\x1b7")?;
                    for (idx, (pl, img)) in desired.iter().enumerate() {
                        let outer_id = self.ensure_uploaded(out, &pl.key, img, &protected)?;
                        let pid = (idx + 1) as u32;
                        write!(
                            out,
                            "\x1b[{};{}H\x1b_Ga=p,i={outer_id},p={pid},c={},r={},x={},y={},w={},h={},z={},C=1,q=2\x1b\\",
                            pl.outer_row,
                            pl.outer_col,
                            pl.cols,
                            pl.rows,
                            pl.src_x,
                            pl.src_y,
                            pl.src_w,
                            pl.src_h,
                            pl.z,
                        )?;
                    }
                    out.write_all(b"\x1b8")?;
                }
                self.last_placements = desired_meta;
                Ok(())
            }
            ImageProtocol::Sixel => {
                let Some(cells) = cells else {
                    return Ok(());
                };
                desired.sort_by_key(|(pl, _)| pl.z);
                let desired_meta: Vec<_> = desired.iter().map(|(p, _)| p.clone()).collect();
                let under = cells_under(&desired_meta, cells);
                // Too small beats too large: what spills over isn't cleaned up later, and at the
                // bottom it scrolls the screen.
                let cell_px = cell_px
                    .filter(|&(w, h)| w > 0 && h > 0)
                    .unwrap_or(SMALL_CELL_PX);
                if desired_meta == self.last_placements
                    && under == self.last_cells
                    && cell_px == self.last_cell_px
                {
                    // Nothing was drawn over the images, so they are still intact.
                    return Ok(());
                }
                // Drawing over a cell is what removes an image from it. ratatui only draws cells
                // that changed, which leaves the old image in blank ones.
                let stale = cells_under(&self.last_placements, cells);
                // The cursor is already where the focused pane wants it.
                out.write_all(b"\x1b7")?;
                out.draw(stale.iter().map(|(x, y, cell)| (*x, *y, cell)))?;
                let (cw, ch) = (u32::from(cell_px.0), u32::from(cell_px.1));
                for (pl, img) in &desired {
                    let (dst_w, dst_h) = sixel_target_dims(pl.cols, pl.rows, cw, ch);
                    let cache_key = (
                        pl.key.clone(),
                        dst_w,
                        dst_h,
                        pl.src_x,
                        pl.src_y,
                        pl.src_w,
                        pl.src_h,
                    );
                    if let Some(sixel) = self.get_or_encode_sixel(cache_key, img, pl, dst_w, dst_h)
                    {
                        write!(out, "\x1b[{};{}H", pl.outer_row, pl.outer_col)?;
                        out.write_all(sixel.as_bytes())?;
                    }
                }
                out.write_all(b"\x1b8")?;
                self.last_placements = desired_meta;
                self.last_cells = under;
                self.last_cell_px = cell_px;
                Ok(())
            }
        }
    }

    pub fn clear_all<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        if self.protocol == ImageProtocol::Kitty
            && (!self.uploaded.is_empty() || !self.last_placements.is_empty())
        {
            out.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\")?;
            self.uploaded.clear();
            self.lru.clear();
            self.last_placements.clear();
        }
        Ok(())
    }

    fn get_or_encode_sixel(
        &mut self,
        key: SixelCacheKey,
        img: &KittyImageData,
        pl: &OuterPlacement,
        dst_w: u32,
        dst_h: u32,
    ) -> Option<&str> {
        if self.sixel_cache.contains_key(&key) {
            if let Some(pos) = self.sixel_lru.iter().position(|k| k == &key) {
                self.sixel_lru.remove(pos);
                self.sixel_lru.push_back(key.clone());
            }
            return self.sixel_cache.get(&key).map(String::as_str);
        }
        let encoded = encode_sixel(img, pl.src_x, pl.src_y, pl.src_w, pl.src_h, dst_w, dst_h)?;
        let entry_bytes = encoded.len();
        while self.sixel_cache.len() >= MAX_CACHED_IMAGES
            || (self.sixel_cache_bytes + entry_bytes > MAX_SIXEL_CACHE_BYTES
                && !self.sixel_cache.is_empty())
        {
            if let Some(old) = self.sixel_lru.pop_front()
                && let Some(removed) = self.sixel_cache.remove(&old)
            {
                self.sixel_cache_bytes = self.sixel_cache_bytes.saturating_sub(removed.len());
            } else {
                break;
            }
        }
        self.sixel_cache_bytes += entry_bytes;
        self.sixel_lru.push_back(key.clone());
        self.sixel_cache.insert(key.clone(), encoded);
        self.sixel_cache.get(&key).map(String::as_str)
    }

    fn ensure_uploaded<W: Write>(
        &mut self,
        out: &mut W,
        key: &ImageKey,
        img: &KittyImageData,
        protected: &HashSet<ImageKey>,
    ) -> io::Result<u32> {
        if let Some(&id) = self.uploaded.get(key) {
            // Refresh LRU recency on hit.
            if let Some(pos) = self.lru.iter().position(|k| k == key) {
                self.lru.remove(pos);
                self.lru.push_back(key.clone());
            }
            return Ok(id);
        }
        while self.uploaded.len() >= MAX_CACHED_IMAGES {
            let Some(pos) = self.lru.iter().position(|k| !protected.contains(k)) else {
                break;
            };
            if let Some(old_key) = self.lru.remove(pos)
                && let Some(old_id) = self.uploaded.remove(&old_key)
            {
                write!(out, "\x1b_Ga=d,d=I,i={old_id},q=2\x1b\\")?;
            }
        }
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        write_kitty_upload(out, id, img)?;
        self.uploaded.insert(key.clone(), id);
        self.lru.push_back(key.clone());
        Ok(id)
    }
}

/// The drawn cells `placements` cover, each once and in reading order. The second half of a wide
/// character can't be drawn on its own, so the first half stands for it.
fn cells_under(placements: &[OuterPlacement], drawn: &Buffer) -> Vec<(u16, u16, Cell)> {
    let area = *drawn.area();
    let mut covered = BTreeSet::new();
    for pl in placements {
        let rect = Rect::new(
            pl.outer_col.saturating_sub(1),
            pl.outer_row.saturating_sub(1),
            pl.cols.min(u32::from(u16::MAX)) as u16,
            pl.rows.min(u32::from(u16::MAX)) as u16,
        );
        covered.extend(rect.intersection(area).positions().map(|p| (p.y, p.x)));
    }
    let head = |x: u16, y: u16| {
        let tail = x > area.x && display_width(drawn[(x - 1, y)].symbol()) > 1;
        if tail { x - 1 } else { x }
    };
    let heads: BTreeSet<_> = covered.into_iter().map(|(y, x)| (y, head(x, y))).collect();
    heads
        .into_iter()
        .map(|(y, x)| (x, y, drawn[(x, y)].clone()))
        .collect()
}

fn collect_pane_placements(
    block_id: &str,
    content_rect: Rect,
    placements: &[FramePlacement],
    occluders: &[Rect],
    out: &mut Vec<(OuterPlacement, Arc<KittyImageData>)>,
) {
    if content_rect.width == 0 || content_rect.height == 0 {
        return;
    }
    for p in placements {
        if let Some(clipped) = clip_placement(block_id, content_rect, p) {
            let pl_rect = Rect::new(
                clipped.outer_col.saturating_sub(1),
                clipped.outer_row.saturating_sub(1),
                clipped.cols.min(u32::from(u16::MAX)) as u16,
                clipped.rows.min(u32::from(u16::MAX)) as u16,
            );
            if occluders.iter().any(|o| rects_overlap(*o, pl_rect)) {
                continue;
            }
            out.push((clipped, Arc::clone(&p.image)));
        }
    }
}

fn rects_overlap(a: Rect, b: Rect) -> bool {
    a.x < b.x.saturating_add(b.width)
        && b.x < a.x.saturating_add(a.width)
        && a.y < b.y.saturating_add(b.height)
        && b.y < a.y.saturating_add(a.height)
}

fn clip_placement(block_id: &str, content: Rect, p: &FramePlacement) -> Option<OuterPlacement> {
    if p.cols == 0 || p.rows == 0 || p.src_w == 0 || p.src_h == 0 {
        return None;
    }
    let left = p.col.max(0);
    let top = p.row.max(0);
    let right = (p.col + p.cols as i32).min(i32::from(content.width));
    let bottom = (p.row + p.rows as i32).min(i32::from(content.height));
    if left >= right || top >= bottom {
        return None;
    }
    let vis_cols = (right - left) as u32;
    let vis_rows = (bottom - top) as u32;
    let clip_left = (left - p.col) as u32;
    let clip_top = (top - p.row) as u32;

    let src_x = p.src_x + ((u64::from(p.src_w) * u64::from(clip_left)) / u64::from(p.cols)) as u32;
    let src_y = p.src_y + ((u64::from(p.src_h) * u64::from(clip_top)) / u64::from(p.rows)) as u32;
    let src_w = ((u64::from(p.src_w) * u64::from(vis_cols)) / u64::from(p.cols)).max(1) as u32;
    let src_h = ((u64::from(p.src_h) * u64::from(vis_rows)) / u64::from(p.rows)).max(1) as u32;

    Some(OuterPlacement {
        key: (
            block_id.to_owned(),
            p.source_id,
            p.image_id,
            p.image_generation,
        ),
        outer_col: content.x + left as u16 + 1,
        outer_row: content.y + top as u16 + 1,
        cols: vis_cols,
        rows: vis_rows,
        src_x,
        src_y,
        src_w,
        src_h,
        z: p.z,
    })
}

fn write_kitty_upload<W: Write>(out: &mut W, id: u32, img: &KittyImageData) -> io::Result<()> {
    let encoded = base64::engine::general_purpose::STANDARD.encode(&img.pixels);
    let bytes = encoded.as_bytes();
    let total_chunks = bytes.len().div_ceil(CHUNK_BYTES).max(1);
    for (idx, chunk) in bytes.chunks(CHUNK_BYTES).enumerate() {
        let more = u8::from(idx + 1 < total_chunks);
        if idx == 0 {
            if img.format == 100 {
                write!(out, "\x1b_Ga=t,f=100,i={id},q=2,m={more};")?;
            } else {
                write!(
                    out,
                    "\x1b_Ga=t,f={},s={},v={},i={id},q=2,m={more};",
                    img.format, img.width, img.height
                )?;
            }
        } else {
            write!(out, "\x1b_Gm={more},q=2;")?;
        }
        out.write_all(chunk)?;
        out.write_all(b"\x1b\\")?;
    }
    Ok(())
}

/// Compute target Sixel pixel dimensions preserving aspect ratio within `MAX_SIXEL_DIM` and
/// rounding height down to a 6-pixel band multiple so bottom-row placements never overflow and
/// scroll the alternate screen.
fn sixel_target_dims(cols: u32, rows: u32, cw: u32, ch: u32) -> (u32, u32) {
    let mut w = cols.saturating_mul(cw).max(1);
    let mut h = rows.saturating_mul(ch).max(1);
    let max_dim = w.max(h);
    if max_dim > MAX_SIXEL_DIM {
        w = ((u64::from(w) * u64::from(MAX_SIXEL_DIM)) / u64::from(max_dim)).max(1) as u32;
        h = ((u64::from(h) * u64::from(MAX_SIXEL_DIM)) / u64::from(max_dim)).max(1) as u32;
    }
    if h >= 6 {
        h -= h % 6;
    }
    (w, h)
}

/// Convert a cropped region of a decoded Kitty image (RGB/RGBA) into a Sixel DCS string scaled
/// to `dst_w × dst_h` pixels using 2×2 Bayer dithering over a 6×6×6 RGB palette.
pub fn encode_sixel(
    img: &KittyImageData,
    src_x: u32,
    src_y: u32,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Option<String> {
    let bpp: usize = match img.format {
        24 => 3,
        32 => 4,
        _ => return None,
    };
    if img.width == 0 || img.height == 0 || src_w == 0 || src_h == 0 || dst_w == 0 || dst_h == 0 {
        return None;
    }
    let expected = (img.width as usize)
        .checked_mul(img.height as usize)?
        .checked_mul(bpp)?;
    if img.pixels.len() < expected {
        return None;
    }

    let dw = dst_w as usize;
    let dh = dst_h as usize;
    // Quantize scaled pixels into 6x6x6 RGB cube (0..215), with 255 = transparent.
    const BAYER2: [[i16; 2]; 2] = [[-12, 12], [20, -4]];
    let mut indexed = vec![255u8; dw * dh];
    let mut used = [false; 216];
    let max_x = img.width - 1;
    let max_y = img.height - 1;

    for y in 0..dh {
        let sy =
            (src_y + ((y as u64 * u64::from(src_h)) / dst_h as u64) as u32).min(max_y) as usize;
        let row_base = sy * (img.width as usize) * bpp;
        let bayer_row = BAYER2[y & 1];
        for x in 0..dw {
            let sx =
                (src_x + ((x as u64 * u64::from(src_w)) / dst_w as u64) as u32).min(max_x) as usize;
            let off = row_base + sx * bpp;
            if bpp == 4 && img.pixels[off + 3] < 128 {
                continue;
            }
            let d = bayer_row[x & 1];
            let r = ((i16::from(img.pixels[off]) + d).clamp(0, 255) as u16 * 5 + 127) / 255;
            let g = ((i16::from(img.pixels[off + 1]) + d).clamp(0, 255) as u16 * 5 + 127) / 255;
            let b = ((i16::from(img.pixels[off + 2]) + d).clamp(0, 255) as u16 * 5 + 127) / 255;
            let idx = (r * 36 + g * 6 + b) as u8;
            indexed[y * dw + x] = idx;
            used[usize::from(idx)] = true;
        }
    }

    use std::fmt::Write as _;
    let mut out = String::with_capacity(dw * dh / 2 + 256);
    // P2=1 keeps terminal background for unset bits; "1;1;w;h sets 1:1 pixel aspect + raster size.
    let _ = write!(out, "\x1bP0;1;0q\"1;1;{dst_w};{dst_h}");
    for (idx, &is_used) in used.iter().enumerate() {
        if !is_used {
            continue;
        }
        let r_pct = (idx / 36) * 20;
        let g_pct = ((idx / 6) % 6) * 20;
        let b_pct = (idx % 6) * 20;
        let _ = write!(out, "#{idx};2;{r_pct};{g_pct};{b_pct}");
    }

    // Single O(dw * 6) pass per band builds bitmasks for all active colors at once.
    let mut color_slot = [u8::MAX; 216];
    let mut band_colors: Vec<u8> = Vec::with_capacity(32);
    let mut band_masks: Vec<Vec<u8>> = Vec::with_capacity(32);
    let mut band_last: Vec<usize> = Vec::with_capacity(32);
    let num_bands = dh.div_ceil(6);

    for band in 0..num_bands {
        let y0 = band * 6;
        let y1 = (y0 + 6).min(dh);
        band_colors.clear();
        for dy in 0..(y1 - y0) {
            let bit = 1u8 << dy;
            let row = &indexed[(y0 + dy) * dw..(y0 + dy + 1) * dw];
            for (x, &c) in row.iter().enumerate() {
                if c >= 216 {
                    continue;
                }
                let mut slot = color_slot[usize::from(c)];
                if slot == u8::MAX {
                    slot = band_colors.len() as u8;
                    color_slot[usize::from(c)] = slot;
                    band_colors.push(c);
                    let si = usize::from(slot);
                    if si == band_masks.len() {
                        band_masks.push(vec![0u8; dw]);
                        band_last.push(0);
                    } else {
                        band_masks[si].fill(0);
                        band_last[si] = 0;
                    }
                }
                let si = usize::from(slot);
                band_masks[si][x] |= bit;
                if x + 1 > band_last[si] {
                    band_last[si] = x + 1;
                }
            }
        }
        for (si, &color) in band_colors.iter().enumerate() {
            if si > 0 {
                out.push('$');
            }
            let _ = write!(out, "#{color}");
            push_sixel_rle(&mut out, &band_masks[si][..band_last[si]]);
            color_slot[usize::from(color)] = u8::MAX;
        }
        if band + 1 < num_bands {
            out.push('-');
        }
    }
    out.push_str("\x1b\\");
    Some(out)
}

fn push_sixel_rle(out: &mut String, bits: &[u8]) {
    use std::fmt::Write as _;
    let mut i = 0;
    while i < bits.len() {
        let v = bits[i];
        let mut run = 1;
        while i + run < bits.len() && bits[i + run] == v {
            run += 1;
        }
        let ch = char::from(b'?' + v);
        if run >= 4 {
            let _ = write!(out, "!{run}{ch}");
        } else {
            for _ in 0..run {
                out.push(ch);
            }
        }
        i += run;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn da1_sixel_detection_and_protocol_resolution() {
        assert!(da1_reports_sixel(b"62;1;2;4;22"));
        assert_eq!(find_cell_px(b"\x1b[6;20;10t\x1b[?62c"), Some((10, 20)));
        for none in ["\x1b[?62;4c", "\x1b[6;0;0t", "\x1b[6;20t", "\x1b[6;20;10"] {
            assert_eq!(find_cell_px(none.as_bytes()), None, "{none:?}");
        }
        for (reply, want) in [
            (
                "\x1b]11;rgb:1d1d/2020/2121\x1b\\\x1b[?62c",
                Some((0x1d, 0x20, 0x21)),
            ),
            ("\x1b]11;rgb:ff/ff/ff\x07", Some((255, 255, 255))),
            ("\x1b]11;rgba:0000/8000/ffff/ffff\x07", Some((0, 127, 255))),
            ("\x1b]11;rgb:zz/00/00\x07", None),
            ("\x1b]11;rgb:\x07", None),
            ("\x1b[?62;4c", None),
        ] {
            assert_eq!(find_color(reply.as_bytes(), 11), want, "{reply:?}");
        }
        assert!(
            !da1_reports_sixel(b"4;1;2"),
            "Ps1 conformance class is not Sixel attr"
        );
        assert!(!da1_reports_sixel(b"62;1;2;22"));
        assert!(!da1_reports_sixel(b"62;14;24"));

        // Preceding private CSI + stray 'c' must not fool DA1 parser.
        assert_eq!(find_da1_params(b"\x1b[?0uc"), None);
        assert_eq!(
            find_da1_params(b"\x1b[?0u\x1b_Gi=31337;OK\x1b\\\x1b[?62;4;22c"),
            Some(&b"62;4;22"[..])
        );
        assert_eq!(sixel_target_dims(10, 1, 8, 16), (80, 12));
        assert_eq!(sixel_target_dims(300, 100, 10, 10), (1920, 636));

        let both = TerminalCaps {
            kitty: true,
            sixel: true,
            ..Default::default()
        };
        let sixel_only = TerminalCaps {
            kitty: false,
            sixel: true,
            ..Default::default()
        };
        let none = TerminalCaps::default();
        assert_eq!(ImageProtocol::resolve("auto", both), ImageProtocol::Kitty);
        assert_eq!(
            ImageProtocol::resolve("auto", sixel_only),
            ImageProtocol::Sixel
        );
        assert_eq!(ImageProtocol::resolve("auto", none), ImageProtocol::None);
        assert_eq!(ImageProtocol::resolve("sixel", both), ImageProtocol::Sixel);
        assert_eq!(ImageProtocol::resolve("kitty", none), ImageProtocol::Kitty);
        assert_eq!(ImageProtocol::resolve("none", both), ImageProtocol::None);
    }

    #[test]
    fn encode_sixel_produces_valid_rle_dcs_with_transparency() {
        let mut pixels = vec![0u8; 8 * 6 * 4];
        for p in pixels.chunks_exact_mut(4) {
            p.copy_from_slice(&[255, 0, 0, 255]);
        }
        // Make last pixel transparent.
        pixels[47 * 4 + 3] = 0;
        let img = KittyImageData {
            width: 8,
            height: 6,
            format: 32,
            pixels,
        };
        let sixel = encode_sixel(&img, 0, 0, 8, 6, 8, 6).expect("sixel output");
        assert!(sixel.starts_with("\x1bP0;1;0q\"1;1;8;6"), "{sixel}");
        assert!(
            sixel.contains("#180;2;100;0;0"),
            "pure red register: {sixel}"
        );
        assert!(sixel.contains("!7~"), "7 full-height columns RLE: {sixel}");
        assert!(sixel.ends_with("\x1b\\"), "{sixel}");
    }

    #[derive(Clone, Default)]
    struct Output(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

    impl Write for Output {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A screen that knows which cells show image pixels: Sixel output adds them, drawing a
    /// character removes them.
    #[derive(Default)]
    struct SixelScreen {
        cell_px: (u32, u32),
        at: (u16, u16),
        saved: (u16, u16),
        image_cells: BTreeSet<(u16, u16)>,
        images_drawn: usize,
    }

    impl SixelScreen {
        fn feed(&mut self, out: &str) {
            let mut rest = out;
            while let Some(c) = rest.chars().next() {
                if let Some(dcs) = rest.strip_prefix("\x1bP") {
                    let (body, after) = dcs.split_once("\x1b\\").unwrap();
                    let raster = body.split_once("\"1;1;").unwrap().1;
                    let mut size = raster.split(|c: char| !c.is_ascii_digit());
                    let mut cells = |cell: u32| {
                        let px: u32 = size.next().unwrap().parse().unwrap();
                        px.div_ceil(cell) as u16
                    };
                    let (w, h) = (cells(self.cell_px.0), cells(self.cell_px.1));
                    for y in 0..h {
                        self.image_cells
                            .extend((0..w).map(|x| (self.at.0 + x, self.at.1 + y)));
                    }
                    self.images_drawn += 1;
                    rest = after;
                } else if let Some(csi) = rest.strip_prefix("\x1b[") {
                    let end = csi.find(|c: char| c.is_ascii_alphabetic()).unwrap();
                    if &csi[end..=end] == "H" {
                        let (y, x) = csi[..end].split_once(';').unwrap();
                        self.at = (x.parse::<u16>().unwrap() - 1, y.parse::<u16>().unwrap() - 1);
                    }
                    rest = &csi[end + 1..];
                } else if let Some(after) = rest.strip_prefix("\x1b7") {
                    self.saved = self.at;
                    rest = after;
                } else if let Some(after) = rest.strip_prefix("\x1b8") {
                    self.at = self.saved;
                    rest = after;
                } else {
                    for _ in 0..display_width(&c.to_string()) {
                        self.image_cells.remove(&self.at);
                        self.at.0 += 1;
                    }
                    rest = &rest[c.len_utf8()..];
                }
            }
        }
    }

    /// Scrolling moves an image over blank cells and text. Nothing of it may stay behind.
    #[test]
    fn sixel_images_leave_nothing_behind_when_they_move() {
        use ratatui::{Terminal, TerminalOptions, Viewport, backend::CrosstermBackend};
        let area = Rect::new(0, 0, 30, 12);
        let content = Rect::new(5, 1, 25, 10);
        let image = Arc::new(KittyImageData {
            width: 60,
            height: 80,
            format: 24,
            pixels: vec![200; 60 * 80 * 3],
        });
        let snap_at = |row: Option<i32>| {
            let mut snap = HostSnapshot::initial("unix:///tmp/r".into());
            let placements = row
                .map(|row| FramePlacement {
                    source_id: 1,
                    image_id: 7,
                    placement_id: 1,
                    image_generation: 1,
                    col: 2,
                    row,
                    cols: 6,
                    rows: 4,
                    src_x: 0,
                    src_y: 0,
                    src_w: 60,
                    src_h: 80,
                    z: 0,
                    image: Arc::clone(&image),
                })
                .into_iter()
                .collect();
            let frame = crate::rex::terminal::Frame {
                placements,
                ..Default::default()
            };
            snap.frames.insert("b1".into(), Arc::new(frame));
            snap
        };
        let layout = ComputedLayout {
            panes_rendered: true,
            panes: vec![crate::ui::layout::PaneSlot {
                block_id: "b1".into(),
                outer_rect: content,
                header_rect: None,
                title_rect: None,
                content_rect: content,
                buttons: Vec::new(),
                hidden_buttons: Vec::new(),
                scrollbar_rect: None,
            }],
            ..Default::default()
        };

        let output = Output::default();
        let mut term = Terminal::with_options(
            CrosstermBackend::new(output.clone()),
            TerminalOptions {
                viewport: Viewport::Fixed(area),
            },
        )
        .unwrap();
        let mut gfx = KittyGraphicsRenderer::new(ImageProtocol::Sixel);
        let mut screen = SixelScreen {
            cell_px: (10, 20),
            ..Default::default()
        };
        // `text` stands on row 6 of the pane, with a wide character, in the image's way.
        let mut reported = Some((10, 20));
        let mut show =
            |screen: &mut SixelScreen, reported, row: Option<i32>, text: &str, overlay| {
                let cells = term
                    .draw(|f| {
                        f.buffer_mut().set_string(
                            content.x + 1,
                            content.y + 6,
                            text,
                            ratatui::style::Style::default(),
                        );
                        f.set_cursor_position((9, 8));
                    })
                    .unwrap()
                    .buffer
                    .clone();
                gfx.sync(
                    term.backend_mut(),
                    Some(&cells),
                    &snap_at(row),
                    &layout,
                    reported,
                    overlay,
                    false,
                )
                .unwrap();
                let out = output.0.take();
                screen.feed(&String::from_utf8(out).unwrap());
                let visible = row
                    .filter(|_| !overlay)
                    .map_or(0..0, |r| r.max(0)..(r + 4).min(10));
                let want: BTreeSet<_> = visible
                    .flat_map(|y| (2..8).map(move |x| (content.x + x, content.y + y as u16)))
                    .collect();
                assert_eq!(
                    screen.image_cells, want,
                    "image at {row:?}, overlay {overlay}"
                );
                assert_eq!(screen.at, (9, 8), "the cursor stays where the pane put it");
                screen.images_drawn
            };
        // Up through the pane and out at the top, then in from the bottom.
        for row in (-4..=8).rev().chain(-4..=8) {
            show(&mut screen, reported, Some(row), "日 text", false);
        }
        let before = show(&mut screen, reported, Some(3), "日 text", false);
        let mut drawn = |screen: &mut SixelScreen, reported, text| {
            show(screen, reported, Some(3), text, false) - before
        };
        assert_eq!(
            drawn(&mut screen, reported, "日 text"),
            0,
            "unchanged: not sent"
        );
        assert_eq!(drawn(&mut screen, reported, "日 test"), 1, "text under it");
        // The font size changed, but nothing else did.
        screen.cell_px = (12, 24);
        reported = Some((12, 24));
        assert_eq!(drawn(&mut screen, reported, "日 test"), 2, "new cell size");
        show(&mut screen, reported, Some(3), "日 test", true);
        show(&mut screen, reported, Some(3), "日 test", false);
        show(&mut screen, reported, None, "日 test", false);
        // A small font in a terminal that doesn't say so: nothing spills over.
        screen.cell_px = (7, 14);
        for row in (-4..=8).rev() {
            show(&mut screen, None, Some(row), "日 text", false);
        }
    }

    #[test]
    fn clip_placement_crops_scrolled_top_proportionally() {
        let img = Arc::new(KittyImageData {
            width: 100,
            height: 200,
            format: 32,
            pixels: vec![0; 100 * 200 * 4],
        });
        let p = FramePlacement {
            source_id: 1,
            image_id: 7,
            placement_id: 1,
            image_generation: 2,
            col: 2,
            row: -5,
            cols: 10,
            rows: 10,
            src_x: 0,
            src_y: 0,
            src_w: 100,
            src_h: 200,
            z: 0,
            image: img,
        };
        let content = Rect::new(20, 3, 40, 20);
        let clipped = clip_placement("b1", content, &p).expect("visible bottom half");
        assert_eq!(clipped.outer_col, 23);
        assert_eq!(clipped.outer_row, 4);
        assert_eq!(clipped.cols, 10);
        assert_eq!(clipped.rows, 5);
        assert_eq!(
            (clipped.src_x, clipped.src_y, clipped.src_w, clipped.src_h),
            (0, 100, 100, 100)
        );
    }

    #[test]
    fn kitty_upload_chunks_large_payloads() {
        let img = KittyImageData {
            width: 64,
            height: 64,
            format: 24,
            pixels: vec![42; 64 * 64 * 3],
        };
        let mut buf = Vec::new();
        write_kitty_upload(&mut buf, 5, &img).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert!(s.starts_with("\x1b_Ga=t,f=24,s=64,v=64,i=5,q=2,m=1;"));
        assert!(s.contains("\x1b\\\x1b_Gm=0,q=2;"));
        assert!(s.ends_with("\x1b\\"));
    }
}
