//! Plan limits of the coding agents, read without touching any token:
//! - Claude: Claude Code hands its status line `rate_limits` (5-hour and weekly, % used, reset).
//!   `sb statusline-capture` is that status line: it keeps only those numbers in
//!   ~/.local/share/scrollback/limits/claude.json (chat-sync collects the folder) and prints a short line.
//! - Codex: `codex app-server` answers `account/rateLimits/read` with Codex's own login; sb only
//!   reads the answer. The Codex chat files carry readings too (parse.rs, table rate_limits).
//!
//! Readings go into `account_limits`. The limits belong to the account, not to a machine, so the
//! newest reading from any machine is the one shown.
use anyhow::{Context, Result, anyhow, bail};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Reading {
    pub machine: String,
    pub window_minutes: i64,
    pub used_percent: f64,
    pub resets_at: i64,
    pub plan: String,
    /// e.g. "2 free resets available"
    pub note: String,
    pub seen: i64,
}

pub fn ensure(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS account_limits(
           tool TEXT, machine TEXT, window_minutes INTEGER, used_percent REAL, resets_at INTEGER,
           plan TEXT, note TEXT, seen INTEGER, PRIMARY KEY(tool, machine, window_minutes));",
    )?;
    Ok(())
}

/// Replace `tool`'s readings from `machine` with these (one snapshot), unless what is stored is newer.
pub fn store(c: &Connection, tool: &str, machine: &str, rs: &[Reading]) -> Result<bool> {
    ensure(c)?;
    let Some(seen) = rs.iter().map(|r| r.seen).max() else {
        return Ok(false);
    };
    let have: Option<i64> = c.query_row(
        "SELECT max(seen) FROM account_limits WHERE tool=?1 AND machine=?2",
        params![tool, machine],
        |r| r.get(0),
    )?;
    if have.is_some_and(|h| h >= seen) {
        return Ok(false);
    }
    c.execute(
        "DELETE FROM account_limits WHERE tool=?1 AND machine=?2",
        params![tool, machine],
    )?;
    for r in rs {
        c.execute(
            "INSERT OR REPLACE INTO account_limits(tool, machine, window_minutes, used_percent, resets_at, plan, note, seen)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![tool, machine, r.window_minutes, r.used_percent, r.resets_at, r.plan, r.note, r.seen],
        )?;
    }
    Ok(true)
}

/// The newest snapshot of `tool` (all its windows), from whichever machine read it last.
pub fn newest(c: &Connection, tool: &str) -> Result<Vec<Reading>> {
    ensure(c)?;
    let rows = c
        .prepare(
            "SELECT machine, window_minutes, used_percent, resets_at, coalesce(plan,''), coalesce(note,''), seen
             FROM account_limits WHERE tool=?1 AND machine =
               (SELECT machine FROM account_limits WHERE tool=?1 ORDER BY seen DESC LIMIT 1)
             ORDER BY window_minutes",
        )?
        .query_map([tool], |r| {
            Ok(Reading {
                machine: r.get(0)?,
                window_minutes: r.get(1)?,
                used_percent: r.get(2)?,
                resets_at: r.get(3)?,
                plan: r.get(4)?,
                note: r.get(5)?,
                seen: r.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

// ---------- Claude: the status line ----------

fn epoch(v: &Value) -> Option<i64> {
    v.as_i64()
        .or_else(|| v.as_f64().map(|f| f as i64))
        .or_else(|| {
            v.as_str()
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|d| d.timestamp())
        })
}

/// (window minutes, % used, resets at) from Claude Code's status-line input.
pub fn claude_windows(v: &Value) -> Vec<(i64, f64, i64)> {
    let mut out = Vec::new();
    for (k, m) in [("five_hour", 300), ("seven_day", 10080)] {
        let Some(w) = v.pointer(&format!("/rate_limits/{k}")) else {
            continue;
        };
        let Some(p) = w.get("used_percentage").and_then(Value::as_f64) else {
            continue;
        };
        out.push((m, p, w.get("resets_at").and_then(epoch).unwrap_or(0)));
    }
    out
}

fn short(m: i64) -> String {
    match m {
        300 => "5h".into(),
        10080 => "week".into(),
        m if m % 1440 == 0 => format!("{}d", m / 1440),
        m => format!("{}h", m / 60),
    }
}

fn hhmm(t: i64, now: i64) -> String {
    use chrono::TimeZone;
    let Some(d) = chrono::Local.timestamp_opt(t, 0).single() else {
        return String::new();
    };
    if t - now < 20 * 3600 {
        d.format("%H:%M").to_string()
    } else {
        d.format("%d/%m %H:%M").to_string()
    }
}

/// The line Claude Code shows: model · 5h 23% (resets 14:00) · week 41%
pub fn status_text(v: &Value, w: &[(i64, f64, i64)], now: i64) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(m) = v.pointer("/model/display_name").and_then(Value::as_str) {
        parts.push(m.to_string());
    }
    for (m, p, r) in w {
        let reset = if *r > now {
            format!(" (resets {})", hhmm(*r, now))
        } else {
            String::new()
        };
        parts.push(format!(
            "{} {:.0}%{}",
            short(*m),
            p,
            if *m == 300 { reset } else { String::new() }
        ));
    }
    parts.join(" · ")
}

/// `sb statusline-capture`: Claude Code's status line. Never fails: a status line must always print.
pub fn statusline_capture() -> Result<()> {
    let mut s = String::new();
    let _ = std::io::stdin().read_to_string(&mut s);
    let v: Value = serde_json::from_str(&s).unwrap_or(Value::Null);
    let now = chrono::Utc::now().timestamp();
    let w = claude_windows(&v);
    if !w.is_empty() {
        let _ = save_claude(&crate::xdg::data().join("limits"), &w, now);
    }
    println!("{}", status_text(&v, &w, now));
    Ok(())
}

fn save_claude(dir: &Path, w: &[(i64, f64, i64)], now: i64) -> Result<()> {
    std::fs::create_dir_all(dir)?;
    let windows: Vec<Value> = w
        .iter()
        .map(|(m, p, r)| json!({"window_minutes": m, "used_percent": p, "resets_at": r}))
        .collect();
    let f = dir.join("claude.json");
    let tmp = dir.join(format!(".claude.json.{}", std::process::id()));
    std::fs::write(
        &tmp,
        json!({"tool": "claude", "seen": now, "windows": windows}).to_string(),
    )?;
    std::fs::rename(&tmp, &f)?;
    Ok(())
}

fn read_claude(f: &Path, machine: &str) -> Result<Vec<Reading>> {
    let v: Value = serde_json::from_str(&std::fs::read_to_string(f)?)?;
    let seen = v.get("seen").and_then(Value::as_i64).context("no seen")?;
    Ok(v.get("windows")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|w| {
            Some(Reading {
                machine: machine.into(),
                window_minutes: w.get("window_minutes")?.as_i64()?,
                used_percent: w.get("used_percent")?.as_f64()?,
                resets_at: w.get("resets_at").and_then(Value::as_i64).unwrap_or(0),
                seen,
                ..Default::default()
            })
        })
        .collect())
}

/// `sb index`: the captured Claude readings under <root>/<machine>/limits/claude.json.
pub fn index_files(c: &Connection, root: &Path) -> Result<usize> {
    let mut n = 0;
    for m in std::fs::read_dir(root)?.filter_map(|e| e.ok()) {
        let f = m.path().join("limits/claude.json");
        if !f.is_file() {
            continue;
        }
        let machine = m.file_name().to_string_lossy().into_owned();
        if let Ok(rs) = read_claude(&f, &machine)
            && store(c, "claude", &machine, &rs)?
        {
            n += 1;
        }
    }
    Ok(n)
}

// ---------- Codex: the app-server ----------

/// Readings from the result of `account/rateLimits/read`.
pub fn parse_codex(res: &Value, machine: &str, now: i64) -> Vec<Reading> {
    let rl = &res["rateLimits"];
    let plan = rl["planType"].as_str().unwrap_or("").to_string();
    let mut notes = Vec::new();
    if let Some(n) = res
        .pointer("/rateLimitResetCredits/availableCount")
        .and_then(Value::as_i64)
        .filter(|n| *n > 0)
    {
        notes.push(format!(
            "{n} free full reset{} available",
            if n == 1 { "" } else { "s" }
        ));
    }
    if rl.pointer("/credits/hasCredits").and_then(Value::as_bool) == Some(true) {
        notes.push(format!(
            "credits {}",
            rl.pointer("/credits/balance")
                .and_then(Value::as_str)
                .unwrap_or("?")
        ));
    }
    let note = notes.join(" · ");
    ["primary", "secondary"]
        .iter()
        .filter_map(|k| {
            let w = rl.get(*k).filter(|w| w.is_object())?;
            Some(Reading {
                machine: machine.into(),
                window_minutes: w.get("windowDurationMins")?.as_i64()?,
                used_percent: w.get("usedPercent")?.as_f64()?,
                resets_at: w.get("resetsAt").and_then(epoch).unwrap_or(0),
                plan: plan.clone(),
                note: note.clone(),
                seen: now,
            })
        })
        .collect()
}

/// Ask `codex app-server` (Codex's own login; read-only sandbox, never asks) for the limits.
pub fn codex_live(timeout: Duration) -> Result<Vec<Reading>> {
    let mut child = Command::new("codex")
        .args(["-s", "read-only", "-a", "never", "app-server"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("codex is not installed here")?;
    let mut stdin = child.stdin.take().context("codex stdin")?;
    let stdout = child.stdout.take().context("codex stdout")?;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(|l| l.ok()) {
            if let Ok(v) = serde_json::from_str::<Value>(&line)
                && v.get("id").and_then(Value::as_i64) == Some(2)
            {
                let _ = tx.send(v);
                return;
            }
        }
    });
    let hello = json!({"id": 1, "method": "initialize",
        "params": {"clientInfo": {"name": "scrollback", "version": env!("CARGO_PKG_VERSION")}}});
    let msgs = [
        hello,
        json!({"method": "initialized"}),
        json!({"id": 2, "method": "account/rateLimits/read"}),
    ];
    let mut sent = Ok(());
    for m in msgs {
        sent = sent.and_then(|_| writeln!(stdin, "{m}"));
    }
    let _ = stdin.flush();
    let answer = rx.recv_timeout(timeout);
    drop(stdin);
    let _ = child.kill();
    let _ = child.wait();
    sent.context("codex app-server")?;
    let v = answer.map_err(|_| {
        anyhow!(
            "codex app-server did not answer within {}s",
            timeout.as_secs()
        )
    })?;
    if let Some(e) = v.get("error") {
        bail!(
            "codex: {}",
            e.get("message").and_then(Value::as_str).unwrap_or("error")
        );
    }
    let now = chrono::Utc::now().timestamp();
    let rs = parse_codex(&v["result"], &crate::resume::this_machine(), now);
    if rs.is_empty() {
        bail!("codex is not logged in with a ChatGPT plan here (no limits in its answer)");
    }
    Ok(rs)
}

/// A live Codex reading into the index. Ok(false): nothing new.
pub fn refresh_codex(c: &Connection) -> Result<bool> {
    let rs = codex_live(Duration::from_secs(15))?;
    store(c, "codex", &crate::resume::this_machine(), &rs)
}

/// Seconds since this machine's last live Codex reading (None: never).
pub fn codex_age(c: &Connection) -> Option<i64> {
    ensure(c).ok()?;
    let t: Option<i64> = c
        .query_row(
            "SELECT max(seen) FROM account_limits WHERE tool='codex' AND machine=?1",
            [crate::resume::this_machine()],
            |r| r.get(0),
        )
        .ok()?;
    t.map(|t| chrono::Utc::now().timestamp() - t)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_status_line_input() {
        let v = json!({"model": {"display_name": "Opus"},
            "rate_limits": {"five_hour": {"used_percentage": 23.4, "resets_at": 2000000000},
                            "seven_day": {"used_percentage": 41, "resets_at": 2000300000}}});
        let w = claude_windows(&v);
        assert_eq!(w, vec![(300, 23.4, 2000000000), (10080, 41.0, 2000300000)]);
        let t = status_text(&v, &w, 1999990000);
        assert!(t.starts_with("Opus · 5h 23% (resets "), "{t}");
        assert!(t.ends_with(" · week 41%"), "{t}");
        // no rate_limits (API key, or before the first answer): only the model
        assert_eq!(
            status_text(&json!({"model": {"display_name": "Opus"}}), &[], 0),
            "Opus"
        );
    }

    #[test]
    fn codex_answer() {
        let res = json!({"rateLimits": {"primary": {"usedPercent": 12, "windowDurationMins": 10080, "resetsAt": 1796930059},
            "secondary": null, "credits": {"hasCredits": false, "balance": "0"}, "planType": "plus"},
            "rateLimitResetCredits": {"availableCount": 2}});
        let rs = parse_codex(&res, "box", 5);
        assert_eq!(rs.len(), 1);
        assert_eq!(
            (rs[0].window_minutes, rs[0].used_percent, rs[0].resets_at),
            (10080, 12.0, 1796930059)
        );
        assert_eq!(rs[0].plan, "plus");
        assert_eq!(rs[0].note, "2 free full resets available");
    }

    #[test]
    fn store_keeps_the_newest_snapshot() {
        let c = Connection::open_in_memory().unwrap();
        let r = |m: &str, w: i64, seen: i64| Reading {
            machine: m.into(),
            window_minutes: w,
            used_percent: 1.0,
            seen,
            ..Default::default()
        };
        assert!(store(&c, "claude", "a", &[r("a", 300, 10), r("a", 10080, 10)]).unwrap());
        assert!(!store(&c, "claude", "a", &[r("a", 300, 9)]).unwrap()); // older: ignored
        assert!(store(&c, "claude", "b", &[r("b", 300, 20)]).unwrap());
        let n = newest(&c, "claude").unwrap();
        assert_eq!(n.len(), 1);
        assert_eq!(n[0].machine, "b");
        let dir = std::env::temp_dir().join(format!("sb-limits-test-{}", std::process::id()));
        save_claude(&dir.join("m1/limits"), &[(300, 5.0, 7)], 30).unwrap();
        assert_eq!(index_files(&c, &dir).unwrap(), 1);
        assert_eq!(newest(&c, "claude").unwrap()[0].machine, "m1");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
