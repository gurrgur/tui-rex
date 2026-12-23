//! Step 0 of REDESIGN.md §3.4: feed recorded terminal byte sequences through crossterm's real
//! parser (via a child process reading from a pty) and pin down how tui-rex's chord matcher sees
//! them. Covers kitty CSI-u with/without alternate keys, tmux `extended-keys-format csi-u`, and
//! legacy xterm encodings.
#![cfg(unix)]

use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers};
use std::{
    fs::File,
    io::{BufRead, BufReader, Write},
    os::fd::FromRawFd,
    process::{Command, Stdio},
    sync::mpsc,
    time::Duration,
};
use tui_rex::input::{
    keymap::Chord,
    keys::{key_event_to_rex_payload, restore_shift},
};

const PROBE_ENV: &str = "TUI_REX_KEYPROBE";
const C: KeyModifiers = KeyModifiers::CONTROL;
const A: KeyModifiers = KeyModifiers::ALT;
const S: KeyModifiers = KeyModifiers::SHIFT;

struct Fixture {
    name: &'static str,
    bytes: &'static [u8],
    /// What crossterm 0.29 actually yields.
    decoded: KeyEvent,
    /// `(chord, matches)` per `Chord::from_event` (which recovers kitty's dropped SHIFT).
    chords: &'static [(&'static str, bool)],
}

fn press(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
    KeyEvent::new_with_kind_and_state(code, mods, KeyEventKind::Press, KeyEventState::empty())
}

fn fixtures() -> Vec<Fixture> {
    let p = KeyCode::Char('p');
    let up_p = KeyCode::Char('P');
    vec![
        // tui-rex pushes DISAMBIGUATE | REPORT_EVENT_TYPES | REPORT_ALTERNATE_KEYS.
        Fixture {
            name: "kitty alt-keys ctrl+shift+p",
            bytes: b"\x1b[112:80;6u",
            decoded: press(up_p, C), // crossterm drops SHIFT in favour of the shifted char
            chords: &[("ctrl+shift+p", true), ("ctrl+p", false)],
        },
        Fixture {
            name: "kitty alt-keys ctrl+shift+p repeat",
            bytes: b"\x1b[112:80;6:2u",
            decoded: KeyEvent::new_with_kind_and_state(
                up_p,
                C,
                KeyEventKind::Repeat,
                KeyEventState::empty(),
            ),
            chords: &[("ctrl+shift+p", true)],
        },
        Fixture {
            name: "kitty ctrl+p",
            bytes: b"\x1b[112;5u",
            decoded: press(p, C),
            chords: &[("ctrl+p", true), ("ctrl+shift+p", false)],
        },
        Fixture {
            name: "kitty alt-keys alt+shift+p",
            bytes: b"\x1b[112:80;4u",
            decoded: press(up_p, A),
            chords: &[("alt+shift+p", true), ("alt+p", false)],
        },
        Fixture {
            name: "kitty ctrl+shift+p with caps lock",
            bytes: b"\x1b[112:80;70u",
            decoded: KeyEvent::new_with_kind_and_state(
                up_p,
                C,
                KeyEventKind::Press,
                KeyEventState::CAPS_LOCK,
            ),
            chords: &[("ctrl+shift+p", true)],
        },
        Fixture {
            name: "kitty ctrl+super+p",
            bytes: b"\x1b[112;13u",
            decoded: press(p, C | KeyModifiers::SUPER),
            chords: &[("ctrl+p", false)],
        },
        Fixture {
            // Shifted symbols arrive as the layout's shifted char ('!' on US for shift+1), so a
            // `ctrl+shift+1` chord is layout-dependent; bind symbols by their shifted char.
            name: "kitty alt-keys ctrl+shift+1 (US layout)",
            bytes: b"\x1b[49:33;6u",
            decoded: press(KeyCode::Char('!'), C),
            chords: &[("ctrl+shift+1", false), ("ctrl+1", false)],
        },
        // tmux `extended-keys on` + `extended-keys-format csi-u`: no alternate-key field.
        Fixture {
            name: "tmux csi-u ctrl+shift+p",
            bytes: b"\x1b[112;6u",
            decoded: press(p, C | S),
            chords: &[("ctrl+shift+p", true), ("ctrl+p", false)],
        },
        // Legacy: ctrl+p and ctrl+shift+p are the same byte; shift must never be inferred.
        Fixture {
            name: "legacy ctrl+p / ctrl+shift+p",
            bytes: b"\x10",
            decoded: press(p, C),
            chords: &[("ctrl+p", true), ("ctrl+shift+p", false)],
        },
        Fixture {
            name: "legacy alt+shift+p (ESC P)",
            bytes: b"\x1bP",
            decoded: press(up_p, A | S),
            chords: &[("alt+shift+p", true), ("alt+p", false)],
        },
        Fixture {
            name: "legacy alt+p (ESC p)",
            bytes: b"\x1bp",
            decoded: press(p, A),
            chords: &[("alt+p", true), ("alt+shift+p", false)],
        },
        // Legacy xterm modified named keys keep their modifiers.
        Fixture {
            name: "xterm ctrl+shift+up",
            bytes: b"\x1b[1;6A",
            decoded: press(KeyCode::Up, C | S),
            chords: &[],
        },
        Fixture {
            name: "xterm ctrl+shift+pgup",
            bytes: b"\x1b[5;6~",
            decoded: press(KeyCode::PageUp, C | S),
            chords: &[],
        },
    ]
}

/// Runs only inside the child spawned by `crossterm_decoding_matrix`: prints every key event
/// read from the pty until the parent kills it.
#[test]
fn keyprobe_child() {
    if std::env::var_os(PROBE_ENV).is_none() {
        return;
    }
    crossterm::terminal::enable_raw_mode().expect("enable raw mode");
    loop {
        if let Event::Key(k) = crossterm::event::read().expect("read event") {
            println!("EVT {k:?}");
        }
    }
}

/// Kills and reaps the probe child however the parent test exits.
struct ChildGuard(std::process::Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn open_raw_pty() -> (File, File) {
    let (mut master, mut slave) = (0, 0);
    // SAFETY: plain libc pty calls on locals; fds are owned by the returned Files.
    unsafe {
        let rc = libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        );
        assert_eq!(rc, 0, "openpty failed: {}", std::io::Error::last_os_error());
        // Raw before the child starts so no byte goes through the canonical line discipline.
        let mut t: libc::termios = std::mem::zeroed();
        assert_eq!(libc::tcgetattr(slave, &mut t), 0);
        libc::cfmakeraw(&mut t);
        assert_eq!(libc::tcsetattr(slave, libc::TCSANOW, &t), 0);
        (File::from_raw_fd(master), File::from_raw_fd(slave))
    }
}

#[test]
fn crossterm_decoding_matrix() {
    let (mut master, slave) = open_raw_pty();
    let mut child = ChildGuard(
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "keyprobe_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(PROBE_ENV, "1")
            .stdin(Stdio::from(slave))
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn keyprobe child"),
    );

    let (tx, rx) = mpsc::channel();
    let stdout = child.0.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            // libtest prints "test keyprobe_child ... " without a newline before the first event.
            if let Some(i) = line.find("EVT ") {
                let _ = tx.send(line[i + 4..].to_owned());
            }
        }
    });

    let mut failures = Vec::new();
    for f in fixtures() {
        master.write_all(f.bytes).unwrap();
        master.flush().unwrap();
        let got = match rx.recv_timeout(Duration::from_secs(5)) {
            Ok(got) => got,
            Err(_) => {
                failures.push(format!("{}: no event decoded", f.name));
                break;
            }
        };
        let want = format!("{:?}", f.decoded);
        if got != want {
            failures.push(format!(
                "{}: crossterm decoded {got}, fixture says {want}",
                f.name
            ));
            continue;
        }
        let ev = Chord::from_event(&f.decoded);
        for (spec, expect) in f.chords {
            let chord = Chord::parse(spec).unwrap();
            if (ev == Some(chord)) != *expect {
                failures.push(format!(
                    "{}: chord `{spec}` should match = {expect}",
                    f.name
                ));
            }
        }
    }
    drop(child);
    assert!(
        failures.is_empty(),
        "decoding mismatches:\n{}",
        failures.join("\n")
    );
}

/// Forwarding to the pane keeps shift for alternate-key events (`ctrl+shift+p` is not `ctrl+p`).
#[test]
fn forwarded_alternate_key_keeps_shift() {
    let ev = restore_shift(press(KeyCode::Char('P'), C));
    let payload = key_event_to_rex_payload(&ev, true).unwrap();
    assert_eq!(payload["key"], "key_p");
    assert_eq!(payload["mods"], "shift+ctrl");
}
