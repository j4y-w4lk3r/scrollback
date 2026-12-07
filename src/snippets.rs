//! Snippets: every shell command an agent ran (Claude Bash, Codex shell / exec_command), with
//! whether it worked, searchable. `sb cmd WORDS` and the `cmd:` search scope. Commands are masked like
//! the rest of the index.
use anyhow::Result;
use rusqlite::Connection;
use std::io::Write;
use std::process::{Command, Stdio};

#[derive(Debug, Clone)]
pub struct Snip {
    pub cmd: String,
    /// Some(true) worked, Some(false) failed, None = no result seen
    pub ok: Option<bool>,
    pub ts: String,
    pub session: i64,
    pub title: String,
    pub machine: String,
    /// how many times this exact command was run
    pub runs: i64,
}

/// Commands containing all `words` (case-insensitive), one row per distinct command:
/// ones that worked first, newest first.
pub fn search(c: &Connection, words: &[&str], limit: usize) -> Result<Vec<Snip>> {
    let mut cond = String::new();
    let mut args: Vec<String> = Vec::new();
    for w in words.iter().filter(|w| !w.is_empty()) {
        args.push(format!(
            "%{}%",
            w.replace('\\', "\\\\")
                .replace('%', "\\%")
                .replace('_', "\\_")
        ));
        cond.push_str(&format!(" AND k.cmd LIKE ?{} ESCAPE '\\'", args.len()));
    }
    let sql = format!(
        "WITH k AS (SELECT cmd, session, ts, ok FROM commands)
         SELECT k.cmd, max(coalesce(k.ok, -1)) AS best, max(k.ts) AS last, count(*),
                (SELECT session FROM commands c2 WHERE c2.cmd=k.cmd ORDER BY c2.ts DESC LIMIT 1) AS sid
         FROM k WHERE 1=1 {cond}
         GROUP BY k.cmd
         ORDER BY best=1 DESC, last DESC
         LIMIT {limit}"
    );
    let mut st = c.prepare(&sql)?;
    let rows = st
        .query_map(rusqlite::params_from_iter(args.iter()), |r| {
            let best: i64 = r.get(1)?;
            Ok((
                r.get::<_, String>(0)?,
                best,
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut out = Vec::new();
    for (cmd, best, ts, runs, sid) in rows {
        let (title, machine) = c
            .query_row(
                "SELECT coalesce(nullif(custom_title,''), nullif(ai_title,''), title), machine FROM sessions WHERE id=?1",
                [sid],
                |r| Ok((r.get::<_, Option<String>>(0)?.unwrap_or_default(), r.get::<_, String>(1)?)),
            )
            .unwrap_or_default();
        out.push(Snip {
            cmd,
            ok: match best {
                1 => Some(true),
                0 => Some(false),
                _ => None,
            },
            ts,
            session: sid,
            title,
            machine,
            runs,
        });
    }
    Ok(out)
}

pub fn mark(ok: Option<bool>) -> &'static str {
    match ok {
        Some(true) => "ok",
        Some(false) => "failed",
        None => "?",
    }
}

/// Copy to the clipboard: wl-copy (Wayland), pbcopy (macOS), else OSC 52 through the terminal
/// (works over SSH in most terminals). Returns how it was copied.
pub fn copy(text: &str) -> Result<&'static str> {
    let try_cmd = |bin: &str, args: &[&str]| -> bool {
        let Ok(mut ch) = Command::new(bin)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return false;
        };
        if let Some(mut i) = ch.stdin.take() {
            let _ = i.write_all(text.as_bytes());
        }
        ch.wait().map(|s| s.success()).unwrap_or(false)
    };
    if std::env::var_os("WAYLAND_DISPLAY").is_some() && try_cmd("wl-copy", &[]) {
        return Ok("wl-copy");
    }
    if cfg!(target_os = "macos")
        && std::env::var_os("SSH_CONNECTION").is_none()
        && try_cmd("pbcopy", &[])
    {
        return Ok("pbcopy");
    }
    let b64 = base64(text.as_bytes());
    let mut o = std::io::stdout();
    write!(o, "\x1b]52;c;{b64}\x07")?;
    o.flush()?;
    Ok("terminal (OSC 52)")
}

fn base64(b: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for ch in b.chunks(3) {
        let n = (ch[0] as u32) << 16
            | (*ch.get(1).unwrap_or(&0) as u32) << 8
            | *ch.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= ch.len() {
                s.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    #[test]
    fn search_prefers_working_and_newest() {
        let dir = std::env::temp_dir().join(format!("sb-snip-{}", std::process::id()));
        let c = crate::db::open(&dir.join("t.db")).unwrap();
        c.execute(
            "INSERT INTO sessions(uid, tool, machine, project, title, started, ended, n_msgs, redacted) VALUES ('u','claude','box','/p','Backups','x','x',1,0)",
            [],
        )
        .unwrap();
        let sid = c.last_insert_rowid();
        for (ts, cmd, ok) in [
            ("2026-01-01", "wd-sync --dry", Some(0)),
            ("2026-01-02", "wd-sync", Some(1)),
            ("2026-01-03", "wd-sync --dry", Some(0)),
            ("2026-01-04", "ls", None),
        ] {
            c.execute(
                "INSERT INTO commands(session, ts, cmd, ok) VALUES (?1,?2,?3,?4)",
                params![sid, ts, cmd, ok],
            )
            .unwrap();
        }
        let r = search(&c, &["WD-SYNC"], 10).unwrap();
        assert_eq!(
            r.iter()
                .map(|s| (s.cmd.as_str(), s.ok, s.runs))
                .collect::<Vec<_>>(),
            [
                ("wd-sync", Some(true), 1),
                ("wd-sync --dry", Some(false), 2)
            ]
        );
        assert_eq!(r[0].title, "Backups");
        assert_eq!(search(&c, &[], 10).unwrap().len(), 3);
        assert!(search(&c, &["%"], 10).unwrap().is_empty());
        assert_eq!(base64(b"hi!"), "aGkh");
        assert_eq!(base64(b"hi"), "aGk=");
        std::fs::remove_dir_all(dir).ok();
    }
}
