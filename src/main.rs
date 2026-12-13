use anyhow::Result;
use clap::Parser;
use crossterm::event::{Event, EventStream};
use futures_util::StreamExt;
use rtui::{
    config::{Config, detect_truecolor},
    input::keys::{InputAction, InputRouter},
    rex::{
        host::{ConnectionStatus, HostCommand, HostConfig, HostHandle},
        transport::resolve_endpoint,
    },
    ui::thread::{RenderThread, TerminalGuard, query_cell_px, restore_outer_terminal},
};
use std::{path::PathBuf, time::Duration};

#[derive(Debug, Parser)]
#[command(name = "rtui", version, about = "Herdr-like TUI client for Rex")]
struct Cli {
    /// Rex server endpoint (unix://..., ws://..., wss://...) or "local"
    #[arg(short = 'S', long)]
    server: Option<String>,

    /// Preferred Rex session ID or label to attach
    #[arg(short = 's', long)]
    session: Option<String>,

    /// Explicit config file path
    #[arg(short = 'c', long)]
    config: Option<PathBuf>,

    /// Print effective configuration as TOML and exit
    #[arg(long)]
    print_config: bool,

    /// Validate configuration and exit
    #[arg(long)]
    check: bool,
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let cfg = Config::load(cli.config.as_deref())?;
    if cli.check {
        cfg.validate()?;
        println!("config ok");
        return Ok(());
    }
    if cli.print_config {
        print!("{}", toml::to_string_pretty(&cfg)?);
        return Ok(());
    }

    let endpoint = resolve_endpoint(cli.server.as_deref(), &cfg.connection.default_server);
    let prefix = cfg.prefix_key()?;
    let truecolor = detect_truecolor();
    let client_label = format!("rtui@{}", hostname_label());

    let mut guard = TerminalGuard::enter()?;
    let mut host = HostHandle::spawn(HostConfig {
        endpoint,
        autostart: cfg.connection.autostart,
        preferred_session: cli.session,
        preferred_window: None,
        prefix_spec: cfg.keys.prefix.clone(),
        client_label,
    });
    let mut render = RenderThread::spawn(host.latest(), cfg.keys.prefix.clone(), truecolor)?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let res = rt.block_on(run_input_loop(
        &mut guard,
        &host,
        render.mailbox(),
        prefix,
    ));

    // Stop rendering and restore the outer terminal BEFORE joining the host thread so a slow or
    // hung Rex server can never leave the user's shell stuck in raw mode / alt screen.
    render.shutdown();
    drop(guard);
    host.shutdown_with_timeout(Duration::from_secs(1));
    res
}

async fn run_input_loop(
    guard: &mut TerminalGuard,
    host: &HostHandle,
    mailbox: rtui::ui::thread::RenderMailbox,
    prefix: rtui::config::PrefixKey,
) -> Result<()> {
    if let Ok((cols, rows)) = crossterm::terminal::size() {
        host.send(HostCommand::ViewportResized {
            cols,
            rows: rows.saturating_sub(1).max(1),
            cell_px: query_cell_px(),
        });
    }

    let mut snap_rx = host.subscribe();
    let mut events = EventStream::new();
    let mut router = InputRouter::new(prefix, guard.kitty_enhanced());

    #[cfg(unix)]
    let mut sigint = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    #[cfg(unix)]
    let mut sigtstp = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(
        libc::SIGTSTP,
    ))?;
    #[cfg(unix)]
    let mut sigcont = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::from_raw(
        libc::SIGCONT,
    ))?;

    loop {
        #[cfg(unix)]
        tokio::select! {
            changed = snap_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let snap = snap_rx.borrow().clone();
                mailbox.push_snapshot(snap);
            }
            ev = events.next() => {
                let Some(Ok(ev)) = ev else {
                    break;
                };
                if handle_crossterm_event(ev, &mut router, host, &mailbox, &snap_rx) {
                    break;
                }
            }
            _ = sigint.recv() => break,
            _ = sigterm.recv() => break,
            _ = sighup.recv() => break,
            _ = sigtstp.recv() => {
                // Wait until any in-flight BSU..ESU frame completes before restoring stdout.
                mailbox.pause_and_wait();
                restore_outer_terminal();
                // Raise uncatchable SIGSTOP instead of stomping tokio's SIGTSTP handler with
                // SIG_DFL so subsequent ^Z / SIGTSTP cycles keep working cleanly.
                unsafe {
                    libc::raise(libc::SIGSTOP);
                }
            }
            _ = sigcont.recv() => {
                let _ = guard.resume_after_sigcont();
                mailbox.resume();
                if let Ok((cols, rows)) = crossterm::terminal::size() {
                    host.send(HostCommand::ViewportResized {
                        cols,
                        rows: rows.saturating_sub(1).max(1),
                        cell_px: query_cell_px(),
                    });
                }
            }
        }

        #[cfg(not(unix))]
        tokio::select! {
            changed = snap_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let snap = snap_rx.borrow().clone();
                mailbox.push_snapshot(snap);
            }
            ev = events.next() => {
                let Some(Ok(ev)) = ev else {
                    break;
                };
                if handle_crossterm_event(ev, &mut router, host, &mailbox, &snap_rx) {
                    break;
                }
            }
            _ = tokio::signal::ctrl_c() => break,
        }
    }
    Ok(())
}

/// Returns `true` when the user requested clean detach.
fn handle_crossterm_event(
    ev: Event,
    router: &mut InputRouter,
    host: &HostHandle,
    mailbox: &rtui::ui::thread::RenderMailbox,
    snap_rx: &tokio::sync::watch::Receiver<rtui::rex::host::HostSnapshot>,
) -> bool {
    match ev {
        Event::Key(key) => {
            let in_no_server = matches!(snap_rx.borrow().status, ConnectionStatus::NoServer(_));
            match router.handle_key(key, in_no_server) {
                InputAction::None => {}
                InputAction::SendKey(payload) => {
                    mailbox.set_mode(router.mode());
                    host.send(HostCommand::Key(payload));
                }
                InputAction::ModeChanged(m) => {
                    mailbox.set_mode(m);
                }
                InputAction::Retry => {
                    mailbox.set_mode(router.mode());
                    host.send(HostCommand::Retry);
                }
                InputAction::Detach => return true,
            }
        }
        Event::Paste(text) => {
            host.send(HostCommand::Paste(text));
        }
        Event::Resize(cols, rows) => {
            host.send(HostCommand::ViewportResized {
                cols,
                rows: rows.saturating_sub(1).max(1),
                cell_px: query_cell_px(),
            });
            mailbox.request_full_repaint();
        }
        _ => {}
    }
    false
}

fn hostname_label() -> String {
    #[cfg(unix)]
    {
        let mut buf = [0u8; 256];
        if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
            let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            if let Ok(s) = std::str::from_utf8(&buf[..len])
                && !s.trim().is_empty()
            {
                return s.trim().to_owned();
            }
        }
    }
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "local".to_owned())
}
