//! TickTick through the `ttcli` command (read tasks, add one). The list comes from
//! `ticktick_list = …` in ~/.config/scrollback/config (default: Inbox).
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use std::process::Command;

pub fn list_name() -> String {
    crate::resume::config("ticktick_list").unwrap_or_else(|| "Inbox".into())
}

fn bin() -> String {
    for p in [
        dirs::home_dir().map(|h| h.join(".local/bin/ttcli")),
        dirs::home_dir().map(|h| h.join("go/bin/ttcli")),
    ]
    .into_iter()
    .flatten()
    {
        if p.is_file() {
            return p.to_string_lossy().into_owned();
        }
    }
    "ttcli".into()
}

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub open: bool,
    /// local time
    pub due: Option<DateTime<Local>>,
    pub id: String,
    pub title: String,
}

/// Parse `ttcli tasks LIST` output (due times there are UTC: "HH:MM YYYY-MM-DD" or "-").
pub fn parse_tasks(out: &str) -> Vec<Task> {
    let mut v = Vec::new();
    for l in out.lines() {
        let t: Vec<&str> = l.split_whitespace().collect();
        if t.len() < 5 || !(t[0] == "open" || t[0] == "done") {
            continue;
        }
        let (due, rest) = if t[2] == "-" {
            (None, 3)
        } else if t.len() >= 6 {
            let d = NaiveDateTime::parse_from_str(&format!("{} {}", t[3], t[2]), "%Y-%m-%d %H:%M")
                .ok()
                .map(|n| Utc.from_utc_datetime(&n).with_timezone(&Local));
            (d, 4)
        } else {
            continue;
        };
        if rest >= t.len() {
            continue;
        }
        let id = t[rest].to_string();
        // the title keeps its own spacing: everything after the id
        let title = l
            .split_once(&id)
            .map(|(_, r)| r.trim().to_string())
            .unwrap_or_default();
        v.push(Task {
            open: t[0] == "open",
            due,
            id,
            title,
        });
    }
    v
}

pub fn tasks() -> Result<Vec<Task>> {
    let o = Command::new(bin())
        .args(["tasks", &list_name()])
        .output()
        .context("run ttcli (is it installed here?)")?;
    if !o.status.success() {
        bail!(
            "ttcli tasks failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(parse_tasks(&String::from_utf8_lossy(&o.stdout)))
}

/// Add a task (with a note); returns ttcli's answer.
pub fn add(title: &str, note: &str) -> Result<String> {
    let mut args = vec![
        "add".to_string(),
        title.to_string(),
        "-p".into(),
        list_name(),
    ];
    if !note.is_empty() {
        args.extend(["-n".into(), note.to_string()]);
    }
    let o = Command::new(bin())
        .args(&args)
        .output()
        .context("run ttcli (is it installed here?)")?;
    if !o.status.success() {
        bail!(
            "ttcli add failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Set a task's due date/time (local).
pub fn due(id: &str, date: &str, time: &str) -> Result<()> {
    let o = Command::new(bin())
        .args(["due", id, "-d", date, "-t", time])
        .output()
        .context("run ttcli")?;
    if !o.status.success() {
        bail!(
            "ttcli due failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(())
}

/// Replace a task's note.
pub fn set_note(id: &str, note: &str) -> Result<()> {
    let o = Command::new(bin())
        .args(["edit", id, "-n", note])
        .output()
        .context("run ttcli")?;
    if !o.status.success() {
        bail!(
            "ttcli edit failed: {}",
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(())
}

/// The id in ttcli's "added task ID" answer.
pub fn added_id(answer: &str) -> Option<String> {
    answer
        .split_whitespace()
        .rev()
        .find(|w| w.len() >= 20 && w.chars().all(|c| c.is_ascii_hexdigit()))
        .map(String::from)
}

/// Lowercase words of 3+ letters.
fn toks(s: &str) -> std::collections::HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(|w| w.to_lowercase())
        .collect()
}

/// Do two titles say about the same thing? (word overlap)
pub fn similar(a: &str, b: &str) -> bool {
    let (x, y) = (toks(a), toks(b));
    if x.is_empty() || y.is_empty() {
        return false;
    }
    let inter = x.intersection(&y).count() as f64;
    inter / (x.len().min(y.len()) as f64) >= 0.6 || inter / (x.union(&y).count() as f64) >= 0.5
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ttcli_tasks() {
        let out = "STATUS  PRIO  DUE               ID                        TITLE
open    -     09:00 2027-01-25  0123456789abcdef01234567  [8] Rotate the key  [15m]
open    -     -                 89abcdef0123456789abcdef  [9] Write the docs
done    -     15:30 2026-11-13  fedcba9876543210fedcba98  [1] Old task";
        let t = parse_tasks(out);
        assert_eq!(t.len(), 3);
        assert_eq!(t[0].id, "0123456789abcdef01234567");
        assert_eq!(t[0].title, "[8] Rotate the key  [15m]");
        let utc = Utc.with_ymd_and_hms(2027, 1, 25, 9, 0, 0).unwrap();
        assert_eq!(t[0].due, Some(utc.with_timezone(&Local)));
        assert_eq!(
            (t[1].due, t[1].title.as_str()),
            (None, "[9] Write the docs")
        );
        assert!(!t[2].open);
        assert_eq!(
            added_id("✓ added task 00112233445566778899aabb").as_deref(),
            Some("00112233445566778899aabb")
        );
    }

    #[test]
    fn similar_titles() {
        assert!(similar(
            "Rotate the Cursor API key",
            "[8] Rotate Cursor API key (expires 2027-02-07)"
        ));
        assert!(!similar(
            "Set up file sync for the notes",
            "Rotate Cursor API key"
        ));
    }
}
