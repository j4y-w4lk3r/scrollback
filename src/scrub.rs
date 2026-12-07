//! `sb scrub`: mask the secrets in one chat's own files on this machine: the original
//! (~/.claude/projects, ~/.codex/sessions, ~/.cursor) and the synced copies under ~/chats and
//! ~/chats-mirror (with --everywhere also on every other machine sb knows, over ssh),
//! including the chat's folder of sub-agent and tool output. Only the high-confidence secret rules
//! (the ones that raise alarms) are used. Each secret is overwritten in place with the same number
//! of '*': the file keeps its size and a tool still writing to the chat is not disturbed.
//! No copy of the old file is kept (it would keep the secret). Values are never printed.
use crate::redact;
use anyhow::Result;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// What was found (and masked) in one file: rule -> count.
pub struct Scrubbed {
    pub path: PathBuf,
    pub hits: Vec<(&'static str, usize)>,
}

/// Where chat files live on this machine.
pub fn roots() -> Vec<PathBuf> {
    let home = dirs::home_dir().unwrap_or_default();
    // chats-mirror: the copy of all chats that chat-sync keeps on the mirror machine (nas)
    [
        ".claude/projects",
        ".codex/sessions",
        ".cursor",
        "chats",
        "chats-mirror",
    ]
    .iter()
    .map(|p| home.join(p))
    .filter(|p| p.is_dir())
    .collect()
}

/// Every text file of the chat `uid` under `roots`: files named after it and files inside a folder
/// named after it.
pub fn files_of(uid: &str, roots: &[PathBuf]) -> Vec<PathBuf> {
    if uid.len() < 8 {
        return Vec::new();
    }
    let mut out = Vec::new();
    for root in roots {
        for e in walkdir::WalkDir::new(root)
            .follow_links(false)
            .into_iter()
            .filter_map(|e| e.ok())
        {
            if !e.file_type().is_file() {
                continue;
            }
            let p = e.path();
            let named = p
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(uid));
            let inside = p
                .ancestors()
                .skip(1)
                .take_while(|a| a.starts_with(root))
                .any(|a| a.file_name().and_then(|n| n.to_str()) == Some(uid));
            if named || inside {
                out.push(p.to_path_buf());
            }
        }
    }
    out.sort();
    out
}

/// In ~/.cursor only the chat folders (chats, projects) are chat files; the rest is Cursor's own
/// config and extensions (mcp.json may hold a key in use), which the whole-machine run leaves alone.
fn chat_part(p: &Path) -> bool {
    let cur = dirs::home_dir().unwrap_or_default().join(".cursor");
    match p.strip_prefix(&cur) {
        Ok(rest) => match rest.components().next() {
            None => true,
            Some(c) => matches!(c.as_os_str().to_str(), Some("chats" | "projects")),
        },
        Err(_) => true,
    }
}

/// What scrub found (or masked) on one machine.
pub enum State {
    /// files checked, files with secrets: (path, count), secrets by rule
    Done {
        checked: usize,
        files: Vec<(String, usize)>,
        rules: Vec<(String, usize)>,
    },
    Failed(String),
}

pub struct Report {
    pub machine: String,
    pub state: State,
}

impl Report {
    pub fn secrets(&self) -> usize {
        match &self.state {
            State::Done { rules, .. } => rules.iter().map(|(_, n)| n).sum(),
            State::Failed(_) => 0,
        }
    }
}

/// Scrub (or count, with `dry`) this machine's files of the chat.
pub fn local(uid: &str, dry: bool) -> Result<State> {
    let files = files_of(uid, &roots());
    let mut found = Vec::new();
    let mut rules: Vec<(String, usize)> = Vec::new();
    for f in &files {
        let s = scrub_file(f, dry, false)?;
        if s.hits.is_empty() {
            continue;
        }
        found.push((
            s.path.display().to_string(),
            s.hits.iter().map(|(_, n)| n).sum(),
        ));
        for (r, n) in s.hits {
            match rules.iter_mut().find(|(x, _)| x == r) {
                Some((_, m)) => *m += n,
                None => rules.push((r.to_string(), n)),
            }
        }
    }
    Ok(State::Done {
        checked: files.len(),
        files: found,
        rules,
    })
}

/// The machine-readable form another machine's sb prints for `--porcelain`.
pub fn porcelain(st: &State) -> String {
    match st {
        State::Done {
            checked,
            files,
            rules,
        } => {
            let mut out = format!("checked\t{checked}\n");
            for (r, n) in rules {
                out.push_str(&format!("rule\t{r}\t{n}\n"));
            }
            for (p, n) in files {
                out.push_str(&format!("file\t{n}\t{p}\n"));
            }
            out
        }
        State::Failed(e) => format!("failed\t{e}\n"),
    }
}

fn parse_porcelain(text: &str) -> Option<State> {
    let (mut checked, mut files, mut rules) = (None, Vec::new(), Vec::new());
    for l in text.lines() {
        let f: Vec<&str> = l.splitn(3, '\t').collect();
        match f.as_slice() {
            ["checked", n] => checked = n.parse().ok(),
            ["rule", r, n] => rules.push((r.to_string(), n.parse().ok()?)),
            ["file", n, p] => files.push((p.to_string(), n.parse().ok()?)),
            ["failed", e] => return Some(State::Failed(e.to_string())),
            _ => {}
        }
    }
    Some(State::Done {
        checked: checked?,
        files,
        rules,
    })
}

/// Here, then (with `everywhere`) every other machine sb knows, by running sb there.
pub fn collect(
    c: &rusqlite::Connection,
    uid: &str,
    dry: bool,
    everywhere: bool,
) -> Result<Vec<Report>> {
    let here = crate::resume::this_machine();
    let mut out = vec![Report {
        machine: here.clone(),
        state: local(uid, dry).unwrap_or_else(|e| State::Failed(format!("{e:#}"))),
    }];
    if !everywhere {
        return Ok(out);
    }
    let flag = if dry { " --dry-run" } else { "" };
    let cmd = format!(
        "\"$HOME/.local/bin/scrollback\" scrub {} --porcelain{flag}",
        crate::resume::sq(uid)
    );
    for m in crate::machines::names(c)?
        .into_iter()
        .filter(|m| *m != here)
    {
        let state =
            match crate::carry::sh_on(&m, &cmd, Vec::new(), std::time::Duration::from_secs(900)) {
                Ok(o) if o.code == 0 => parse_porcelain(&o.text())
                    .unwrap_or_else(|| State::Failed("no answer from sb there".into())),
                Ok(o)
                    if o.stderr.contains("unexpected argument")
                        || o.stderr.contains("unrecognized subcommand") =>
                {
                    State::Failed("sb there is too old: run sb update".into())
                }
                Ok(o) => State::Failed(
                    o.stderr
                        .trim()
                        .lines()
                        .last()
                        .unwrap_or("failed")
                        .to_string(),
                ),
                Err(e) => State::Failed(format!("not reached ({e:#})")),
            };
        out.push(Report { machine: m, state });
    }
    Ok(out)
}

/// `sb scrub --pii` on this machine: every chat file under the roots, on all cores. Files changed
/// in the last `min_age` are left alone (a chat may still be writing to them).
pub fn local_pii(dry: bool, min_age: std::time::Duration, only: &[PathBuf]) -> Result<State> {
    let now = std::time::SystemTime::now();
    let mut files: Vec<PathBuf> = Vec::new();
    let mut young = 0usize;
    // --path: only these folders (e.g. chat-sync's snapshot of Cursor's databases)
    let base = if only.is_empty() {
        roots()
    } else {
        only.iter().filter(|p| p.is_dir()).cloned().collect()
    };
    for root in base {
        for e in walkdir::WalkDir::new(&root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| chat_part(e.path()))
            .filter_map(|e| e.ok())
        {
            if !e.file_type().is_file() {
                continue;
            }
            let fresh = e
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| now.duration_since(t).ok())
                .is_none_or(|age| age < min_age);
            if fresh {
                young += 1;
                continue;
            }
            files.push(e.into_path());
        }
    }
    let n = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<Vec<Scrubbed>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..n)
            .map(|_| {
                s.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(f) = files.get(i) else { break };
                        if let Ok(x) = scrub_file(f, dry, true) {
                            if !x.hits.is_empty() {
                                mine.push(x);
                            }
                        }
                    }
                    mine
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });
    let mut found = Vec::new();
    let mut rules: Vec<(String, usize)> = Vec::new();
    for s in results.into_iter().flatten() {
        found.push((
            s.path.display().to_string(),
            s.hits.iter().map(|(_, n)| n).sum(),
        ));
        for (r, k) in s.hits {
            match rules.iter_mut().find(|(x, _)| x == r) {
                Some((_, m)) => *m += k,
                None => rules.push((r.to_string(), k)),
            }
        }
    }
    found.sort();
    if young > 0 {
        rules.push((
            format!(
                "(skipped {young} file(s) changed in the last {} min)",
                min_age.as_secs() / 60
            ),
            0,
        ));
    }
    Ok(State::Done {
        checked: files.len(),
        files: found,
        rules,
    })
}

/// `sb scrub --pii --explain`: the most common masked contexts of each rule on this machine
/// (digits as '#', the value as [rule]), to check what would be masked. Never the values.
pub fn explain_pii(
    min_age: std::time::Duration,
    top: usize,
    only: &[PathBuf],
) -> Vec<(String, usize)> {
    let now = std::time::SystemTime::now();
    let base = if only.is_empty() {
        roots()
    } else {
        only.to_vec()
    };
    let files: Vec<PathBuf> = base
        .into_iter()
        .flat_map(|r| {
            walkdir::WalkDir::new(r)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| chat_part(e.path()))
                .filter_map(|e| e.ok())
        })
        .filter(|e| e.file_type().is_file())
        .filter(|e| {
            e.metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|a| a >= min_age)
        })
        .map(|e| e.into_path())
        .collect();
    let n = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut all: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let parts: Vec<std::collections::HashMap<String, usize>> = std::thread::scope(|s| {
        let hs: Vec<_> = (0..n)
            .map(|_| {
                s.spawn(|| {
                    let mut m: std::collections::HashMap<String, usize> =
                        std::collections::HashMap::new();
                    loop {
                        let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(f) = files.get(i) else { break };
                        if let Ok(b) = std::fs::read(f) {
                            for c in crate::pii::contexts(&b) {
                                *m.entry(c).or_default() += 1;
                            }
                        }
                    }
                    m
                })
            })
            .collect();
        hs.into_iter()
            .map(|h| h.join().unwrap_or_default())
            .collect()
    });
    for p in parts {
        for (k, v) in p {
            *all.entry(k).or_default() += v;
        }
    }
    let mut v: Vec<(String, usize)> = all.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let mut out = Vec::new();
    for rule in ["[email]", "[phone]", "[ip]", "[iban]"] {
        out.extend(
            v.iter()
                .filter(|(c, _)| c.contains(rule))
                .take(top)
                .cloned(),
        );
    }
    out
}

/// `sb scrub --pii` here and (with `everywhere`) on every other machine sb knows.
pub fn collect_pii(
    c: &rusqlite::Connection,
    dry: bool,
    everywhere: bool,
    min_age: std::time::Duration,
) -> Result<Vec<Report>> {
    let here = crate::resume::this_machine();
    let mut out = vec![Report {
        machine: here.clone(),
        state: local_pii(dry, min_age, &[]).unwrap_or_else(|e| State::Failed(format!("{e:#}"))),
    }];
    if !everywhere {
        return Ok(out);
    }
    let flag = if dry { " --dry-run" } else { " --yes" };
    let cmd = format!(
        "\"$HOME/.local/bin/scrollback\" scrub --pii --porcelain --min-age {}{flag}",
        min_age.as_secs() / 60
    );
    for m in crate::machines::names(c)?
        .into_iter()
        .filter(|m| *m != here)
    {
        let state =
            match crate::carry::sh_on(&m, &cmd, Vec::new(), std::time::Duration::from_secs(1800)) {
                Ok(o) if o.code == 0 => parse_porcelain(&o.text())
                    .unwrap_or_else(|| State::Failed("no answer from sb there".into())),
                Ok(o)
                    if o.stderr.contains("unexpected argument")
                        || o.stderr.contains("unrecognized") =>
                {
                    State::Failed("sb there is too old: run sb update".into())
                }
                Ok(o) => State::Failed(
                    o.stderr
                        .trim()
                        .lines()
                        .last()
                        .unwrap_or("failed")
                        .to_string(),
                ),
                Err(e) => State::Failed(format!("not reached ({e:#})")),
            };
        out.push(Report { machine: m, state });
    }
    Ok(out)
}

use crate::out::{dim, paint};

/// The table: one line per machine, then the total. `files`: also the file paths.
pub fn print_table(reports: &[Report], dry: bool, files: bool) {
    use crossterm::style::Color;
    let total: usize = reports.iter().map(Report::secrets).sum();
    let mw = reports
        .iter()
        .map(|r| r.machine.len())
        .max()
        .unwrap_or(7)
        .max(7);
    println!(
        "   {}",
        dim(&format!(
            "{:<mw$}  {:>7}  {}",
            "machine",
            "secrets",
            if dry { "found" } else { "masked" }
        ))
    );
    for r in reports {
        let line = match &r.state {
            State::Done { checked: 0, .. } => format!(
                "{:<mw$}  {:>7}  {}",
                r.machine,
                "–",
                dim("no copy of this chat")
            ),
            State::Done { rules, .. } if rules.is_empty() => {
                format!(
                    "{:<mw$}  {:>7}  {}",
                    r.machine,
                    "0",
                    paint("clean", Color::Green, false)
                )
            }
            State::Done { rules, .. } => {
                let what: Vec<String> = rules
                    .iter()
                    .map(|(r, n)| {
                        if *n == 1 {
                            r.clone()
                        } else {
                            format!("{r} ×{n}")
                        }
                    })
                    .collect();
                let n = format!("{:>7}", r.secrets());
                let mark = if dry {
                    paint(&n, Color::Yellow, true)
                } else {
                    paint(&n, Color::Green, true)
                };
                format!(
                    "{:<mw$}  {mark}  {}{}",
                    r.machine,
                    if dry { "" } else { "✓ " },
                    what.join(", ")
                )
            }
            State::Failed(e) => format!(
                "{:<mw$}  {:>7}  {}",
                r.machine,
                "?",
                paint(&format!("✗ {e}"), Color::Red, false)
            ),
        };
        println!("   {line}");
        if files {
            if let State::Done { files: fs, .. } = &r.state {
                for (p, n) in fs {
                    println!("   {:mw$}  {:>7}  {}", "", "", dim(&format!("{n} in {p}")));
                }
            }
        }
    }
    println!("   {}", dim(&"─".repeat(mw + 30)));
    println!(
        "   {:<mw$}  {}",
        "total",
        paint(&format!("{total:>7}"), crossterm::style::Color::Reset, true)
    );
}

/// Did every machine answer?
pub fn all_ok(reports: &[Report]) -> bool {
    reports
        .iter()
        .all(|r| matches!(r.state, State::Done { .. }))
}

/// The ranges to mask in `bytes`: with `pii` secrets and personal data (on bytes), else only
/// secrets and only in valid UTF-8.
fn mask_spans(bytes: &[u8], pii: bool) -> Vec<(&'static str, std::ops::Range<usize>)> {
    if pii {
        // 07/12/2026: secrets first, then personal data that does not overlap them
        let mut s = redact::secret_spans_bytes(bytes);
        for (rule, r) in crate::pii::spans(bytes) {
            if !s.iter().any(|(_, x)| x.start < r.end && r.start < x.end) {
                s.push((rule, r));
            }
        }
        s.sort_by_key(|(_, r)| r.start);
        s
    } else {
        match std::str::from_utf8(bytes) {
            Ok(text) => redact::secret_spans(text),
            Err(_) => Vec::new(),
        }
    }
}

fn add_hits(
    hits: &mut Vec<(&'static str, usize)>,
    spans: &[(&'static str, std::ops::Range<usize>)],
) {
    for (rule, _) in spans {
        match hits.iter_mut().find(|(r, _)| r == rule) {
            Some((_, n)) => *n += 1,
            None => hits.push((rule, 1)),
        }
    }
}

/// A SQLite database is never written byte by byte: '*' over a page pointer breaks the file
/// (07/12/2026, sb 0.7.3). Each text/blob value is read, masked and written back with SQL, with
/// secure_delete on so the old value does not stay in a free page.
fn scrub_sqlite(path: &Path, dry: bool, pii: bool) -> Result<Scrubbed> {
    use rusqlite::{Connection, OpenFlags, types::Value, types::ValueRef};
    let flags = if dry {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let c = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
    c.busy_timeout(std::time::Duration::from_secs(5))?;
    if !dry {
        c.pragma_update(None, "secure_delete", "ON")?;
    }
    let q = |n: &str| format!("\"{}\"", n.replace('"', "\"\""));
    let tables: Vec<String> = c
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
             AND sql NOT LIKE 'CREATE VIRTUAL%' AND sql NOT LIKE '%WITHOUT ROWID%'",
        )?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    let mut hits: Vec<(&'static str, usize)> = Vec::new();
    let mut updates: Vec<(String, String, i64, Value)> = Vec::new();
    for t in &tables {
        let cols: Vec<String> = c
            .prepare("SELECT name FROM pragma_table_info(?1)")?
            .query_map([t], |r| r.get(0))?
            .collect::<Result<_, _>>()?;
        for col in &cols {
            let mut sel = c.prepare(&format!(
                "SELECT rowid, {qc} FROM {qt} WHERE typeof({qc}) IN ('text', 'blob')",
                qc = q(col),
                qt = q(t)
            ))?;
            let mut rows = sel.query([])?;
            while let Some(r) = rows.next()? {
                let id: i64 = r.get(0)?;
                let (b, text) = match r.get_ref(1)? {
                    ValueRef::Text(b) => (b, true),
                    ValueRef::Blob(b) => (b, false),
                    _ => continue,
                };
                let spans = mask_spans(b, pii);
                if spans.is_empty() {
                    continue;
                }
                let mut v = b.to_vec();
                for (_, r) in &spans {
                    v[r.clone()].fill(b'*');
                }
                let v = if text {
                    match String::from_utf8(v) {
                        Ok(s) => Value::Text(s),
                        Err(_) => continue, // a mask that splits a character: leave the value
                    }
                } else {
                    Value::Blob(v)
                };
                add_hits(&mut hits, &spans);
                updates.push((t.clone(), col.clone(), id, v));
            }
        }
    }
    if !dry && !updates.is_empty() {
        let tx = c.unchecked_transaction()?;
        for (t, col, id, v) in updates {
            tx.execute(
                &format!("UPDATE {} SET {} = ?1 WHERE rowid = ?2", q(&t), q(&col)),
                rusqlite::params![v, id],
            )?;
        }
        tx.commit()?;
    }
    // a secret still in the file but in no live row sits in a deleted row (free page): VACUUM
    // rewrites the file without them. Only when there are free pages, so it does not repeat.
    let free: i64 = c.query_row("PRAGMA freelist_count", [], |r| r.get(0))?;
    if free > 0 && !redact::secret_spans_bytes(&std::fs::read(path)?).is_empty() {
        hits.push(("deleted-rows", 1));
        if !dry {
            c.execute_batch("VACUUM")?;
        }
    }
    Ok(Scrubbed {
        path: path.into(),
        hits,
    })
}

/// Mask the secrets in one file (or only count them with `dry`). With `pii` (the whole-machine
/// run) also personal data, and both on bytes, so binary files count too. SQLite databases go
/// through SQL (`scrub_sqlite`); their -wal/-shm/-journal files are never written.
pub fn scrub_file(path: &Path, dry: bool, pii: bool) -> Result<Scrubbed> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if ["-wal", "-shm", "-journal"]
        .iter()
        .any(|x| name.ends_with(x))
    {
        return Ok(Scrubbed {
            path: path.into(),
            hits: Vec::new(),
        });
    }
    let bytes = std::fs::read(path)?;
    if bytes.starts_with(b"SQLite format 3\0") {
        return scrub_sqlite(path, dry, pii);
    }
    let spans = mask_spans(&bytes, pii);
    let mut hits: Vec<(&'static str, usize)> = Vec::new();
    add_hits(&mut hits, &spans);
    if !dry && !spans.is_empty() {
        let mut f = std::fs::OpenOptions::new().write(true).open(path)?;
        for (_, r) in &spans {
            f.seek(SeekFrom::Start(r.start as u64))?;
            f.write_all(&vec![b'*'; r.end - r.start])?;
        }
        f.sync_all()?;
    }
    Ok(Scrubbed {
        path: path.into(),
        hits,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_round_trip() {
        let st = State::Done {
            checked: 3,
            files: vec![("/a b/c.jsonl".into(), 2)],
            rules: vec![("tailscale-key".into(), 2)],
        };
        match parse_porcelain(&porcelain(&st)).unwrap() {
            State::Done {
                checked,
                files,
                rules,
            } => {
                assert_eq!((checked, files.len(), rules[0].1), (3, 1, 2));
                assert_eq!(files[0].0, "/a b/c.jsonl");
            }
            State::Failed(_) => panic!(),
        }
        assert!(parse_porcelain("garbage").is_none());
    }

    #[test]
    fn masks_in_place_same_size_and_finds_folder_files() {
        let dir = std::env::temp_dir().join(format!("sb-scrub-{}", std::process::id()));
        let uid = "abcd1234-0000-1111-2222-333344445555";
        let sub = dir.join("proj").join(uid);
        std::fs::create_dir_all(&sub).unwrap();
        let key = format!("tskey-auth-{}-{}", "kQ3x9Z", "Rt5".repeat(8));
        let line = format!("{{\"text\":\"use {key} here\"}}\n");
        let f = dir.join("proj").join(format!("{uid}.jsonl"));
        std::fs::write(&f, &line).unwrap();
        std::fs::write(sub.join("tool.txt"), "nothing secret").unwrap();
        std::fs::write(dir.join("proj").join("other.jsonl"), &line).unwrap();
        let files = files_of(uid, std::slice::from_ref(&dir));
        assert_eq!(files.len(), 2);
        let dry = scrub_file(&f, true, false).unwrap();
        assert_eq!(dry.hits, vec![("tailscale-key", 1)]);
        assert_eq!(std::fs::read_to_string(&f).unwrap(), line);
        scrub_file(&f, false, false).unwrap();
        let after = std::fs::read_to_string(&f).unwrap();
        assert_eq!(after.len(), line.len());
        assert!(!after.contains(&key) && after.contains(&"*".repeat(key.len())));
        assert!(serde_json::from_str::<serde_json::Value>(after.trim()).is_ok());
        // the other chat is untouched
        assert_eq!(
            std::fs::read_to_string(dir.join("proj").join("other.jsonl")).unwrap(),
            line
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn sqlite_is_masked_with_sql_and_stays_valid() {
        let dir = std::env::temp_dir().join(format!("sb-scrub-db-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("store.db");
        let npm = format!("npm_{}", "aB3".repeat(12));
        {
            let c = rusqlite::Connection::open(&f).unwrap();
            c.execute_batch("CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB); CREATE TABLE kv (k TEXT, v TEXT);")
                .unwrap();
            // big values, so they spill into overflow pages (where 0.7.3 broke the pointers)
            let big = format!(
                "{} {npm} write to a.b@example.org {}",
                "x".repeat(9000),
                "y".repeat(9000)
            );
            for i in 0..20 {
                c.execute(
                    "INSERT INTO blobs VALUES (?1, ?2)",
                    rusqlite::params![i.to_string(), big.as_bytes()],
                )
                .unwrap();
                c.execute(
                    "INSERT INTO kv VALUES (?1, ?2)",
                    rusqlite::params![i.to_string(), big],
                )
                .unwrap();
            }
        }
        let dry = scrub_file(&f, true, true).unwrap();
        assert!(dry.hits.contains(&("npm-token", 40)), "{:?}", dry.hits);
        scrub_file(&f, false, true).unwrap();
        let c = rusqlite::Connection::open(&f).unwrap();
        let ok: String = c
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok");
        let v: String = c
            .query_row("SELECT v FROM kv LIMIT 1", [], |r| r.get(0))
            .unwrap();
        assert!(!v.contains(&npm) && v.len() > 18000);
        let raw = std::fs::read(&f).unwrap();
        assert!(
            !raw.windows(npm.len()).any(|w| w == npm.as_bytes()),
            "old value left in the file"
        );
        drop(c);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn deleted_rows_with_a_secret_are_vacuumed() {
        let dir = std::env::temp_dir().join(format!("sb-scrub-vac-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("state.vscdb");
        let key = format!("sk-or-v1-{}", "0f".repeat(32));
        {
            let c = rusqlite::Connection::open(&f).unwrap();
            c.execute_batch("CREATE TABLE kv (k TEXT, v TEXT);")
                .unwrap();
            for i in 0..50 {
                c.execute(
                    "INSERT INTO kv VALUES (?1, ?2)",
                    rusqlite::params![i, format!("{} {key} {}", "a".repeat(3000), i)],
                )
                .unwrap();
            }
            c.execute("DELETE FROM kv", []).unwrap();
        }
        let raw = std::fs::read(&f).unwrap();
        assert!(
            raw.windows(key.len()).any(|w| w == key.as_bytes()),
            "test needs the deleted value in the file"
        );
        let dry = scrub_file(&f, true, true).unwrap();
        assert_eq!(dry.hits, vec![("deleted-rows", 1)]);
        scrub_file(&f, false, true).unwrap();
        let raw = std::fs::read(&f).unwrap();
        assert!(!raw.windows(key.len()).any(|w| w == key.as_bytes()));
        assert!(
            scrub_file(&f, true, true).unwrap().hits.is_empty(),
            "runs once only"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
