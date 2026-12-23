use crate::{
    input::keys::UiMode,
    rex::{host::HostSnapshot, terminal::CursorShape},
    ui::{
        agents::terminal_title,
        icons::IconSet,
        kitty_gfx::{ImageProtocol, KittyGraphicsRenderer, TerminalCaps, probe_terminal},
        layout::{ChromeLayoutConfig, ComputedLayout, PointerUi},
        terminal::{
            OuterCursor, RESTORE_NOTICE_DELAY, UiRenderConfig, draw_workspace, sanitize_label,
        },
    },
};
use anyhow::Result;
use crossterm::{
    cursor::{SetCursorStyle, Show},
    event::{
        DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
        KeyboardEnhancementFlags, PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    },
    execute,
    style::{Attribute, SetAttribute},
    terminal::{
        EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
        supports_keyboard_enhancement,
    },
};
use ratatui::{Terminal, backend::CrosstermBackend};
use std::{
    cell::Cell,
    collections::HashMap,
    io::{self, IsTerminal, Write},
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

const BSU: &[u8] = b"\x1b[?2026h";
const ESU: &[u8] = b"\x1b[?2026l";

static KITTY_PUSHED: AtomicBool = AtomicBool::new(false);
static KITTY_GRAPHICS_ACTIVE: AtomicBool = AtomicBool::new(false);
static MOUSE_ENABLED: AtomicBool = AtomicBool::new(false);
/// The terminal's own title was saved, to be put back on exit.
static TITLE_SAVED: AtomicBool = AtomicBool::new(false);
static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static PROBED_CELL_PX: OnceLock<Option<(u16, u16)>> = OnceLock::new();
static STDOUT_GUARD: OnceLock<Mutex<()>> = OnceLock::new();

thread_local! {
    /// Tracks whether the current thread already owns `STDOUT_GUARD` so the panic hook never
    /// deadlocks on the non-reentrant mutex if `draw_workspace` panics mid-frame.
    static STDOUT_LOCK_HELD: Cell<bool> = const { Cell::new(false) };
}

struct StdoutGuard(Option<MutexGuard<'static, ()>>);

impl Drop for StdoutGuard {
    fn drop(&mut self) {
        if self.0.is_some() {
            STDOUT_LOCK_HELD.with(|c| c.set(false));
        }
    }
}

fn lock_stdout() -> StdoutGuard {
    let already_held = STDOUT_LOCK_HELD.with(Cell::get);
    if already_held {
        return StdoutGuard(None);
    }
    let guard = STDOUT_GUARD
        .get_or_init(|| Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    STDOUT_LOCK_HELD.with(|c| c.set(true));
    StdoutGuard(Some(guard))
}

/// Query outer terminal cell pixel size via `TIOCGWINSZ`. Where that has no pixel dimensions
/// (common under SSH/tmux/screen), what the terminal reported at startup.
pub fn query_cell_px() -> Option<(u16, u16)> {
    window_cell_px().or_else(|| *PROBED_CELL_PX.get()?)
}

fn window_cell_px() -> Option<(u16, u16)> {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) };
    if rc == 0 && ws.ws_col > 0 && ws.ws_row > 0 && ws.ws_xpixel > 0 && ws.ws_ypixel > 0 {
        let cw = ws.ws_xpixel / ws.ws_col;
        let ch = ws.ws_ypixel / ws.ws_row;
        if cw > 0 && ch > 0 {
            return Some((cw, ch));
        }
    }
    None
}

/// Global idempotent restore usable from the panic hook, `SIGTSTP`, and normal teardown.
pub fn restore_outer_terminal() {
    let _io_guard = lock_stdout();
    let title_saved = TITLE_SAVED.swap(false, Ordering::SeqCst);
    let mut out = io::stdout();
    if title_saved {
        let _ = out.write_all(b"\x1b[23;2t");
    }
    if !TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        if title_saved {
            // Startup failed between saving the title and entering the alternate screen.
            let _ = out.flush();
            let _ = disable_raw_mode();
        }
        return;
    }
    let _ = out.write_all(ESU);
    if KITTY_GRAPHICS_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = out.write_all(b"\x1b_Ga=d,d=A,q=2\x1b\\");
    }
    if KITTY_PUSHED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
    }
    if MOUSE_ENABLED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, DisableMouseCapture);
    }
    let _ = execute!(
        out,
        SetAttribute(Attribute::Reset),
        SetCursorStyle::DefaultUserShape,
        Show,
        DisableBracketedPaste,
        LeaveAlternateScreen
    );
    let _ = disable_raw_mode();
    let _ = out.flush();
}

/// RAII guard for outer terminal modes. Probes Kitty enhancement support ONCE at startup.
pub struct TerminalGuard {
    kitty_supported: bool,
    kitty_enhanced: bool,
    caps: TerminalCaps,
    kitty_cleanup: bool,
    mouse_capture: bool,
}

impl TerminalGuard {
    pub fn enter(mouse_capture: bool) -> Result<Self> {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_outer_terminal();
            prev(info);
        }));

        let (kitty_supported, caps) = {
            enable_raw_mode()?;
            // Before the graphics probe, which tmux takes for a title.
            save_title();
            let keyboard = supports_keyboard_enhancement();
            // Don't ask a terminal that just failed to answer, nor read replies from a pipe.
            let caps = if keyboard.is_ok() && io::stdin().is_terminal() {
                probe_terminal()
            } else {
                TerminalCaps::default()
            };
            let _ = PROBED_CELL_PX.set(caps.cell_px);
            let _ = disable_raw_mode();
            (keyboard.unwrap_or(false), caps)
        };

        let kitty_enhanced = enter_outer_modes(kitty_supported, mouse_capture)?;
        Ok(Self {
            kitty_supported,
            kitty_enhanced,
            caps,
            kitty_cleanup: false,
            mouse_capture,
        })
    }

    pub fn kitty_enhanced(&self) -> bool {
        self.kitty_enhanced
    }

    pub fn caps(&self) -> TerminalCaps {
        self.caps
    }

    /// Enable Kitty graphics cleanup on `SIGTSTP`/panic/exit when Kitty protocol is active.
    pub fn set_kitty_graphics_active(&mut self, active: bool) {
        self.kitty_cleanup = active;
        KITTY_GRAPHICS_ACTIVE.store(active, Ordering::SeqCst);
    }

    /// Re-enter outer terminal modes after `SIGCONT`. No-op if already active.
    pub fn resume_after_sigcont(&mut self) -> Result<()> {
        if TERMINAL_ACTIVE.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.kitty_enhanced = enter_outer_modes(self.kitty_supported, self.mouse_capture)?;
        KITTY_GRAPHICS_ACTIVE.store(self.kitty_cleanup, Ordering::SeqCst);
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_outer_terminal();
    }
}

/// Remember the terminal's title until `restore_outer_terminal`.
fn save_title() {
    if !TITLE_SAVED.swap(true, Ordering::SeqCst) {
        let mut out = io::stdout();
        let _ = out.write_all(b"\x1b[22;2t");
        let _ = out.flush();
    }
}

fn enter_outer_modes(kitty_supported: bool, mouse_capture: bool) -> Result<bool> {
    let _io_guard = lock_stdout();
    enable_raw_mode()?;
    save_title();
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen, EnableBracketedPaste)?;
    if mouse_capture && execute!(out, EnableMouseCapture).is_ok() {
        MOUSE_ENABLED.store(true, Ordering::SeqCst);
    }
    TERMINAL_ACTIVE.store(true, Ordering::SeqCst);

    if kitty_supported {
        let flags = KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
            | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
            | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS;
        if execute!(out, PushKeyboardEnhancementFlags(flags)).is_ok() {
            KITTY_PUSHED.store(true, Ordering::SeqCst);
            return Ok(true);
        }
    }
    Ok(false)
}

/// Settings the render thread applies from the next frame on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderSettings {
    pub tab_numbers: bool,
    pub forward_notifications: bool,
    pub terminal_title: bool,
    pub image_protocol: ImageProtocol,
    pub icons: IconSet,
}

struct MailboxInner {
    snapshot: HostSnapshot,
    mode: UiMode,
    chrome: ChromeLayoutConfig,
    settings: RenderSettings,
    pointer: PointerUi,
    force_clear: bool,
    paused: bool,
    rendering: bool,
    dirty: bool,
    shutdown: bool,
}

#[derive(Clone)]
pub struct RenderMailbox {
    inner: Arc<(Mutex<MailboxInner>, Condvar)>,
    last_layout: Arc<Mutex<ComputedLayout>>,
}

impl RenderMailbox {
    pub fn new(
        initial: HostSnapshot,
        chrome: ChromeLayoutConfig,
        settings: RenderSettings,
    ) -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(MailboxInner {
                    snapshot: initial,
                    mode: UiMode::Terminal,
                    chrome,
                    settings,
                    pointer: PointerUi::default(),
                    force_clear: false,
                    paused: false,
                    rendering: false,
                    dirty: true,
                    shutdown: false,
                }),
                Condvar::new(),
            )),
            last_layout: Arc::new(Mutex::new(ComputedLayout::default())),
        }
    }

    /// Scroll offset the last frame used for the open palette or context menu.
    pub fn overlay_scroll(&self) -> usize {
        self.last_layout
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .overlay_scroll
    }

    pub fn last_layout(&self) -> ComputedLayout {
        self.last_layout
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn push_snapshot(&self, snapshot: HostSnapshot) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot = snapshot;
        guard.dirty = true;
        cv.notify_all();
    }

    pub fn set_mode(&self, mode: UiMode) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.mode != mode {
            guard.mode = mode;
            guard.dirty = true;
            cv.notify_all();
        }
    }

    pub fn set_pointer(&self, pointer: PointerUi) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.pointer != pointer {
            guard.pointer = pointer;
            guard.dirty = true;
            cv.notify_all();
        }
    }

    pub fn set_chrome(&self, chrome: ChromeLayoutConfig) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.chrome != chrome {
            guard.chrome = chrome;
            guard.dirty = true;
            cv.notify_all();
        }
    }

    /// Apply settings, and redraw everything because the theme may have changed too.
    pub fn set_settings(&self, settings: RenderSettings) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.settings = settings;
        guard.dirty = true;
        cv.notify_all();
    }

    pub fn request_full_repaint(&self) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.force_clear = true;
        guard.dirty = true;
        cv.notify_all();
    }

    /// Pause the render thread and block until any in-flight stdout flush finishes.
    pub fn pause_and_wait(&self) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.paused = true;
        cv.notify_all();
        while guard.rendering && !guard.shutdown {
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        }
    }

    pub fn resume(&self) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.paused = false;
        guard.force_clear = true;
        guard.dirty = true;
        cv.notify_all();
    }

    pub fn shutdown(&self) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.shutdown = true;
        cv.notify_all();
    }
}

/// Dedicated OS thread owning the `ratatui::Terminal` and all stdout flushes.
pub struct RenderThread {
    mailbox: RenderMailbox,
    join: Option<thread::JoinHandle<()>>,
}

impl RenderThread {
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        initial: HostSnapshot,
        chrome: ChromeLayoutConfig,
        settings: RenderSettings,
        truecolor: bool,
        on_pane_viewports: impl Fn(HashMap<String, (u16, u16)>) + Send + 'static,
    ) -> Result<Self> {
        let mailbox = RenderMailbox::new(initial, chrome, settings);
        let worker_box = mailbox.clone();

        let join = thread::Builder::new()
            .name("tui-rex-render".to_owned())
            .spawn(move || {
                let backend = CrosstermBackend::new(io::stdout());
                let Ok(mut terminal) = Terminal::new(backend) else {
                    return;
                };
                let mut last_cursor_style: Option<(CursorShape, bool)> = None;
                let mut last_pane_rects: HashMap<String, (u16, u16)> = HashMap::new();
                let mut last_title = String::new();
                let mut last_notified_seq: u64 = 0;
                let mut last_clipboard_seq: u64 = 0;
                let mut kitty_gfx = KittyGraphicsRenderer::new(settings.image_protocol);
                let mut last_settings = settings;
                let mut next_wakeup: Option<Instant> = None;
                let (lock, cv) = &*worker_box.inner;

                loop {
                    let (snap, mode, chrome_cfg, settings, pointer, mut force_clear) = {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while (!guard.dirty || guard.paused) && !guard.shutdown {
                            if let Some(deadline) = next_wakeup
                                && !guard.paused
                            {
                                let rem = deadline.saturating_duration_since(Instant::now());
                                if rem.is_zero() {
                                    break;
                                }
                                let (g, timed_out) = cv
                                    .wait_timeout(guard, rem)
                                    .unwrap_or_else(|e| e.into_inner());
                                guard = g;
                                if timed_out.timed_out() && !guard.paused {
                                    break;
                                }
                            } else {
                                guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                            }
                        }
                        if guard.shutdown {
                            let _io_guard = lock_stdout();
                            if TERMINAL_ACTIVE.load(Ordering::SeqCst) {
                                let _ = kitty_gfx.clear_all(terminal.backend_mut());
                                let _ = terminal.backend_mut().flush();
                            }
                            break;
                        }
                        let s = guard.snapshot.clone();
                        let m = guard.mode.clone();
                        let c = guard.chrome;
                        let st = guard.settings;
                        let p = guard.pointer.clone();
                        let fc = std::mem::take(&mut guard.force_clear);
                        guard.dirty = false;
                        guard.rendering = true;
                        (s, m, c, st, p, fc)
                    };

                    let now = Instant::now();
                    let spinner_delay = snap
                        .frames
                        .values()
                        .any(|f| f.images_loading.is_some())
                        .then_some(Duration::from_millis(80));
                    let restore_delay = snap
                        .restoring_since
                        .values()
                        .filter_map(|since| RESTORE_NOTICE_DELAY.checked_sub(since.elapsed()))
                        .min()
                        .map(|d| d.max(Duration::from_millis(5)));
                    next_wakeup = match (spinner_delay, restore_delay) {
                        (Some(a), Some(b)) => Some(now + a.min(b)),
                        (a, b) => a.or(b).map(|d| now + d),
                    };

                    let render_cfg = UiRenderConfig {
                        chrome: chrome_cfg,
                        tab_numbers: settings.tab_numbers,
                        truecolor,
                        icons: settings.icons,
                        pointer,
                    };

                    let mut computed: Option<ComputedLayout> = None;
                    {
                        let _io_guard = lock_stdout();
                        if TERMINAL_ACTIVE.load(Ordering::SeqCst) {
                            if settings.image_protocol != last_settings.image_protocol {
                                // Images of the old protocol don't go away by drawing over them.
                                let _ = kitty_gfx.clear_all(terminal.backend_mut());
                                kitty_gfx = KittyGraphicsRenderer::new(settings.image_protocol);
                                force_clear = true;
                            }
                            if last_settings.terminal_title && !settings.terminal_title {
                                // Back to the saved title, which stays saved for the exit.
                                let _ = terminal.backend_mut().write_all(b"\x1b[23;2t\x1b[22;2t");
                                last_title.clear();
                            }
                            last_settings = settings;
                            if force_clear {
                                last_cursor_style = None;
                                last_title.clear();
                                let _ = terminal.clear();
                            }

                            let _ = terminal.backend_mut().write_all(BSU);
                            let mut cursor_out: Option<OuterCursor> = None;
                            let drawn = terminal.draw(|f| {
                                let (lay, cur) = draw_workspace(f, &snap, &mode, &render_cfg);
                                computed = Some(lay);
                                cursor_out = cur;
                            });
                            let cells = drawn
                                .ok()
                                .filter(|_| kitty_gfx.needs_cells(&snap))
                                .map(|frame| frame.buffer.clone());
                            if let Some(lay) = computed.as_ref() {
                                let _ = kitty_gfx.sync(
                                    terminal.backend_mut(),
                                    cells.as_ref(),
                                    &snap,
                                    lay,
                                    query_cell_px(),
                                    mode.is_overlay(),
                                    force_clear,
                                );
                            }

                            if let Some(c) = cursor_out {
                                let key = (c.shape, c.blinking);
                                if last_cursor_style != Some(key) {
                                    let style = map_cursor_style(c.shape, c.blinking);
                                    let _ = execute!(terminal.backend_mut(), style);
                                    last_cursor_style = Some(key);
                                }
                                let _ = terminal.show_cursor();
                            } else {
                                let _ = terminal.hide_cursor();
                            }
                            let _ = terminal.backend_mut().write_all(ESU);
                            if settings.terminal_title {
                                let title = terminal_title(&snap);
                                if title != last_title {
                                    let _ = write!(terminal.backend_mut(), "\x1b]2;{title}\x07");
                                    last_title = title;
                                }
                            }
                            // Forward sanitized desktop notifications via outer OSC 9:
                            // - Flush every queued notification with `seq > last_notified_seq`
                            //   that is still fresh (< 10 s, avoiding stale replays after SIGCONT).
                            // - Prefix non-digit when body starts with ASCII digit so ConEmu/WT/
                            //   Ghostty cannot misinterpret it as an OSC 9 subcommand (9;4 / 9;9).
                            // - Wrap in tmux DCS passthrough when `$TMUX` is set.
                            if settings.forward_notifications {
                                let in_tmux =
                                    std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
                                let now = std::time::Instant::now();
                                for (seq, body, received_at) in &snap.recent_notifications {
                                    if *seq <= last_notified_seq {
                                        continue;
                                    }
                                    last_notified_seq = *seq;
                                    if now.saturating_duration_since(*received_at)
                                        > std::time::Duration::from_secs(10)
                                    {
                                        continue;
                                    }
                                    let safe = format_osc9_payload(body);
                                    if safe.is_empty() {
                                        continue;
                                    }
                                    if in_tmux {
                                        let _ = write!(
                                            terminal.backend_mut(),
                                            "\x1bPtmux;\x1b\x1b]9;{safe}\x07\x1b\\"
                                        );
                                    } else {
                                        let _ = write!(terminal.backend_mut(), "\x1b]9;{safe}\x07");
                                    }
                                }
                            }
                            if !snap.recent_clipboard.is_empty() {
                                let in_tmux =
                                    std::env::var_os("TMUX").is_some_and(|v| !v.is_empty());
                                let now = std::time::Instant::now();
                                for (seq, text, created_at) in &snap.recent_clipboard {
                                    if *seq <= last_clipboard_seq {
                                        continue;
                                    }
                                    last_clipboard_seq = *seq;
                                    if now.saturating_duration_since(*created_at)
                                        > std::time::Duration::from_secs(10)
                                    {
                                        continue;
                                    }
                                    let seq_str =
                                        crate::clipboard::format_osc52_sequence(text, in_tmux);
                                    let _ = terminal.backend_mut().write_all(seq_str.as_bytes());
                                }
                            }
                            let _ = terminal.backend_mut().flush();
                        }
                    }

                    if let Some(lay) = computed {
                        // A peeked tab's panes are not on screen for real: never resize them.
                        let pane_rects = lay.all_pane_viewports();
                        if !lay.peeked && pane_rects != last_pane_rects && !pane_rects.is_empty() {
                            last_pane_rects = pane_rects.clone();
                            on_pane_viewports(pane_rects);
                        }
                        *worker_box
                            .last_layout
                            .lock()
                            .unwrap_or_else(|e| e.into_inner()) = lay;
                    }

                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    guard.rendering = false;
                    cv.notify_all();
                }
            })?;

        Ok(Self {
            mailbox,
            join: Some(join),
        })
    }

    pub fn mailbox(&self) -> RenderMailbox {
        self.mailbox.clone()
    }

    pub fn shutdown(&mut self) {
        self.mailbox.shutdown();
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for RenderThread {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn format_osc9_payload(raw: &str) -> String {
    let safe = sanitize_label(raw, 200);
    if safe.is_empty() {
        return safe;
    }
    if safe.as_bytes()[0].is_ascii_digit() {
        format!("tui-rex: {safe}")
    } else {
        safe
    }
}

fn map_cursor_style(shape: CursorShape, blinking: bool) -> SetCursorStyle {
    match (shape, blinking) {
        (CursorShape::Bar, true) => SetCursorStyle::BlinkingBar,
        (CursorShape::Bar, false) => SetCursorStyle::SteadyBar,
        (CursorShape::Underline, true) => SetCursorStyle::BlinkingUnderScore,
        (CursorShape::Underline, false) => SetCursorStyle::SteadyUnderScore,
        (_, true) => SetCursorStyle::BlinkingBlock,
        (_, false) => SetCursorStyle::SteadyBlock,
    }
}
