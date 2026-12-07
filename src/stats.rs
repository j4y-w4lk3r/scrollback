//! Token usage from the chat files: per tool and machine, Claude's 5-hour blocks, Codex's own
//! rate-limit readings, and the biggest chats. Only what the files really contain:
//! Claude Code writes token counts but no limit numbers; Codex writes both; Cursor writes neither.
use crate::when;
use anyhow::Result;
use chrono::{Local, TimeZone};
use ratatui::{
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
};
use rusqlite::{Connection, params};

const FIVE_H: i64 = 5 * 3600;

/// 1234 -> "1.2k", 12_345_678 -> "12.3M".
pub fn human(n: i64) -> String {
    let f = n as f64;
    match n.abs() {
        0..=999 => n.to_string(),
        1_000..=999_999 => format!("{:.1}k", f / 1e3),
        1_000_000..=999_999_999 => format!("{:.1}M", f / 1e6),
        _ => format!("{:.2}B", f / 1e9),
    }
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

fn local(epoch: i64) -> String {
    Local
        .timestamp_opt(epoch, 0)
        .single()
        .map(|d| d.format("%d/%m/%Y %H:%M").to_string())
        .unwrap_or_default()
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Totals {
    pub tool: String,
    pub machine: String,
    pub last_5h: i64,
    pub today: i64,
    pub week: i64,
    pub all: i64,
    pub input: i64,
    pub output: i64,
    pub cache_write: i64,
    pub cache_read: i64,
    pub calls: i64,
    /// newest usage seen (unix seconds)
    pub newest: i64,
}

/// A Claude 5-hour block: starts at the hour of the first call after the previous block ended.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Block {
    pub start: i64,
    pub tokens: i64,
    pub calls: i64,
    /// tokens per machine
    pub by_machine: Vec<(String, i64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CodexLimit {
    pub machine: String,
    pub name: String,
    pub used_percent: f64,
    pub window_minutes: i64,
    pub resets_at: i64,
    pub plan: String,
    pub seen: i64,
}

#[derive(Debug, Default)]
pub struct Stats {
    pub totals: Vec<Totals>,
    /// the newest Claude block (current if it hasn't ended yet)
    pub block: Option<Block>,
    pub codex_limits: Vec<CodexLimit>,
    /// e.g. "2 free full resets available" (live Codex reading)
    pub codex_note: String,
    /// Claude's plan limits as its status line saw them (sb statusline-capture)
    pub claude_limits: Vec<crate::limits::Reading>,
    /// (tokens, ended, tool, machine, title)
    pub top: Vec<(i64, String, String, String, String)>,
    pub cursor_chats: i64,
    pub now: i64,
}

/// Group Claude calls (epoch, machine, tokens), sorted by time, into 5-hour blocks; the last one.
pub fn last_block(calls: &[(i64, String, i64)]) -> Option<Block> {
    let mut cur: Option<Block> = None;
    for (t, m, tok) in calls {
        if cur.as_ref().is_none_or(|b| *t >= b.start + FIVE_H) {
            cur = Some(Block {
                start: t - t.rem_euclid(3600),
                ..Default::default()
            });
        }
        let b = cur.as_mut().expect("set above");
        b.tokens += tok;
        b.calls += 1;
        match b.by_machine.iter_mut().find(|(x, _)| x == m) {
            Some((_, n)) => *n += tok,
            None => b.by_machine.push((m.clone(), *tok)),
        }
    }
    cur
}

pub fn compute(c: &Connection) -> Result<Stats> {
    let now = now();
    let midnight = Local::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .and_then(|d| Local.from_local_datetime(&d).single())
        .map(|d| d.timestamp())
        .unwrap_or(now - 86400);
    let tot = "(u.input + u.output + u.cache_write + u.cache_read)";
    let sql = format!(
        "SELECT s.tool, s.machine,
                sum(CASE WHEN u.epoch >= ?1 THEN {tot} ELSE 0 END),
                sum(CASE WHEN u.epoch >= ?2 THEN {tot} ELSE 0 END),
                sum(CASE WHEN u.epoch >= ?3 THEN {tot} ELSE 0 END),
                sum({tot}), sum(u.input), sum(u.output), sum(u.cache_write), sum(u.cache_read), count(*), max(u.epoch)
         FROM usage u JOIN sessions s ON s.id = u.session
         GROUP BY 1, 2 ORDER BY 1, 2"
    );
    let totals = c
        .prepare(&sql)?
        .query_map(params![now - FIVE_H, midnight, now - 7 * 86400], |r| {
            Ok(Totals {
                tool: r.get(0)?,
                machine: r.get(1)?,
                last_5h: r.get(2)?,
                today: r.get(3)?,
                week: r.get(4)?,
                all: r.get(5)?,
                input: r.get(6)?,
                output: r.get(7)?,
                cache_write: r.get(8)?,
                cache_read: r.get(9)?,
                calls: r.get(10)?,
                newest: r.get::<_, Option<i64>>(11)?.unwrap_or(0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let calls = c
        .prepare(&format!(
            "SELECT u.epoch, s.machine, {tot} FROM usage u JOIN sessions s ON s.id = u.session
             WHERE s.tool = 'claude' AND u.epoch IS NOT NULL ORDER BY u.epoch"
        ))?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<Vec<(i64, String, i64)>>>()?;
    // the newest reading per window: the limits belong to the account, not to a machine, so an
    // older reading from another machine adds nothing (the machine is kept to say where it was read)
    let codex_limits = c
        .prepare(
            "SELECT s.machine, l.name, l.used_percent, l.window_minutes, l.resets_at, l.plan, max(l.epoch)
             FROM rate_limits l JOIN sessions s ON s.id = l.session
             GROUP BY l.window_minutes ORDER BY l.window_minutes",
        )?
        .query_map([], |r| {
            Ok(CodexLimit {
                machine: r.get(0)?,
                name: r.get(1)?,
                used_percent: r.get(2)?,
                window_minutes: r.get(3)?,
                resets_at: r.get(4)?,
                plan: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                seen: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // a live reading (codex app-server) is a whole snapshot: when it is newer, it replaces the
    // readings from the chat files (a window it doesn't list no longer applies)
    let live = crate::limits::newest(c, "codex")?;
    let chat_seen = codex_limits.iter().map(|l| l.seen).max().unwrap_or(0);
    let (codex_limits, codex_note) = match live.iter().map(|r| r.seen).max() {
        Some(t) if t >= chat_seen => (
            live.iter()
                .map(|r| CodexLimit {
                    machine: r.machine.clone(),
                    name: String::new(),
                    used_percent: r.used_percent,
                    window_minutes: r.window_minutes,
                    resets_at: r.resets_at,
                    plan: r.plan.clone(),
                    seen: r.seen,
                })
                .collect(),
            live.first().map(|r| r.note.clone()).unwrap_or_default(),
        ),
        _ => (codex_limits, String::new()),
    };
    let claude_limits = crate::limits::newest(c, "claude")?;
    let top = c
        .prepare(
            "SELECT tokens, ended, tool, machine, coalesce(nullif(trim(custom_title),''), nullif(trim(ai_title),''), title)
                    || CASE WHEN coalesce(helper,0)=1 THEN '  (helper chat)' ELSE '' END
             FROM sessions WHERE tokens > 0 ORDER BY tokens DESC LIMIT 10",
        )?
        .query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get(2)?,
                r.get(3)?,
                r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let cursor_chats = c.query_row(
        "SELECT count(*) FROM sessions WHERE tool='cursor'",
        [],
        |r| r.get(0),
    )?;
    Ok(Stats {
        totals,
        block: last_block(&calls),
        codex_limits,
        codex_note,
        claude_limits,
        top,
        cursor_chats,
        now,
    })
}

fn window_name(min: i64) -> String {
    match min {
        300 => "5-hour".into(),
        10080 => "weekly".into(),
        m if m % 1440 == 0 => format!("{}-day", m / 1440),
        m if m % 60 == 0 => format!("{}-hour", m / 60),
        m => format!("{m}-minute"),
    }
}

fn pct_color(p: f64) -> Color {
    if p >= 90.0 {
        Color::LightRed
    } else if p >= 70.0 {
        Color::Yellow
    } else {
        Color::LightGreen
    }
}

/// A bar like "████████░░░░░░░░ 50%".
fn bar(p: f64, w: usize) -> Span<'static> {
    let full = ((p.clamp(0.0, 100.0) / 100.0) * w as f64).round() as usize;
    Span::styled(
        format!("{}{} {p:>3.0}%", "█".repeat(full), "░".repeat(w - full)),
        Style::new().fg(pct_color(p)),
    )
}

const HEAD: Style = Style::new()
    .fg(Color::LightBlue)
    .add_modifier(Modifier::BOLD);

/// A section title on a horizontal line: "── Title ─────…" (the screen cuts it to its width;
/// `sb stats` cuts it to the terminal).
pub const RULE: &str = "──";

fn section(title: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled(format!("{RULE} "), Style::new().fg(Color::DarkGray)),
        Span::styled(title.to_string(), HEAD),
        Span::styled(
            format!(" {}", "─".repeat(400)),
            Style::new().fg(Color::DarkGray),
        ),
    ])
}

fn tool_color(t: &str) -> Color {
    match t {
        "claude" => Color::LightRed,
        "codex" => Color::LightGreen,
        _ => Color::LightBlue,
    }
}

/// The Stats tab (also printed by `sb stats`, without colors).
/// One limit window: tool, window, bar, reset, plan, when and where it was read.
#[allow(clippy::too_many_arguments)]
fn limit_line(
    tool: &str,
    minutes: i64,
    pct: f64,
    resets_at: i64,
    plan: &str,
    seen: i64,
    machine: &str,
    now: i64,
) -> Line<'static> {
    let (pct, reset) = if resets_at > now {
        (pct, format!("resets {}", local(resets_at)))
    } else {
        (0.0, "has reset since (0% now)".into())
    };
    let plan = if plan.is_empty() {
        String::new()
    } else {
        format!(" · plan {plan}")
    };
    Line::from(vec![
        Span::styled(format!("  {tool:<8}"), Style::new().fg(tool_color(tool))),
        Span::raw(format!("{:<8} ", window_name(minutes))),
        bar(pct, 20),
        Span::raw(format!(
            "  {reset}{plan} · read {} on {machine}",
            local(seen)
        )),
    ])
}

/// Only the "How close to the limits" part (sb limits).
pub fn limit_lines(s: &Stats) -> Vec<Line<'static>> {
    let all = lines(s);
    let end = all
        .iter()
        .skip(1)
        .position(|l| plain(l).trim().is_empty())
        .map(|i| i + 1)
        .unwrap_or(all.len());
    all.into_iter().take(end).collect()
}

pub fn lines(s: &Stats) -> Vec<Line<'static>> {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let mut out: Vec<Line<'static>> = Vec::new();
    let blank = |o: &mut Vec<Line<'static>>| o.push(Line::default());

    out.push(section("How close to the limits"));
    // Claude
    match &s.block {
        Some(b) if s.now < b.start + FIVE_H => {
            let left = (b.start + FIVE_H - s.now) / 60;
            let machines: Vec<String> = b
                .by_machine
                .iter()
                .map(|(m, n)| format!("{m} {}", human(*n)))
                .collect();
            out.push(Line::from(vec![
                Span::styled("  claude  ", Style::new().fg(tool_color("claude"))),
                Span::raw(format!(
                    "5-hour block {}–{} (ends in {}h {:02}m): {} tokens in {} calls ({})",
                    local(b.start).get(11..).unwrap_or(""),
                    local(b.start + FIVE_H).get(11..).unwrap_or(""),
                    left / 60,
                    left % 60,
                    human(b.tokens),
                    b.calls,
                    machines.join(", ")
                )),
            ]));
        }
        Some(b) => out.push(Line::from(vec![
            Span::styled("  claude  ", Style::new().fg(tool_color("claude"))),
            Span::raw(format!(
                "no 5-hour block running (the last one started {}, {} tokens)",
                local(b.start),
                human(b.tokens)
            )),
        ])),
        None => out.push(Line::from(vec![
            Span::styled("  claude  ", Style::new().fg(tool_color("claude"))),
            Span::raw("no token data yet"),
        ])),
    }
    if s.claude_limits.is_empty() {
        out.push(Line::from(Span::styled(
            "          % of your limit: none read yet (set `scrollback statusline-capture` as Claude Code's status line; see sb help)",
            dim,
        )));
    }
    for l in &s.claude_limits {
        out.push(limit_line(
            "claude",
            l.window_minutes,
            l.used_percent,
            l.resets_at,
            "",
            l.seen,
            &l.machine,
            s.now,
        ));
    }
    // Codex: real readings
    if s.codex_limits.is_empty() {
        out.push(Line::from(vec![
            Span::styled("  codex   ", Style::new().fg(tool_color("codex"))),
            Span::raw("no rate-limit readings in the Codex chats yet"),
        ]));
    }
    for l in &s.codex_limits {
        out.push(limit_line(
            "codex",
            l.window_minutes,
            l.used_percent,
            l.resets_at,
            &l.plan,
            l.seen,
            &l.machine,
            s.now,
        ));
    }
    if !s.codex_note.is_empty() {
        out.push(Line::from(Span::styled(
            format!("          {}", s.codex_note),
            dim,
        )));
    }
    out.push(Line::from(vec![
        Span::styled("  cursor  ", Style::new().fg(tool_color("cursor"))),
        Span::raw(format!(
            "n/a: Cursor's chat files have no token or limit data ({} chats)",
            s.cursor_chats
        )),
    ]));
    blank(&mut out);

    out.push(section("Tokens per tool and machine"));
    out.push(Line::from(Span::styled(
        format!(
            "  {:<7} {:<6} {:>9} {:>9} {:>9} {:>9}   {:<16}",
            "tool", "machine", "last 5h", "today", "7 days", "all", "newest data"
        ),
        dim,
    )));
    for t in &s.totals {
        out.push(Line::from(vec![
            Span::styled(
                format!("  {:<7} ", t.tool),
                Style::new().fg(tool_color(&t.tool)),
            ),
            Span::raw(format!("{:<6} ", t.machine)).fg(Color::Cyan),
            Span::raw(format!(
                "{:>9} {:>9} {:>9} {:>9}   ",
                human(t.last_5h),
                human(t.today),
                human(t.week),
                human(t.all)
            )),
            Span::styled(
                if t.newest > 0 {
                    local(t.newest)
                } else {
                    "-".into()
                },
                dim,
            ),
        ]));
    }
    blank(&mut out);
    out.push(section("All time, by kind"));
    out.push(Line::from(Span::styled(
        format!(
            "  {:<7} {:<6} {:>9} {:>9} {:>11} {:>10} {:>8}",
            "tool", "machine", "input", "output", "cache write", "cache read", "calls"
        ),
        dim,
    )));
    for t in &s.totals {
        out.push(Line::from(vec![
            Span::styled(
                format!("  {:<7} ", t.tool),
                Style::new().fg(tool_color(&t.tool)),
            ),
            Span::raw(format!("{:<6} ", t.machine)).fg(Color::Cyan),
            Span::raw(format!(
                "{:>9} {:>9} {:>11} {:>10} {:>8}",
                human(t.input),
                human(t.output),
                human(t.cache_write),
                human(t.cache_read),
                t.calls
            )),
        ]));
    }
    out.push(Line::from(Span::styled(
        "  tokens = input + output + cache write + cache read; cache reads are cheap and make up most of it",
        dim,
    )));
    blank(&mut out);
    out.push(section("Biggest chats"));
    for (i, (tok, ended, tool, machine, title)) in s.top.iter().enumerate() {
        out.push(Line::from(vec![
            Span::styled(
                format!("  {:>2}  {:>8}  ", i + 1, human(*tok)),
                Style::new().bold(),
            ),
            Span::styled(format!("{}  ", when::date_time(ended)), dim),
            Span::styled(format!("{tool:<6} "), Style::new().fg(tool_color(tool))),
            Span::raw(format!("{machine:<5} ")).fg(Color::Cyan),
            Span::raw(title.clone()),
        ]));
    }
    blank(&mut out);
    out.push(Line::from(Span::styled(
        "Data comes from the synced chat files, so it is as fresh as the last chat-sync.",
        dim,
    )));
    out
}

/// Plain text of a line (for `sb stats`).
pub fn plain(l: &Line) -> String {
    l.spans.iter().map(|s| s.content.as_ref()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn human_numbers() {
        assert_eq!(human(999), "999");
        assert_eq!(human(1234), "1.2k");
        assert_eq!(human(12_345_678), "12.3M");
        assert_eq!(human(2_500_000_000), "2.50B");
    }

    #[test]
    fn blocks_start_on_the_hour_and_last_five_hours() {
        let h = 3600;
        let t0 = 1_800_000_000 - 1_800_000_000 % h; // on the hour
        let calls = vec![
            (t0 + 600, "a".to_string(), 10),
            (t0 + 4 * h, "b".to_string(), 5),
            // 5h after the block start: a new block, starting at its own hour
            (t0 + 5 * h + 1200, "a".to_string(), 7),
            (t0 + 6 * h, "b".to_string(), 1),
        ];
        let b = last_block(&calls).unwrap();
        assert_eq!(b.start, t0 + 5 * h);
        assert_eq!((b.tokens, b.calls), (8, 2));
        assert_eq!(
            b.by_machine,
            vec![("a".to_string(), 7), ("b".to_string(), 1)]
        );
    }
}
