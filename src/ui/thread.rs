use crate::{
    input::keys::InputMode,
    rex::{host::HostSnapshot, terminal::CursorShape},
    ui::terminal::{OuterCursor, draw_snapshot},
};
use anyhow::Result;
use crossterm::{
    cursor::{SetCursorStyle, Show},
    event::{
        DisableBracketedPaste, EnableBracketedPaste, KeyboardEnhancementFlags,
        PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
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
    io::{self, Write},
    sync::{
        Arc, Condvar, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread,
};

const BSU: &[u8] = b"\x1b[?2026h";
const ESU: &[u8] = b"\x1b[?2026l";

static KITTY_PUSHED: AtomicBool = AtomicBool::new(false);
static TERMINAL_ACTIVE: AtomicBool = AtomicBool::new(false);
static STDOUT_GUARD: OnceLock<Mutex<()>> = OnceLock::new();

fn stdout_lock() -> &'static Mutex<()> {
    STDOUT_GUARD.get_or_init(|| Mutex::new(()))
}

/// Query outer terminal cell pixel size via `TIOCGWINSZ`, returning `None` if pixel dimensions
/// are unavailable or zero (common under SSH/tmux/screen).
pub fn query_cell_px() -> Option<(u16, u16)> {
    #[cfg(unix)]
    {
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
    #[cfg(not(unix))]
    {
        None
    }
}

/// Global idempotent restore usable from the panic hook, `SIGTSTP`, and normal teardown.
/// Acquires the shared stdout lock so it never interleaves with an in-flight BSU..ESU frame.
pub fn restore_outer_terminal() {
    let _io_guard = stdout_lock().lock().unwrap_or_else(|e| e.into_inner());
    if !TERMINAL_ACTIVE.swap(false, Ordering::SeqCst) {
        return;
    }
    let mut out = io::stdout();
    let _ = out.write_all(ESU);
    if KITTY_PUSHED.swap(false, Ordering::SeqCst) {
        let _ = execute!(out, PopKeyboardEnhancementFlags);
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

/// RAII guard for outer terminal modes. Probes Kitty enhancement support ONCE at startup and
/// caches it so `SIGCONT` never races `EventStream` for crossterm's stdin reader lock.
pub struct TerminalGuard {
    kitty_supported: bool,
    kitty_enhanced: bool,
}

impl TerminalGuard {
    pub fn enter() -> Result<Self> {
        // Install panic hook BEFORE entering raw mode / alt screen.
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            restore_outer_terminal();
            prev(info);
        }));

        // Probe once before EventStream starts reading stdin.
        let kitty_supported = {
            enable_raw_mode()?;
            let supported = supports_keyboard_enhancement().unwrap_or(false);
            let _ = disable_raw_mode();
            supported
        };

        let kitty_enhanced = enter_outer_modes(kitty_supported)?;
        Ok(Self {
            kitty_supported,
            kitty_enhanced,
        })
    }

    pub fn kitty_enhanced(&self) -> bool {
        self.kitty_enhanced
    }

    /// Re-enter outer terminal modes after `SIGCONT`. No-op if `TERMINAL_ACTIVE` is already true
    /// (prevents stacking Kitty enhancement flags on an external `SIGSTOP` → `SIGCONT`).
    pub fn resume_after_sigcont(&mut self) -> Result<()> {
        if TERMINAL_ACTIVE.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.kitty_enhanced = enter_outer_modes(self.kitty_supported)?;
        Ok(())
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_outer_terminal();
    }
}

fn enter_outer_modes(kitty_supported: bool) -> Result<bool> {
    let _io_guard = stdout_lock().lock().unwrap_or_else(|e| e.into_inner());
    enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen, EnableBracketedPaste)?;
    TERMINAL_ACTIVE.store(true, Ordering::SeqCst);

    if kitty_supported {
        // Use DISAMBIGUATE | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS (never REPORT_ALL without
        // alternate keys, which breaks Shift+letter / Shift+symbol text reporting on Kitty/Ghostty).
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

/// Latest-wins mailbox connecting the host/input threads to the dedicated Render OS thread.
/// Supports a synchronous pause handshake so `SIGTSTP` never races an in-flight BSU..ESU flush.
struct MailboxInner {
    snapshot: HostSnapshot,
    mode: InputMode,
    force_clear: bool,
    paused: bool,
    rendering: bool,
    dirty: bool,
    shutdown: bool,
}

#[derive(Clone)]
pub struct RenderMailbox {
    inner: Arc<(Mutex<MailboxInner>, Condvar)>,
}

impl RenderMailbox {
    pub fn new(initial: HostSnapshot) -> Self {
        Self {
            inner: Arc::new((
                Mutex::new(MailboxInner {
                    snapshot: initial,
                    mode: InputMode::Terminal,
                    force_clear: false,
                    paused: false,
                    rendering: false,
                    dirty: true,
                    shutdown: false,
                }),
                Condvar::new(),
            )),
        }
    }

    pub fn push_snapshot(&self, snapshot: HostSnapshot) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot = snapshot;
        guard.dirty = true;
        cv.notify_all();
    }

    pub fn set_mode(&self, mode: InputMode) {
        let (lock, cv) = &*self.inner;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        if guard.mode != mode {
            guard.mode = mode;
            guard.dirty = true;
            cv.notify_all();
        }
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

    /// Resume the render thread after `SIGCONT` with a full clear + cursor style reset.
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
    pub fn spawn(
        initial: HostSnapshot,
        prefix_label: String,
        truecolor: bool,
    ) -> Result<Self> {
        let mailbox = RenderMailbox::new(initial);
        let worker_box = mailbox.clone();

        let join = thread::Builder::new()
            .name("rtui-render".to_owned())
            .spawn(move || {
                let backend = CrosstermBackend::new(io::stdout());
                let Ok(mut terminal) = Terminal::new(backend) else {
                    return;
                };
                let mut last_cursor_style: Option<(CursorShape, bool)> = None;
                let (lock, cv) = &*worker_box.inner;

                loop {
                    let (snap, mode, force_clear) = {
                        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                        while (!guard.dirty || guard.paused) && !guard.shutdown {
                            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        if guard.shutdown {
                            break;
                        }
                        let s = guard.snapshot.clone();
                        let m = guard.mode;
                        let fc = std::mem::take(&mut guard.force_clear);
                        guard.dirty = false;
                        guard.rendering = true;
                        (s, m, fc)
                    };

                    {
                        let _io_guard = stdout_lock().lock().unwrap_or_else(|e| e.into_inner());
                        if TERMINAL_ACTIVE.load(Ordering::SeqCst) {
                            if force_clear {
                                last_cursor_style = None;
                                let _ = terminal.clear();
                            }

                            let _ = terminal.backend_mut().write_all(BSU);
                            let mut cursor_out: Option<OuterCursor> = None;
                            let _ = terminal.draw(|f| {
                                cursor_out =
                                    draw_snapshot(f, &snap, mode, &prefix_label, truecolor);
                            });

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
                            let _ = terminal.backend_mut().flush();
                        }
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
