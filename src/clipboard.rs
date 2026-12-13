use base64::{Engine, engine::general_purpose::STANDARD as B64};
use std::{
    io::Write,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// Result of dispatching a yank payload according to `osc52_clipboard` and `osc52_max_bytes`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClipboardDispatch {
    /// Text to emit via outer-terminal OSC 52 (if any).
    pub osc52_text: Option<std::sync::Arc<str>>,
    /// Honest user-facing status notice describing what was copied (and any truncation).
    pub notice: String,
}

/// Truncate `s` to at most `max_bytes` without splitting a UTF-8 codepoint.
pub fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Format an outer-terminal OSC 52 clipboard write sequence, wrapping in tmux DCS passthrough when
/// `in_tmux` is true.
pub fn format_osc52_sequence(text: &str, in_tmux: bool) -> String {
    let encoded = B64.encode(text.as_bytes());
    if in_tmux {
        format!("\x1bPtmux;\x1b\x1b]52;c;{encoded}\x07\x1b\\")
    } else {
        format!("\x1b]52;c;{encoded}\x07")
    }
}

/// Decide how to copy `text`:
/// 1. If `osc52_enabled` and `text.len() <= osc52_max_bytes`, emit full text via OSC 52.
/// 2. Otherwise try native system clipboard (`wl-copy` / `xclip` / `xsel` / `pbcopy`) in a
///    non-blocking background thread if a clipboard tool is available in `$PATH`.
/// 3. If no native helper is available and `osc52_enabled`, truncate to `osc52_max_bytes` on a
///    UTF-8 boundary, emit OSC 52, and report honest truncation in `notice`.
pub fn dispatch_clipboard(
    text: String,
    osc52_enabled: bool,
    osc52_max_bytes: usize,
    upstream_truncated: bool,
) -> ClipboardDispatch {
    let total = text.len();
    if total == 0 {
        return ClipboardDispatch {
            osc52_text: None,
            notice: "Nothing to yank".to_owned(),
        };
    }

    let trunc_tag = if upstream_truncated {
        " (truncated)"
    } else {
        ""
    };

    if osc52_enabled && total <= osc52_max_bytes {
        return ClipboardDispatch {
            osc52_text: Some(std::sync::Arc::from(text)),
            notice: format!("Yanked {total} bytes{trunc_tag}"),
        };
    }

    if spawn_native_clipboard(text.clone()) {
        return ClipboardDispatch {
            osc52_text: None,
            notice: format!("Yanked {total} bytes (system clipboard){trunc_tag}"),
        };
    }

    if osc52_enabled && osc52_max_bytes > 0 {
        let truncated = truncate_utf8_bytes(&text, osc52_max_bytes);
        let kept = truncated.len();
        return ClipboardDispatch {
            osc52_text: Some(std::sync::Arc::from(truncated)),
            notice: format!("Yanked {kept}/{total} bytes (truncated)"),
        };
    }

    ClipboardDispatch {
        osc52_text: None,
        notice: "Clipboard unavailable (OSC 52 disabled and no wl-copy/xclip/xsel/pbcopy)"
            .to_owned(),
    }
}

/// Spawn the first available native clipboard helper on a detached OS thread so pipe writes and
/// process waits NEVER block the host `LocalSet` event loop. Returns `true` if a helper process
/// was successfully spawned.
pub fn spawn_native_clipboard(text: String) -> bool {
    let candidates = native_clipboard_commands();
    for (bin, args) in candidates {
        let Ok(mut child) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let bin_name = bin.to_owned();
        let _ = std::thread::Builder::new()
            .name("tui-rex-clip".to_owned())
            .spawn(move || {
                if let Some(mut stdin) = child.stdin.take() {
                    let _ = stdin.write_all(text.as_bytes());
                }
                let deadline = Instant::now() + Duration::from_secs(2);
                loop {
                    match child.try_wait() {
                        Ok(Some(_)) => break,
                        Ok(None) if Instant::now() < deadline => {
                            std::thread::sleep(Duration::from_millis(20));
                        }
                        _ => {
                            if bin_name != "wl-copy" {
                                let _ = child.kill();
                                let _ = child.wait();
                            }
                            break;
                        }
                    }
                }
            });
        return true;
    }
    false
}

/// Synchronous helper retained for direct callers/tests.
pub fn try_native_clipboard(text: &str) -> bool {
    let candidates: Vec<(&str, &[&str])> = native_clipboard_commands();
    for (bin, args) in candidates {
        if run_clipboard_helper(bin, args, text.as_bytes()) {
            return true;
        }
    }
    false
}

fn native_clipboard_commands() -> Vec<(&'static str, &'static [&'static str])> {
    let mut cmds: Vec<(&'static str, &'static [&'static str])> = Vec::new();
    #[cfg(target_os = "macos")]
    {
        cmds.push(("pbcopy", &[]));
    }
    #[cfg(not(target_os = "macos"))]
    {
        if std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty()) {
            cmds.push(("wl-copy", &[]));
        }
        if std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty()) {
            cmds.push(("xclip", &["-selection", "clipboard", "-in"]));
            cmds.push(("xsel", &["--clipboard", "--input"]));
        }
    }
    cmds
}

fn run_clipboard_helper(bin: &str, args: &[&str], bytes: &[u8]) -> bool {
    let Ok(mut child) = Command::new(bin)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take()
        && stdin.write_all(bytes).is_err()
    {
        let _ = child.kill();
        let _ = child.wait();
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(400);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                // `wl-copy` forks a background daemon that serves Wayland paste requests; if it
                // hasn't exited immediately with an error after stdin closed, treat as running
                // rather than killing the clipboard owner.
                if bin == "wl-copy" {
                    return true;
                }
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncates_on_utf8_char_boundary() {
        let s = "hi世界!";
        // "hi" = 2 bytes, "世" = 3 bytes (5), "界" = 3 bytes (8).
        assert_eq!(truncate_utf8_bytes(s, 4), "hi");
        assert_eq!(truncate_utf8_bytes(s, 5), "hi世");
        assert_eq!(truncate_utf8_bytes(s, 99), s);
    }

    #[test]
    fn formats_osc52_plain_and_tmux_passthrough() {
        assert_eq!(
            format_osc52_sequence("hello", false),
            "\x1b]52;c;aGVsbG8=\x07"
        );
        assert_eq!(
            format_osc52_sequence("hello", true),
            "\x1bPtmux;\x1b\x1b]52;c;aGVsbG8=\x07\x1b\\"
        );
    }

    #[test]
    fn dispatch_respects_osc52_cap() {
        let ok = dispatch_clipboard("abc".into(), true, 16, false);
        assert_eq!(ok.osc52_text.as_deref(), Some("abc"));
        assert!(ok.notice.contains("3 bytes"));
    }
}
