use crate::{
    rex::{
        host::HostSnapshot,
        terminal::{FramePlacement, KittyImageData},
    },
    ui::layout::ComputedLayout,
};
use base64::Engine as _;
use ratatui::layout::Rect;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{self, Write},
    sync::Arc,
    time::{Duration, Instant},
};

const MAX_CACHED_IMAGES: usize = 64;
const CHUNK_BYTES: usize = 4096;

/// Probe whether the outer terminal supports the Kitty graphics protocol using the standard
/// 1×1 query (`a=q`) followed by DA1 (`\x1b[c`). Must be called while the outer terminal is in
/// raw mode and before any reader thread starts consuming stdin.
#[cfg(unix)]
pub fn probe_kitty_graphics() -> bool {
    let mut out = io::stdout();
    // Query with an arbitrary ID (31337) and follow with DA1 so unsupported terminals still reply
    // promptly instead of waiting for the full timeout.
    if out
        .write_all(b"\x1b_Gi=31337,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c")
        .is_err()
        || out.flush().is_err()
    {
        return false;
    }

    let deadline = Instant::now() + Duration::from_millis(150);
    let mut buf = Vec::with_capacity(128);
    let mut tmp = [0u8; 64];
    let mut saw_kitty_ok = false;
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
        let timeout_ms = rem.as_millis().min(150) as libc::c_int;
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
        if !saw_kitty_ok && buf.windows(14).any(|w| w == b"\x1b_Gi=31337;OK\x1b") {
            saw_kitty_ok = true;
        }
        // Wait for the trailing DA1 response (`\x1b[?...c`) so it never leaks into the first key
        // read (especially over high-latency SSH links).
        if let Some(da_pos) = buf.windows(3).position(|w| w == b"\x1b[?")
            && buf[da_pos + 3..].contains(&b'c')
        {
            break;
        }
    }
    saw_kitty_ok
}

#[cfg(not(unix))]
pub fn probe_kitty_graphics() -> bool {
    false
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

/// Manages Kitty graphics uploads and placements on the outer terminal.
pub struct KittyGraphicsRenderer {
    enabled: bool,
    next_id: u32,
    uploaded: HashMap<ImageKey, u32>,
    lru: VecDeque<ImageKey>,
    last_placements: Vec<OuterPlacement>,
}

impl KittyGraphicsRenderer {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            next_id: 1,
            uploaded: HashMap::new(),
            lru: VecDeque::new(),
            last_placements: Vec::new(),
        }
    }

    /// Synchronize outer terminal Kitty graphics with the current rendered frame.
    /// Must be called inside `BSU`/`ESU` after `terminal.draw(...)`.
    pub fn sync<W: Write>(
        &mut self,
        out: &mut W,
        snap: &HostSnapshot,
        layout: &ComputedLayout,
        overlay_active: bool,
        force_clear: bool,
    ) -> io::Result<()> {
        if !self.enabled {
            return Ok(());
        }
        if force_clear {
            out.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\")?;
            self.uploaded.clear();
            self.lru.clear();
            self.last_placements.clear();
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
            // Save/restore outer cursor around CUP + `a=p` so `terminal.show_cursor()` stays on
            // the pane's actual cursor instead of the last image's top-left cell.
            out.write_all(b"\x1b7")?;
            for (idx, (pl, img)) in desired.iter().enumerate() {
                let outer_id = self.ensure_uploaded(out, &pl.key, img, &protected)?;
                let pid = (idx + 1) as u32;
                write!(
                    out,
                    "\x1b[{};{}H\x1b_Ga=p,i={outer_id},p={pid},c={},r={},x={},y={},w={},h={},z={},C=1,q=2\x1b\\",
                    pl.outer_row, pl.outer_col, pl.cols, pl.rows, pl.src_x, pl.src_y, pl.src_w, pl.src_h, pl.z,
                )?;
            }
            out.write_all(b"\x1b8")?;
        }

        self.last_placements = desired_meta;
        Ok(())
    }

    pub fn clear_all<W: Write>(&mut self, out: &mut W) -> io::Result<()> {
        if self.enabled && (!self.uploaded.is_empty() || !self.last_placements.is_empty()) {
            out.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\")?;
            self.uploaded.clear();
            self.lru.clear();
            self.last_placements.clear();
        }
        Ok(())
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
        key: (block_id.to_owned(), p.source_id, p.image_id, p.image_generation),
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!((clipped.src_x, clipped.src_y, clipped.src_w, clipped.src_h), (0, 100, 100, 100));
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
