//! `sb doctor`: one screen with the health of everything sb depends on: every machine (reachable,
//! sb version), the last sync and the chat-sync runs on the primary, secrets, the index.
use crate::out::{bad, dim, ok, warn};
use crate::{carry, db, machines, resume};
use anyhow::Result;
use rusqlite::Connection;
use std::time::Duration;

/// On the primary: chat-sync's last run, the timer's next one, failed and all runs in 24 h.
const SYNC_SH: &str = r#"export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
command -v systemctl >/dev/null || { echo "unit=none"; exit 0; }
systemctl --user cat chat-sync.service >/dev/null 2>&1 || { echo "unit=none"; exit 0; }
echo "result=$(systemctl --user show chat-sync.service -p Result --value)"
echo "state=$(systemctl --user show chat-sync.service -p ActiveState --value)"
t=$(systemctl --user show chat-sync.service -p ExecMainExitTimestamp --value)
[ -n "$t" ] && echo "last=$(date -d "$t" '+%d/%m/%Y %H:%M' 2>/dev/null)"
n=$(systemctl --user list-timers chat-sync.timer --no-legend 2>/dev/null | awk 'NR==1{print $2, $3}')
[ -n "$n" ] && echo "next=$(date -d "$n" '+%H:%M' 2>/dev/null)"
j=$(journalctl --user -u chat-sync.service --since -24h --no-pager -o cat 2>/dev/null)
echo "runs=$(printf '%s\n' "$j" | grep -c '^Starting ')"
echo "failed=$(printf '%s\n' "$j" | grep -c 'Failed with result')"
echo "skipped=$(printf '%s\n' "$j" | grep -cE 'offline|!!')"
"#;

fn kv<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .find_map(|l| l.strip_prefix(key).and_then(|r| r.strip_prefix('=')))
        .map(str::trim)
        .filter(|v| !v.is_empty())
}

fn ago(rfc: &str) -> Option<(i64, String)> {
    let t = chrono::DateTime::parse_from_rfc3339(rfc).ok()?;
    let mins = (chrono::Utc::now() - t.with_timezone(&chrono::Utc))
        .num_minutes()
        .max(0);
    Some((
        mins,
        t.with_timezone(&chrono::Local)
            .format("%d/%m/%Y %H:%M")
            .to_string(),
    ))
}

/// The short version for the list's title bar: only what needs you, in a few words each
/// ("chat-sync failed", "laptop has sb 0.6.6"). A machine that is just offline is not a problem here.
pub fn quick_problems(c: &Connection) -> Vec<String> {
    let here = resume::this_machine();
    let primary = db::meta(c, "primary")
        .filter(|_| db::is_replica(c))
        .unwrap_or_else(|| here.clone());
    let mine = env!("CARGO_PKG_VERSION");
    let names = machines::names(c).unwrap_or_default();
    let probes: Vec<_> = names
        .into_iter()
        .map(|m| {
            std::thread::spawn(move || {
                let r = carry::sh_on(
                    &m,
                    r#""$HOME/.local/bin/scrollback" --version 2>/dev/null || echo none"#,
                    Vec::new(),
                    Duration::from_secs(20),
                );
                (m, r)
            })
        })
        .collect();
    let mut out = Vec::new();
    match carry::sh_on(&primary, SYNC_SH, Vec::new(), Duration::from_secs(20)) {
        Ok(o) if o.code == 0 => {
            let t = o.text();
            let result = kv(&t, "result").unwrap_or("success");
            if kv(&t, "unit") != Some("none")
                && kv(&t, "state") != Some("activating")
                && result != "success"
            {
                out.push("chat-sync failed".to_string());
            }
        }
        _ => {}
    }
    if let Some((mins, _)) = db::meta(c, "synced_at").as_deref().and_then(ago)
        && mins > 90
    {
        out.push(format!("no sync for {} h", mins / 60));
    }
    for p in probes {
        if let Ok((m, Ok(o))) = p.join()
            && o.code == 0
        {
            let v = o.text().trim().rsplit(' ').next().unwrap_or("").to_string();
            if v == "none" {
                out.push(format!("{m} has no sb"));
            } else if !v.is_empty() && v != mine {
                out.push(format!("{m} has sb {v}"));
            }
        }
    }
    out
}

pub fn run(c: &Connection) -> Result<()> {
    let here = resume::this_machine();
    let primary = db::meta(c, "primary")
        .filter(|_| db::is_replica(c))
        .unwrap_or_else(|| here.clone());
    let mirror = db::meta(c, "mirror")
        .and_then(|m| m.split(':').next().map(String::from))
        .unwrap_or_default();
    let mine = env!("CARGO_PKG_VERSION");
    println!(
        "\n sb doctor · {} · on {here}\n",
        chrono::Local::now().format("%d/%m/%Y %H:%M")
    );
    let mut problems = 0;

    // machines, all at once
    println!(" {}", dim("machines"));
    let names = machines::names(c)?;
    let probes: Vec<_> = names
        .iter()
        .map(|m| {
            let m = m.clone();
            std::thread::spawn(move || {
                let r = carry::sh_on(
                    &m,
                    r#""$HOME/.local/bin/scrollback" --version 2>/dev/null || echo none"#,
                    Vec::new(),
                    Duration::from_secs(20),
                );
                (m, r)
            })
        })
        .collect();
    let mw = names.iter().map(String::len).max().unwrap_or(4).max(7);
    for p in probes {
        let Ok((m, r)) = p.join() else { continue };
        let role = if m == primary {
            " (primary)"
        } else if m == mirror {
            " (mirror)"
        } else {
            ""
        };
        let line = match r {
            Ok(o) if o.code == 0 => {
                let v = o.text().trim().rsplit(' ').next().unwrap_or("").to_string();
                if v == "none" {
                    problems += 1;
                    format!("{}  {}", ok("✓ reached"), warn("no sb there"))
                } else if v == mine {
                    format!("{}  sb {v}", ok("✓ reached"))
                } else {
                    problems += 1;
                    format!(
                        "{}  sb {}",
                        ok("✓ reached"),
                        warn(&format!("{v} (this one is {mine}: sb update on {primary})"))
                    )
                }
            }
            Ok(o) => {
                problems += 1;
                bad(&format!(
                    "✗ {}",
                    o.stderr.trim().lines().last().unwrap_or("failed")
                ))
            }
            Err(e) => {
                problems += 1;
                bad(&format!("✗ not reached ({e:#})"))
            }
        };
        println!("   {m:<mw$}  {line}{}", dim(role));
    }

    // sync
    println!("\n {}", dim("sync"));
    match db::meta(c, "synced_at").as_deref().and_then(ago) {
        Some((mins, at)) => {
            let txt = format!("chats last collected {at} ({mins} min ago)");
            if mins > 90 {
                problems += 1;
                println!(
                    "   {}",
                    warn(&format!(
                        "{txt}: more than 1 h 30 min, is chat-sync running?"
                    ))
                );
            } else {
                println!("   {}", ok(&txt));
            }
        }
        None => println!(
            "   {}",
            dim("no sync time yet (comes with the next chat-sync run)")
        ),
    }
    match carry::sh_on(&primary, SYNC_SH, Vec::new(), Duration::from_secs(20)) {
        Ok(o) if o.code == 0 => {
            let t = o.text();
            if kv(&t, "unit") == Some("none") {
                println!("   {}", dim(&format!("no chat-sync service on {primary}")));
            } else {
                let result = kv(&t, "result").unwrap_or("?");
                let running = kv(&t, "state") == Some("activating");
                let last = kv(&t, "last").unwrap_or("never");
                let next = kv(&t, "next")
                    .map(|n| format!(", next at {n}"))
                    .unwrap_or_default();
                let status = if running {
                    warn("running now")
                } else if result == "success" {
                    ok("✓ ok")
                } else {
                    problems += 1;
                    bad(&format!("✗ {result}"))
                };
                println!("   chat-sync on {primary}: last run {last} {status}{next}");
                let (runs, failed, skipped) = (
                    kv(&t, "runs").unwrap_or("0"),
                    kv(&t, "failed").unwrap_or("0"),
                    kv(&t, "skipped").unwrap_or("0"),
                );
                let line = format!(
                    "last 24 h: {runs} runs, {failed} failed, {skipped} machine skips or errors"
                );
                if failed != "0" || skipped != "0" {
                    println!(
                        "   {}  {}",
                        warn(&line),
                        dim(&format!("(journalctl --user -u chat-sync on {primary})"))
                    );
                } else {
                    println!("   {}", ok(&line));
                }
            }
        }
        Ok(o) => {
            problems += 1;
            println!(
                "   {}",
                bad(&format!(
                    "✗ could not check chat-sync on {primary}: {}",
                    o.stderr.trim()
                ))
            );
        }
        Err(e) => {
            problems += 1;
            println!("   {}", bad(&format!("✗ {primary} not reached: {e:#}")));
        }
    }

    // secrets
    println!("\n {}", dim("secrets"));
    let open: i64 = c
        .query_row("SELECT count(*) FROM alarms WHERE ack=0", [], |r| r.get(0))
        .unwrap_or(0);
    let not_scrubbed = db::unscrubbed_alarm_uids(c).len();
    if open > 0 {
        problems += 1;
        println!(
            "   {}",
            bad(&format!(
                "✗ {open} open secret alarm(s): Inbox (2) in sb, or sb alarms"
            ))
        );
    } else {
        println!("   {}", ok("✓ no open secret alarms"));
    }
    if not_scrubbed > 0 {
        println!(
            "   {}",
            warn(&format!(
                "{not_scrubbed} chat(s) still hold a secret (red ! in the list): X there, or sb scrub --all"
            ))
        );
    } else {
        println!("   {}", ok("✓ every chat with a secret is scrubbed"));
    }

    // index
    println!("\n {}", dim("index"));
    // the same count as the list (one row per chat, no hidden or helper chats)
    let chats = db::sessions(c, None, db::Filter::default())
        .map(|v| v.len())
        .unwrap_or(0);
    let msgs: i64 = c
        .query_row("SELECT count(*) FROM messages", [], |r| r.get(0))
        .unwrap_or(0);
    let size = std::fs::metadata(db::default_db())
        .map(|m| m.len())
        .unwrap_or(0);
    let kind = if db::is_replica(c) {
        format!("read-only copy of {primary}'s index")
    } else {
        "the primary index".to_string()
    };
    println!(
        "   {chats} chats, {msgs} messages, {} MB · {kind}",
        size / 1_000_000
    );
    let extra: Vec<String> = resume::hosts_file()
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#') && l.contains(':'))
        .map(|l| l.split(':').next().unwrap_or("").trim().to_string())
        .collect();
    if !extra.is_empty() {
        println!(
            "   {}",
            dim(&format!("hosts file overrides: {}", extra.join(", ")))
        );
    }

    println!();
    if problems == 0 {
        println!(" {}", ok("✓ all good"));
    } else {
        println!(
            " {}",
            warn(&format!("{problems} thing(s) to look at (above)"))
        );
    }
    println!();
    Ok(())
}
