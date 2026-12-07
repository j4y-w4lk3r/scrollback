//! Carrying chats and the index between machines.
//!
//! - `move_chat`: continue a chat on another machine or in another folder (`sb move`,
//!   `sb resume --on`, m in the TUI). The archived transcript is copied into the target's
//!   ~/.claude/projects/<folder>/ (Claude) or ~/.codex/sessions/ (Codex); an existing file is
//!   never overwritten. Cursor chats live in cursor-agent's own store and can't be moved.
//! - `fetch`: the archived transcript, from this machine, else the primary, else the mirror.
//! - `replicate`: push a read-only snapshot of the index to other machines (`sb replicate`).
//! - `forward`: on a replica, send a change (title, hidden, move) to the primary.
//!
//! Every remote step is one `sh -c` over the key-only SSH from `resume::ssh_for`.
use crate::db::{self, SessionRow};
use crate::{machines, resume};
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub struct Out {
    pub code: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl Out {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

/// The last line a remote script prints: its real exit code. Some ssh servers (the macOS
/// Tailscale app) always report 0, so the code travels as text.
const RC_MARK: &[u8] = b"\n__sb_rc=";

/// The script, run in a subshell, then its exit code as the last line.
fn with_rc(script: &str) -> String {
    format!("(\n{script}\n)\n__sb_rc=$?\nprintf '\\n__sb_rc=%s\\n' \"$__sb_rc\"")
}

/// Take the exit code line off the end of the output: (output, code). None = it never arrived.
fn split_rc(mut out: Vec<u8>) -> (Vec<u8>, Option<i32>) {
    let tail_from = out.len().saturating_sub(32);
    let Some(i) = out[tail_from..]
        .windows(RC_MARK.len())
        .rposition(|w| w == RC_MARK)
        .map(|i| i + tail_from)
    else {
        return (out, None);
    };
    let code = std::str::from_utf8(&out[i + RC_MARK.len()..])
        .ok()
        .and_then(|t| t.trim().parse().ok());
    out.truncate(i);
    (out, code)
}

/// Run a POSIX sh script on `machine` (locally when it is this machine), `input` on stdin.
/// The exit code is the script's real one, also over ssh servers that always say 0.
pub fn sh_on(machine: &str, script: &str, input: Vec<u8>, deadline: Duration) -> Result<Out> {
    let local = machine == resume::this_machine();
    let argv: Vec<String> = if local {
        vec!["sh".into(), "-c".into(), script.into()]
    } else {
        let mut a = resume::ssh_for(machine, &resume::hosts_file(), false);
        a.push(format!("sh -c {}", resume::sq(&with_rc(script))));
        a
    };
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("start {}", argv[0]))?;
    let mut stdin = child.stdin.take().expect("piped");
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&input);
    });
    let mut so = child.stdout.take().expect("piped");
    let mut se = child.stderr.take().expect("piped");
    let r_out = std::thread::spawn(move || {
        let mut b = Vec::new();
        let _ = so.read_to_end(&mut b);
        b
    });
    let r_err = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = se.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let st = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{machine}: no answer within {}s", deadline.as_secs());
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let _ = writer.join();
    let (stdout, stderr) = (
        r_out.join().unwrap_or_default(),
        r_err.join().unwrap_or_default(),
    );
    if local {
        return Ok(Out {
            code: st.code().unwrap_or(-1),
            stdout,
            stderr,
        });
    }
    let (stdout, rc) = split_rc(stdout);
    // no code line: the connection failed (or the script was cut off): never a success
    let code = rc.unwrap_or(if st.code() == Some(0) {
        255
    } else {
        st.code().unwrap_or(-1)
    });
    Ok(Out {
        code,
        stdout,
        stderr,
    })
}

/// Is the machine online on the tailnet? None = unknown (no tailscale, not found).
pub fn online(machine: &str) -> Option<bool> {
    if machine == resume::this_machine() {
        return Some(true);
    }
    let st = machines::tailscale_status()?;
    machines::tailnet(
        &st,
        &machines::node_of(machine, &resume::hosts_file()),
        false,
    )
    .map(|t| t.0)
}

/// `nas:chats-mirror` -> (machine, shell path expression for the dir).
fn mirror_parts(m: &str) -> Option<(String, String)> {
    let (mach, dir) = m.split_once(':')?;
    let dir = dir.trim_end_matches('/');
    let expr = if dir.starts_with('/') {
        resume::sq(dir)
    } else {
        format!("\"$HOME\"/{}", resume::sq(dir))
    };
    Some((mach.to_string(), expr))
}

/// The archived transcript of a chat and where it came from.
pub fn fetch(c: &Connection, r: &SessionRow) -> Result<(Vec<u8>, String)> {
    let path =
        db::transcript_path(c, r.id).context("this chat has no transcript file in the index")?;
    if let Ok(b) = std::fs::read(&path) {
        return Ok((b, "this machine".into()));
    }
    let here = resume::this_machine();
    let mut tried = Vec::new();
    if let Some(p) = db::meta(c, "primary").filter(|p| *p != here) {
        match sh_on(
            &p,
            &format!("cat {}", resume::sq(&path)),
            Vec::new(),
            Duration::from_secs(60),
        ) {
            Ok(o) if o.code == 0 => return Ok((o.stdout, p)),
            Ok(o) => tried.push(format!("{p}: exit {}", o.code)),
            Err(e) => tried.push(format!("{e:#}")),
        }
    }
    if let (Some(m), Some(root)) = (db::meta(c, "mirror"), db::meta(c, "archive_root"))
        && let Some((mach, dir)) = mirror_parts(&m)
        && let Some(rel) = path.strip_prefix(&format!("{}/", root.trim_end_matches('/')))
    {
        match sh_on(
            &mach,
            &format!("cat {dir}/{}", resume::sq(rel)),
            Vec::new(),
            Duration::from_secs(60),
        ) {
            Ok(o) if o.code == 0 => return Ok((o.stdout, format!("{mach} (mirror)"))),
            Ok(o) => tried.push(format!("{mach} mirror: exit {}", o.code)),
            Err(e) => tried.push(format!("{e:#}")),
        }
    }
    bail!(
        "could not get the chat file ({})",
        if tried.is_empty() {
            "not on this machine, no primary or mirror known".into()
        } else {
            tried.join("; ")
        }
    )
}

/// Where a transcript goes on the target, as a shell expression using `$d` (the folder, resolved).
fn target_expr(r: &SessionRow, path: &str) -> Result<String> {
    match r.tool.as_str() {
        "claude" => Ok(format!(
            "\"$HOME/.claude/projects/$(printf %s \"$d\" | sed 's/[^A-Za-z0-9]/-/g')\"/{}.jsonl",
            resume::sq(&r.uid)
        )),
        "codex" => {
            // keep codex's own layout: sessions/YYYY/MM/DD/rollout-….jsonl
            let rel = path
                .rsplit_once("/codex/")
                .map(|(_, r)| r)
                .unwrap_or_else(|| path.rsplit('/').next().unwrap_or(path));
            if rel.split('/').any(|p| p == ".." || p.is_empty()) {
                bail!("odd codex path {rel}");
            }
            Ok(format!("\"$HOME/.codex/sessions\"/{}", resume::sq(rel)))
        }
        _ => bail!(
            "Cursor chats can't be moved: cursor-agent keeps its chats in its own store. Read it in sb instead (Enter in the list)."
        ),
    }
}

/// The copy script: cd into the folder (exit 4 if it's missing; `create` makes it first), then put
/// stdin at the target unless a file is already there (hard link = atomic, never overwrites).
/// Prints `dir=` and `file=`.
fn copy_script(dir: &str, target: &str, create: bool) -> String {
    let mk = if create {
        format!("mkdir -p {} 2>/dev/null || true\n", resume::cd_arg(dir))
    } else {
        String::new()
    };
    format!(
        r#"set -e
{mk}cd {cd} 2>/dev/null || exit 4
d=$(pwd -P)
f={target}
mkdir -p "$(dirname "$f")"
echo "dir=$d"
echo "file=$f"
if [ -e "$f" ]; then cat >/dev/null; echo "state=already there"; exit 0; fi
t="$f.sb-$$"
cat > "$t"
if ln "$t" "$f" 2>/dev/null; then rm -f "$t"; echo "state=copied"; else rm -f "$t"; echo "state=already there"; fi
"#,
        cd = resume::cd_arg(dir)
    )
}

pub struct Moved {
    /// the chat at its new place (resume this)
    pub row: SessionRow,
    pub note: String,
}

fn field(out: &str, k: &str) -> String {
    out.lines()
        .find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix('=')))
        .unwrap_or("")
        .to_string()
}

/// What `move_chat` would do, for --print.
pub fn describe_move(r: &SessionRow, to: &str, dir: Option<&str>) -> Result<String> {
    let fallback = if dir.is_none() && !r.project.is_empty() {
        ", or home if that folder doesn't exist there"
    } else {
        ""
    };
    let dir = dir.unwrap_or(if r.project.is_empty() {
        "~"
    } else {
        &r.project
    });
    let file = match r.tool.as_str() {
        "claude" => {
            let enc: String = dir
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
                .collect();
            format!("~/.claude/projects/{enc}/{}.jsonl", r.uid)
        }
        _ => {
            target_expr(r, "")?;
            "~/.codex/sessions/YYYY/MM/DD/ (its own file name)".into()
        }
    };
    Ok(format!(
        "copy the archived chat to {to}:{file} (folder {dir}{fallback}; never overwrites an existing file)"
    ))
}

/// Copy the chat to `to` (folder `dir`, default: its own folder if it exists there, else home),
/// record the move (here, and on the primary when this is a replica).
pub fn move_chat(c: &Connection, r: &SessionRow, to: &str, dir: Option<&str>) -> Result<Moved> {
    move_chat_opt(c, r, to, dir, false)
}

/// The folder for auto-continue: <resumed_dir>/<project name> (resumed_dir from the config,
/// default ~/sb-resumed).
pub fn resumed_folder(r: &SessionRow) -> String {
    let base = resume::config("resumed_dir").unwrap_or_else(|| "~/sb-resumed".into());
    let name: String = r
        .project
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || "-_.".contains(c) {
                c
            } else {
                '-'
            }
        })
        .collect();
    let name = name.trim_start_matches('.');
    let name = if name.is_empty() { "home" } else { name };
    format!("{}/{name}", base.trim_end_matches('/'))
}

/// Auto-continue (r on a chat whose folder is gone or whose machine is offline): copy it to this
/// machine under resumed_folder (created if needed) and return it there.
pub fn auto_continue(c: &Connection, r: &SessionRow) -> Result<Moved> {
    let here = resume::this_machine();
    move_chat_opt(c, r, &here, Some(&resumed_folder(r)), true)
}

/// Why `r` should be continued elsewhere instead of resumed where it is (None = resume normally).
pub fn needs_continue(r: &SessionRow) -> Option<String> {
    let now = r.current();
    if now.tool == "cursor" {
        return None; // can't be moved anyway
    }
    if now.tool == "claude" && now.folder_missing() {
        return Some(format!(
            "its folder {} is gone on {}",
            now.project, now.machine
        ));
    }
    if now.machine != resume::this_machine() && online(&now.machine) == Some(false) {
        return Some(format!("{} is offline", now.machine));
    }
    None
}

fn move_chat_opt(
    c: &Connection,
    r: &SessionRow,
    to: &str,
    dir: Option<&str>,
    create: bool,
) -> Result<Moved> {
    let path = db::transcript_path(c, r.id).unwrap_or_default();
    let target = target_expr(r, &path)?;
    if online(to) == Some(false) {
        bail!("{to} is offline");
    }
    let (data, from) = fetch(c, r)?;
    let tries: Vec<(String, bool)> = match dir {
        Some(d) => vec![(d.to_string(), true)],
        None if r.project.is_empty() => vec![("~".into(), true)],
        None => vec![(r.project.clone(), false), ("~".into(), true)],
    };
    let mut note = String::new();
    for (d, last) in tries {
        let o = sh_on(
            to,
            &copy_script(&d, &target, create),
            data.clone(),
            Duration::from_secs(120),
        )?;
        if o.code == 4 && !last {
            note = format!(
                "its folder {d} doesn't exist on {to}, so it continues in the home folder. "
            );
            continue;
        }
        if o.code == 4 {
            bail!("the folder {d} doesn't exist on {to}");
        }
        if o.code != 0 {
            bail!("copy to {to} failed (exit {}): {}", o.code, o.stderr.trim());
        }
        let out = o.text();
        let real = field(&out, "dir");
        note.push_str(&format!(
            "{} {} (from {from})",
            field(&out, "state"),
            field(&out, "file")
        ));
        if let Some(w) = record(c, r, to, &real)? {
            note.push_str(&format!(". {w}"));
        }
        let mut row = r.clone();
        row.moved = Some((to.to_string(), real));
        return Ok(Moved {
            row: row.current(),
            note,
        });
    }
    unreachable!("the last try either returns or fails")
}

/// Remember the move here and, on a replica, on the primary (else the next copy forgets it).
/// The primary being down doesn't stop a move (that's when it's needed most): then the move waits
/// in the pending file and the primary collects it on its next `sb replicate` (chat-sync).
fn record(c: &Connection, r: &SessionRow, to: &str, dir: &str) -> Result<Option<String>> {
    let mut warn = None;
    let mv = Pending {
        machine: r.machine.clone(),
        tool: r.tool.clone(),
        uid: r.uid.clone(),
        to: to.into(),
        dir: dir.into(),
    };
    if db::is_replica(c) {
        flush_pending(c);
        if let Err(e) = forward(c, &mv.args()) {
            add_pending(&mv)?;
            warn = Some(format!(
                "The primary is unreachable ({e:#}): the move waits here and is sent to it on its next sync"
            ));
        }
    } else if acting_primary() {
        // standing in for an offline primary: hand the move to it when it's back
        add_pending(&mv)?;
    }
    db::record_move(c, &r.uid, &r.tool, &r.machine, to, dir)?;
    Ok(warn)
}

/// A move made while the primary was unreachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    pub machine: String,
    pub tool: String,
    pub uid: String,
    pub to: String,
    pub dir: String,
}

impl Pending {
    fn args(&self) -> Vec<&str> {
        vec![
            "apply",
            "--machine",
            &self.machine,
            "--tool",
            &self.tool,
            "--uid",
            &self.uid,
            "--moved-to",
            &self.to,
            "--dir",
            &self.dir,
        ]
    }
    fn line(&self) -> String {
        serde_json::json!({"machine": self.machine, "tool": self.tool, "uid": self.uid, "to": self.to, "dir": self.dir}).to_string()
    }
    pub fn parse(l: &str) -> Option<Pending> {
        let v: serde_json::Value = serde_json::from_str(l).ok()?;
        let g = |k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from);
        Some(Pending {
            machine: g("machine")?,
            tool: g("tool")?,
            uid: g("uid")?,
            to: g("to")?,
            dir: g("dir")?,
        })
    }
}

/// The pending-moves file (outside the index: a replica's index is replaced on every push).
fn pending_file() -> PathBuf {
    crate::xdg::data().join("pending-moves")
}

/// Is this machine standing in for an offline primary (failover)?
pub fn acting_primary() -> bool {
    crate::xdg::data().join("ACTING-PRIMARY").exists()
}

fn add_pending(p: &Pending) -> Result<()> {
    let f = pending_file();
    if let Some(d) = f.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut o = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&f)?;
    writeln!(o, "{}", p.line())?;
    Ok(())
}

/// On a replica: send waiting moves to the primary; keeps the ones that still fail. Best effort.
pub fn flush_pending(c: &Connection) {
    let f = pending_file();
    let Ok(text) = std::fs::read_to_string(&f) else {
        return;
    };
    let mut left = Vec::new();
    for l in text.lines().filter(|l| !l.trim().is_empty()) {
        match Pending::parse(l) {
            Some(p) if forward(c, &p.args()).is_ok() => {}
            Some(_) => left.push(l.to_string()),
            None => {}
        }
    }
    let _ = if left.is_empty() {
        std::fs::remove_file(&f)
    } else {
        std::fs::write(&f, left.join("\n") + "\n")
    };
}

/// On the primary: take the waiting moves from `m` (moved aside there first, removed once applied).
fn collect_pending(c: &Connection, m: &str) -> Result<usize> {
    const TAKE: &str = r#"f="$HOME/.local/share/scrollback/pending-moves"
if [ -s "$f" ]; then cat "$f" >> "$f.sending" && rm -f "$f"; fi
cat "$f.sending" 2>/dev/null; true"#;
    let o = sh_on(m, TAKE, Vec::new(), Duration::from_secs(30))?;
    let mut n = 0;
    for p in o.text().lines().filter_map(Pending::parse) {
        db::record_move(c, &p.uid, &p.tool, &p.machine, &p.to, &p.dir)?;
        n += 1;
    }
    if n > 0 || !o.stdout.is_empty() {
        sh_on(
            m,
            r#"rm -f "$HOME/.local/share/scrollback/pending-moves.sending""#,
            Vec::new(),
            Duration::from_secs(30),
        )?;
    }
    Ok(n)
}

/// Run `scrollback ARGS` on the primary (for changes made on a replica).
pub fn forward(c: &Connection, args: &[&str]) -> Result<()> {
    let p = db::meta(c, "primary").context("this copy doesn't know its primary")?;
    let cmd = format!(
        "\"$HOME/.local/bin/scrollback\" {}",
        args.iter()
            .map(|a| resume::sq(a))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let o = sh_on(&p, &cmd, Vec::new(), Duration::from_secs(20))
        .with_context(|| format!("{p} unreachable"))?;
    if o.code != 0 {
        bail!("{p}: {}", o.stderr.trim());
    }
    Ok(())
}

fn cache_dir() -> PathBuf {
    crate::xdg::cache()
}

/// FNV-1a over the file (change detection only).
fn fingerprint(b: &[u8]) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for x in b {
        h ^= *x as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{h:016x}-{}", b.len())
}

/// The push script on the replica: refuses to replace an index that isn't a replica.
const PUSH_SH: &str = r#"set -e
PATH="/opt/homebrew/bin:/usr/local/bin:$PATH"
D="$HOME/.local/share/scrollback"; mkdir -p "$D"; chmod 700 "$D"
if [ -s "$D/index.db" ] && [ ! -e "$D/REPLICA" ] && [ "$(wc -c < "$D/index.db")" -gt 2000000 ]; then
  cat >/dev/null; echo "$D/index.db there is not a replica (no REPLICA marker); not replacing it" >&2; exit 5
fi
if [ "$Z" = 1 ]; then
  command -v zstd >/dev/null || { cat >/dev/null; echo "zstd is missing there" >&2; exit 6; }
  zstd -d -q -c > "$D/.index.db.new"
else cat > "$D/.index.db.new"; fi
rm -f "$D/index.db-wal" "$D/index.db-shm"
mv -f "$D/.index.db.new" "$D/index.db"
echo "copy of the index made by scrollback replicate; replaced on every push" > "$D/REPLICA"
"#;

/// Push a read-only snapshot of this (primary) index to `targets`. One line per machine.
pub fn replicate(
    c: &Connection,
    targets: &[String],
    mirror: Option<&str>,
    force: bool,
) -> Result<Vec<String>> {
    if db::is_replica(c) {
        bail!("this index is a replica; replicate from the primary");
    }
    let here = resume::this_machine();
    db::set_meta(c, "role", "primary")?;
    db::set_meta(c, "primary", &here)?;
    if let Some(m) = mirror {
        db::set_meta(c, "mirror", m)?;
    }
    // moves made on the other machines while this primary was unreachable
    let mut collected = Vec::new();
    for m in targets.iter().filter(|m| **m != here) {
        if online(m) == Some(false) {
            continue;
        }
        match collect_pending(c, m) {
            Ok(0) => {}
            Ok(n) => collected.push(format!("{m}: {n} waiting move(s) taken over")),
            Err(e) => collected.push(format!("{m}: could not collect waiting moves: {e:#}")),
        }
    }
    let dir = cache_dir();
    std::fs::create_dir_all(&dir)?;
    let snap = dir.join("replica.db");
    let _ = std::fs::remove_file(&snap); // our own temp file from a previous run
    let t = Instant::now();
    c.execute("VACUUM INTO ?1", [snap.to_string_lossy()])?;
    {
        let s = Connection::open(&snap)?;
        s.execute_batch("PRAGMA journal_mode=DELETE;")?;
        db::set_meta(&s, "role", "replica")?;
        db::set_meta(&s, "primary", &here)?;
    }
    let raw = std::fs::read(&snap)?;
    let fp = fingerprint(&raw);
    let (payload, z) = match compress(&snap) {
        Some(b) => (b, true),
        None => (raw.clone(), false),
    };
    let _ = std::fs::remove_file(&snap);
    let mut out = collected;
    out.push(format!(
        "snapshot {} MB ({} MB {}) in {:.1}s",
        raw.len() / 1_000_000,
        payload.len() / 1_000_000,
        if z { "zstd" } else { "uncompressed" },
        t.elapsed().as_secs_f32()
    ));
    for m in targets.iter().filter(|m| **m != here) {
        let mark = dir.join(format!("pushed-{m}"));
        if !force && std::fs::read_to_string(&mark).ok().as_deref() == Some(fp.as_str()) {
            out.push(format!("{m}: unchanged"));
            continue;
        }
        if online(m) == Some(false) {
            out.push(format!("{m}: offline, skipped"));
            continue;
        }
        let t = Instant::now();
        let script = format!("Z={}\n{PUSH_SH}", if z { 1 } else { 0 });
        match sh_on(m, &script, payload.clone(), Duration::from_secs(600)) {
            Ok(o) if o.code == 0 => {
                std::fs::write(&mark, &fp)?;
                out.push(format!("{m}: copied in {:.1}s", t.elapsed().as_secs_f32()));
            }
            Ok(o) => out.push(format!("{m}: failed (exit {}) {}", o.code, o.stderr.trim())),
            Err(e) => out.push(format!("{m}: failed: {e:#}")),
        }
    }
    Ok(out)
}

fn compress(p: &Path) -> Option<Vec<u8>> {
    let o = Command::new("zstd")
        .args(["-q", "-c", "-3", "-T0"])
        .arg(p)
        .stderr(Stdio::null())
        .output()
        .ok()?;
    o.status.success().then_some(o.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_code_travels_as_text() {
        let run = |script: &str, input: &[u8]| {
            let mut ch = Command::new("sh")
                .args(["-c", &with_rc(script)])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            ch.stdin.take().unwrap().write_all(input).unwrap();
            let o = ch.wait_with_output().unwrap();
            split_rc(o.stdout)
        };
        assert_eq!(run("echo hi; exit 7", b""), (b"hi\n".to_vec(), Some(7)));
        assert_eq!(run("set -e\nfalse\necho no", b""), (Vec::new(), Some(1)));
        // binary output (no newline at the end) comes back byte for byte
        let bin: Vec<u8> = (0u8..=255).chain([b'\n', b'_', b'x']).collect();
        assert_eq!(run("cat", &bin), (bin.clone(), Some(0)));
        assert_eq!(split_rc(b"cut off".to_vec()), (b"cut off".to_vec(), None));
    }

    fn row(tool: &str) -> SessionRow {
        SessionRow {
            id: 1,
            uid: "abc-123".into(),
            tool: tool.into(),
            machine: "box".into(),
            project: "/p".into(),
            ..Default::default()
        }
    }

    /// The copy script against a temp HOME: lands where Claude looks, never overwrites, refuses a
    /// missing folder.
    #[test]
    fn copy_script_claude_and_codex() {
        let home = std::env::temp_dir().join(format!("sb-carry-{}", std::process::id()));
        let work = home.join("my dir.x");
        std::fs::create_dir_all(&work).unwrap();
        let run = |script: &str, input: &str| {
            let mut ch = Command::new("sh")
                .args(["-c", script])
                .env("HOME", &home)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            ch.stdin
                .take()
                .unwrap()
                .write_all(input.as_bytes())
                .unwrap();
            let o = ch.wait_with_output().unwrap();
            (
                o.status.code().unwrap(),
                String::from_utf8(o.stdout).unwrap(),
            )
        };
        let t = target_expr(&row("claude"), "").unwrap();
        let (code, out) = run(&copy_script(&work.to_string_lossy(), &t, false), "one\n");
        assert_eq!(code, 0, "{out}");
        // the script resolves links (macOS: /var -> /private/var), so the name comes from the real path
        let real = std::fs::canonicalize(&work).unwrap();
        let enc: String = real
            .to_string_lossy()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
            .collect();
        let f = home
            .join(".claude/projects")
            .join(&enc)
            .join("abc-123.jsonl");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "one\n");
        assert_eq!(field(&out, "state"), "copied");
        // second time: untouched
        let (code, out) = run(&copy_script(&work.to_string_lossy(), &t, false), "two\n");
        assert_eq!((code, field(&out, "state").as_str()), (0, "already there"));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "one\n");
        // missing folder
        assert_eq!(run(&copy_script("/no/such/folder", &t, false), "x").0, 4);
        // auto-continue creates its folder
        let made = home.join("sb-resumed/proj");
        let (code, out) = run(&copy_script(&made.to_string_lossy(), &t, true), "three\n");
        assert_eq!(code, 0, "{out}");
        assert!(made.is_dir() && field(&out, "state") == "copied");
        // codex keeps its date layout
        let t = target_expr(
            &row("codex"),
            "/a/chats/desk/codex/2026/09/19/rollout-x.jsonl",
        )
        .unwrap();
        let (code, _) = run(&copy_script("~", &t, false), "c\n");
        assert_eq!(code, 0);
        assert!(
            home.join(".codex/sessions/2026/09/19/rollout-x.jsonl")
                .is_file()
        );
        assert!(target_expr(&row("cursor"), "").is_err());
        assert!(target_expr(&row("codex"), "/a/codex/../x").is_err());
        std::fs::remove_dir_all(home).ok();
    }

    #[test]
    fn resumed_folder_and_pending_lines() {
        let mut r = row("claude");
        r.project = "/home/al/my proj/".into();
        assert!(
            resumed_folder(&r).ends_with("/my-proj"),
            "{}",
            resumed_folder(&r)
        );
        r.project = String::new();
        assert!(resumed_folder(&r).ends_with("/home"));
        let p = Pending {
            machine: "a".into(),
            tool: "claude".into(),
            uid: "u\"1".into(),
            to: "b".into(),
            dir: "~/x y".into(),
        };
        assert_eq!(Pending::parse(&p.line()), Some(p));
        assert_eq!(Pending::parse("garbage"), None);
    }

    #[test]
    fn mirror_and_fingerprint() {
        assert_eq!(
            mirror_parts("nas:chats-mirror/"),
            Some(("nas".into(), "\"$HOME\"/'chats-mirror'".into()))
        );
        assert_eq!(mirror_parts("n:/srv/m").unwrap().1, "'/srv/m'");
        assert_ne!(fingerprint(b"a"), fingerprint(b"b"));
    }
}
