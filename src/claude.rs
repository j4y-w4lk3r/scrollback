//! Asking Claude Code in print mode, the safe way: no tools, no MCP, no settings files, no saved
//! session (so these runs never show up as new chats), the text on stdin, a time limit.
//! Callers only ever pass text from the index, which has secrets masked already.
use anyhow::{bail, Context, Result};
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn bin() -> String {
    if let Ok(b) = std::env::var("SCROLLBACK_CLAUDE") {
        return b;
    }
    let local = dirs::home_dir().map(|h| h.join(".local/bin/claude"));
    match local {
        Some(p) if p.is_file() => p.to_string_lossy().into_owned(),
        _ => "claude".into(),
    }
}

/// Send `body` to `claude -p --model MODEL` with `system` as the system prompt; the answer text.
pub fn ask(model: &str, system: &str, body: &str, timeout: Duration) -> Result<String> {
    let dir = crate::xdg::cache().join("titler");
    std::fs::create_dir_all(&dir)?;
    let mut child = Command::new(bin())
        .args([
            "-p",
            "--model",
            model,
            "--no-session-persistence",
            "--tools",
            "",
            "--strict-mcp-config",
            "--setting-sources",
            "",
            "--system-prompt",
            system,
        ])
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start claude")?;
    let body = body.to_string();
    let mut stdin = child.stdin.take().expect("piped");
    std::thread::spawn(move || {
        let _ = stdin.write_all(body.as_bytes());
    });
    let mut stdout = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let st = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            bail!("claude took longer than {}s", timeout.as_secs());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let out = reader.join().unwrap_or_default();
    if !st.success() {
        bail!("claude exited with {}", st.code().unwrap_or(-1));
    }
    Ok(out)
}

/// Cut to at most `max` bytes on a char boundary, with … when cut.
pub fn cut(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}
