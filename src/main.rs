//! scrollback: search and read your coding-agent chats (Claude Code, Codex, Cursor) from several machines.
mod alarms;
mod ask;
mod carry;
mod claude;
mod db;
mod digest;
mod doctor;
mod export;
mod folders;
mod help;
mod known_ips;
mod limits;
mod machines;
mod out;
mod parse;
mod pii;
mod redact;
mod resume;
mod scrub;
mod snippets;
mod stats;
mod ticktick;
mod timeline;
mod titles;
mod todos;
mod tui;
mod update;
mod when;
mod xdg;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;

const KEYS: &str = "\
In the TUI (sb with no command) press ? for all keys.

Numbers: 1 = the newest chat. In the TUI they follow the current list (search, hidden);
`sb list` shows the numbers that `sb resume N` and `sb rename N` use.

Titles: your own (n / sb rename) > Claude's (sb titles) > the first line you typed.

Resume runs the chat's tool (claude --resume, codex resume, cursor-agent --resume) in the chat's
folder, on the machine it came from: here directly, elsewhere with `ssh -o BatchMode=yes -t MACHINE`
(key login only, never a password). Other ways to reach a machine go in
~/.config/scrollback/hosts, one per line: `name: command words`.
A Claude chat whose folder is gone can't be resumed there; those are marked ✗ in red.

Continue elsewhere: `sb move N --to MACHINE [--dir FOLDER]` (or m in the TUI) copies the archived
chat into that machine's ~/.claude/projects (Claude) or ~/.codex/sessions (Codex), never
overwriting a file, and remembers it: `sb resume N` then resumes it there. `sb resume N --on
MACHINE` does both. This also works when the machine the chat came from is down or reinstalled,
and for a chat whose folder is gone (same machine, another folder). Cursor chats can't be moved.

Search: words match the chat text or the title. `t:` = title only, `c:` = chat text only,
`m:desk` = one machine, `tool:codex` = one tool; e.g. `sb search t:backup m:desk`.

Copies: `sb replicate MACHINE...` (run by chat-sync on the primary) puts a read-only copy of the
index on other machines, so sb runs there locally. On a copy, rename/hide are sent to the primary;
a chat file missing locally is fetched from the primary, else from the mirror.

Helper chats (subagents and forks that an agent started itself) are left out of the list and the
numbers; S in the TUI shows them.

Auto-continue: r (or sb resume) on a chat whose folder is gone or whose machine is offline offers
to copy it to this machine under ~/sb-resumed/<project> (resumed_dir = … in the config) and resume
it there; one y/n, or --yes.

Tabs: 1 Chats · 2 Inbox (secret alarms and follow-ups found in chats) · 3 Stats, with three views
switched by ←/→: Usage (tokens per tool and machine, Claude's 5-hour block, Codex's own limit
readings, biggest chats), Timeline (per day: activity and where), Machines (claude / codex /
cursor-agent on each machine: installed, version, logged in; tailnet online). Shell commands agents
ran are a search scope: cmd:words (or Ctrl-T). Key hints in the bottom bar: `.` toggles them.
Same as `sb todos` / `sb alarms`, `sb stats`, `sb timeline`, `sb machines`, `sb cmd`.

Claude is asked (print mode, no tools, masked text only) by `sb titles`, `sb ask`, `sb todos
--refresh` and `sb digest`.";

#[derive(Parser)]
#[command(version, about = "Search, read and resume your coding-agent chats from all your machines", after_help = KEYS)]
struct Cli {
    /// Index database (default: ~/.local/share/scrollback/index.db)
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Index new and changed chats under ROOT (layout: ROOT/<machine>/<claude|codex|cursor>/...)
    Index {
        #[arg(default_value = "~/chats")]
        root: String,
        #[arg(short, long)]
        verbose: bool,
        /// Re-read every chat (after an update that changes titles); keeps hidden flags and your titles
        #[arg(long)]
        full: bool,
    },
    /// List chats, numbered (1 = newest)
    List {
        /// How many
        #[arg(short, default_value_t = 20)]
        n: usize,
        /// Only this tool: claude, codex or cursor
        #[arg(long)]
        tool: Option<String>,
    },
    /// Print chats matching words in the text or the title (t: title only, c: chat only, m:MACHINE, tool:TOOL)
    Search { query: Vec<String> },
    /// Resume chat N (default 1 = the newest) in its tool, on the machine it came from
    #[command(alias = "recent")]
    Resume {
        n: Option<usize>,
        /// Only count chats of this tool: claude, codex or cursor
        #[arg(long)]
        tool: Option<String>,
        /// Continue it on this machine instead (copies the chat there first, like `sb move`)
        #[arg(long)]
        on: Option<String>,
        /// Folder to continue in with --on (default: its own folder if it exists there, else home)
        #[arg(long)]
        dir: Option<String>,
        /// Only print the command
        #[arg(long)]
        print: bool,
        /// Don't ask before auto-continuing a chat whose folder is gone or machine is offline
        #[arg(short, long)]
        yes: bool,
    },
    /// Continue chat N on another machine or in another folder: copy it there (never overwrites)
    Move {
        n: usize,
        /// The machine (this one is fine, e.g. for a chat whose folder is gone)
        #[arg(long)]
        to: String,
        /// Folder there (default: the chat's own folder if it exists there, else home)
        #[arg(long)]
        dir: Option<String>,
        /// Only print what it would do
        #[arg(long)]
        print: bool,
        /// Only count chats of this tool
        #[arg(long)]
        tool: Option<String>,
    },
    /// Push a read-only copy of this index to other machines (run on the primary, by chat-sync)
    Replicate {
        machines: Vec<String>,
        /// Where the raw chat archive is mirrored, e.g. nas:chats-mirror (fallback for fetching chats)
        #[arg(long)]
        mirror: Option<String>,
        /// Push even if nothing changed
        #[arg(long)]
        force: bool,
    },
    /// (internal) apply a change sent from a replica: title, hidden flag or a move
    #[command(hide = true)]
    Apply {
        #[arg(long)]
        machine: String,
        #[arg(long)]
        tool: String,
        #[arg(long)]
        uid: String,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        hidden: Option<bool>,
        #[arg(long)]
        pinned: Option<bool>,
        #[arg(long)]
        scrubbed: Option<bool>,
        /// the chat's labels, space-separated ("" = none)
        #[arg(long)]
        labels: Option<String>,
        #[arg(long)]
        moved_to: Option<String>,
        #[arg(long)]
        dir: Option<String>,
    },
    /// Give chat N your own title (no title = back to the automatic one)
    Rename { n: usize, title: Vec<String> },
    /// Give chat N labels (sb label 3 homelab boox); no labels = remove them. In the list: l, L
    Label { n: usize, labels: Vec<String> },
    /// Let Claude (haiku) write short titles for chats that have none yet. Sends only masked text.
    Titles {
        /// Redo chats that already have one
        #[arg(long)]
        all: bool,
        /// At most this many chats (newest first)
        #[arg(long)]
        limit: Option<usize>,
        /// Show what would be sent (sizes only), don't call Claude
        #[arg(long)]
        dry_run: bool,
        /// Parallel requests
        #[arg(short, long, default_value_t = 4)]
        jobs: usize,
    },
    /// Token usage and plan limits (asks codex for a live reading first)
    Stats,
    /// Plan limits only: Claude (from its status line) and Codex (live from `codex app-server`)
    Limits {
        /// Don't ask codex for a live reading, show what the index has
        #[arg(long)]
        no_refresh: bool,
    },
    /// Claude Code's status line: keeps only its usage numbers (5-hour, weekly) for sb's Stats and
    /// prints "model · 5h 23% · week 41%". Set in ~/.claude/settings.json:
    /// "statusLine": {"type": "command", "command": "~/.local/bin/scrollback statusline-capture"}
    #[command(name = "statusline-capture")]
    StatuslineCapture,
    /// Is each machine online, and are claude / codex / cursor-agent installed and logged in there?
    Machines {
        /// Print the last check instead of checking again
        #[arg(long)]
        cached: bool,
    },
    /// Check which chat folders still exist on each machine (cached for a day; this forces it)
    CheckFolders {
        /// Only these machines
        machines: Vec<String>,
    },
    /// Chat N as clean Markdown (masked text), to stdout or a file
    Export {
        n: usize,
        #[arg(long, short)]
        out: Option<PathBuf>,
    },
    /// Shell commands agents ran that contain all WORDS (ones that worked first, newest first)
    #[command(name = "cmd")]
    Commands {
        words: Vec<String>,
        #[arg(short, default_value_t = 30)]
        n: usize,
    },
    /// Ask a question about your past chats; Claude answers from the best matching (masked) messages
    Ask { question: Vec<String> },
    /// Per day: messages, chats, and which machines/projects
    Timeline {
        #[arg(short, default_value_t = 14)]
        n: usize,
    },
    /// Follow-ups found in recent chats ("later", "TODO", "next step"…), as task suggestions
    Todos {
        /// Look for new ones first (asks Claude haiku to condense them)
        #[arg(long)]
        refresh: bool,
        /// How many days back --refresh looks
        #[arg(long, default_value_t = 7)]
        days: i64,
        /// Add suggestion N to TickTick (todo-cli)
        #[arg(long)]
        add: Option<usize>,
        /// Dismiss suggestion N (it won't come back)
        #[arg(long)]
        dismiss: Option<usize>,
    },
    /// Today's digest (or --date dd/mm/yyyy): what was done, tomorrow's tasks, 3 lines for before sleep
    Digest {
        #[arg(long)]
        date: Option<String>,
        /// Also put it into a TickTick task "Digest dd/mm/yyyy + plan for tomorrow" (due 21:00)
        #[arg(long)]
        ticktick: bool,
    },
    /// Check everything: machines and their sb versions, the last sync, chat-sync runs, secrets
    Doctor,
    /// Build sb from its source here and put the new version on every machine (old ones are kept)
    Update {
        /// Only these machines (default: every machine sb knows)
        machines: Vec<String>,
        /// Only show what would change
        #[arg(long)]
        dry_run: bool,
    },
    /// Mask the secrets in chat N's own files on this machine (in place, same size, no backup kept)
    Scrub {
        /// The chat number from the list, or its id
        #[arg(required_unless_present_any = ["all", "pii"])]
        chat: Option<String>,
        /// Personal data (emails, phone numbers, public IPs, IBANs) and secrets, in every chat file
        /// of the machine, also Cursor's databases; files changed in the last --min-age minutes are left alone
        #[arg(long, conflicts_with_all = ["chat", "all"])]
        pii: bool,
        /// With --pii: leave files changed in the last N minutes alone
        #[arg(long, default_value_t = 120)]
        min_age: u64,
        /// With --pii: do not ask before masking
        #[arg(long)]
        yes: bool,
        /// With --pii: show the most common contexts of each kind on this machine (digits as #,
        /// the value as [email] etc.), to check what would be masked; changes nothing
        #[arg(long)]
        explain: bool,
        /// With --pii: only this folder (repeatable), instead of all chat folders
        #[arg(long = "path", value_name = "DIR")]
        paths: Vec<std::path::PathBuf>,
        /// Every chat that still holds a secret (the red ! in the list): count all, ask once
        #[arg(long, conflicts_with_all = ["chat", "porcelain"])]
        all: bool,
        /// Only count what would be masked
        #[arg(long)]
        dry_run: bool,
        /// Also on every other machine sb knows (server, desk, laptop, nas...), over ssh
        #[arg(long)]
        everywhere: bool,
        /// Also list the files
        #[arg(long)]
        files: bool,
        /// Machine-readable output (used by --everywhere on the other machines)
        #[arg(long, hide = true)]
        porcelain: bool,
    },
    /// Secrets seen for the first time while indexing (rule, first 4 chars, length; never the value)
    Alarms {
        /// Acknowledge alarm ID, or `all`
        #[arg(long)]
        ack: Option<String>,
    },
    /// Open the TUI (the default)
    Tui,
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
        None => PathBuf::from(p),
    }
}

fn listed(c: &rusqlite::Connection, tool: Option<&str>) -> Result<Vec<db::SessionRow>> {
    let rows = db::sessions(c, None, db::Filter::default())?;
    Ok(rows
        .into_iter()
        .filter(|r| tool.is_none_or(|t| r.tool == t))
        .collect())
}

fn pick(rows: Vec<db::SessionRow>, n: usize) -> Result<db::SessionRow> {
    if n == 0 || n > rows.len() {
        bail!("no chat number {n} (there are {})", rows.len());
    }
    Ok(rows.into_iter().nth(n - 1).expect("checked"))
}

fn print_row(i: usize, r: &db::SessionRow) {
    let mut moved = r
        .moved
        .as_ref()
        .map(|(m, d)| format!("  → {m}:{d}"))
        .unwrap_or_default();
    if let Some(o) = &r.origin {
        moved.push_str(&format!("  (moved {o} → {})", r.machine));
    }
    println!(
        "{:>3}  {}  {:<6} {:<5} {}{moved}",
        i + 1,
        when::date_time(&r.ended),
        r.tool,
        r.machine,
        r.display_title()
    );
}

/// Resume where the chat lives now (its latest move, else where it was written).
fn resume(r: &db::SessionRow, print_only: bool, n: Option<usize>) -> Result<()> {
    let here = resume::this_machine();
    let r = &r.current();
    let p = resume::plan(r, &here, &resume::hosts_file());
    if print_only {
        println!("{}", p.display());
        return Ok(());
    }
    if let Some(why) = resume::blocked(r) {
        bail!("\"{}\": {why}", r.display_title());
    }
    if r.machine != here && carry::online(&r.machine) == Some(false) {
        let n = n.map(|n| format!(" {n}")).unwrap_or_default();
        bail!(
            "\"{}\" lives on {}, which is offline. Continue it here with: sb resume{n} --on {here}",
            r.display_title(),
            r.machine
        );
    }
    eprintln!(
        "resuming \"{}\" ({} on {}):\n  {}",
        r.display_title(),
        r.tool,
        r.machine,
        p.display()
    );
    let st = p.run()?;
    if st.code() == Some(255) && r.machine != here {
        eprintln!(
            "sb: could not log in to {} with a key (sb never asks for passwords). Test with: {}",
            r.machine,
            resume::ssh_for(&r.machine, &resume::hosts_file(), false).join(" ") + " true"
        );
    }
    std::process::exit(st.code().unwrap_or(1));
}

/// Ask y/n on the terminal (no terminal: no).
fn confirm(question: &str) -> bool {
    use std::io::{BufRead, IsTerminal, Write};
    if !std::io::stdin().is_terminal() {
        return false;
    }
    eprint!("{question} [y/N] ");
    let _ = std::io::stderr().flush();
    let mut l = String::new();
    let _ = std::io::stdin().lock().read_line(&mut l);
    matches!(l.trim(), "y" | "Y" | "yes")
}

/// The chat's folder is gone or its machine is offline: copy it here under ~/sb-resumed/… and resume.
fn auto_continue(
    c: &rusqlite::Connection,
    r: &db::SessionRow,
    why: &str,
    yes: bool,
    print: bool,
) -> Result<()> {
    let dir = carry::resumed_folder(r);
    let here = resume::this_machine();
    if print {
        println!("{why}: would continue it here ({here}) in {dir}");
        println!("{}", carry::describe_move(r, &here, Some(&dir))?);
        return Ok(());
    }
    if !yes
        && !confirm(&format!(
            "\"{}\": {why}. Continue it here ({here}) in {dir}?",
            r.display_title()
        ))
    {
        bail!(
            "not continued (add --yes to skip the question, or use sb move N --to MACHINE --dir FOLDER)"
        );
    }
    let m = carry::auto_continue(c, r)?;
    eprintln!("\"{}\": {}", r.display_title(), m.note);
    resume(&m.row, false, None)
}

/// Copy a chat to `to` (and resume it there when `then_resume`).
fn continue_on(
    c: &rusqlite::Connection,
    r: &db::SessionRow,
    to: &str,
    dir: Option<&str>,
    print: bool,
    then_resume: bool,
) -> Result<()> {
    if print {
        println!("{}", carry::describe_move(r, to, dir)?);
        let mut there = r.clone();
        there.moved = Some((
            to.to_string(),
            dir.unwrap_or(if r.project.is_empty() {
                "~"
            } else {
                &r.project
            })
            .to_string(),
        ));
        if then_resume {
            println!(
                "then: {}",
                resume::plan(
                    &there.current(),
                    &resume::this_machine(),
                    &resume::hosts_file()
                )
                .display()
            );
        }
        return Ok(());
    }
    let m = carry::move_chat(c, r, to, dir)?;
    eprintln!("\"{}\": {}", r.display_title(), m.note);
    if then_resume {
        resume(&m.row, false, None)?;
    }
    Ok(())
}

/// Set (or clear) the user's title; on a replica it goes to the primary first.
pub fn set_title(c: &rusqlite::Connection, r: &db::SessionRow, t: &str) -> Result<()> {
    if db::is_replica(c) {
        carry::forward(c, &["apply", "--machine", &r.machine, "--tool", &r.tool, "--uid", &r.uid, "--title", t])
            .map_err(|e| anyhow::anyhow!("this is a read-only copy of the index and the change could not be sent to the primary: {e:#}"))?;
        carry::flush_pending(c);
    }
    db::set_custom_title(c, r.id, Some(t))
}

/// Hide / unhide; on a replica it goes to the primary first.
pub fn set_hidden(c: &rusqlite::Connection, r: &db::SessionRow, hide: bool) -> Result<()> {
    if db::is_replica(c) {
        let h = if hide { "true" } else { "false" };
        carry::forward(c, &["apply", "--machine", &r.machine, "--tool", &r.tool, "--uid", &r.uid, "--hidden", h])
            .map_err(|e| anyhow::anyhow!("this is a read-only copy of the index and the change could not be sent to the primary: {e:#}"))?;
        carry::flush_pending(c);
    }
    db::set_hidden(c, r.id, hide)
}

/// Pin or unpin a chat; on a copy of the index the change goes to the primary as well.
/// Set chat r's labels (sent to the primary from a copy of the index, like pins).
pub fn set_labels(c: &rusqlite::Connection, r: &db::SessionRow, labels: &[String]) -> Result<()> {
    let ls: Vec<String> = labels.iter().filter_map(|l| db::clean_label(l)).collect();
    if db::is_replica(c) {
        carry::forward(c, &["apply", "--machine", &r.machine, "--tool", &r.tool, "--uid", &r.uid, "--labels", &ls.join(" ")])
            .map_err(|e| anyhow::anyhow!("this is a read-only copy of the index and the change could not be sent to the primary: {e:#}"))?;
        carry::flush_pending(c);
    }
    db::set_labels(c, &r.tool, &r.uid, &ls)
}

pub fn set_pinned(c: &rusqlite::Connection, r: &db::SessionRow, pin: bool) -> Result<()> {
    if db::is_replica(c) {
        let p = if pin { "true" } else { "false" };
        carry::forward(c, &["apply", "--machine", &r.machine, "--tool", &r.tool, "--uid", &r.uid, "--pinned", p])
            .map_err(|e| anyhow::anyhow!("this is a read-only copy of the index and the change could not be sent to the primary: {e:#}"))?;
        carry::flush_pending(c);
    }
    db::set_pinned(c, r.id, pin)
}

/// After a scrub on every machine: tag the chat's rows "scrubbed" (the red ! goes away).
/// On a copy of the index the change is sent to the primary, like pins.
fn mark_scrubbed(c: &rusqlite::Connection, uid: &str) {
    let rows: Vec<(i64, String, String)> = c
        .prepare("SELECT id, machine, tool FROM sessions WHERE uid=?1")
        .and_then(|mut st| {
            st.query_map([uid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })
        .unwrap_or_default();
    for (id, machine, tool) in rows {
        if db::is_replica(c) {
            if let Err(e) = carry::forward(
                c,
                &[
                    "apply",
                    "--machine",
                    &machine,
                    "--tool",
                    &tool,
                    "--uid",
                    uid,
                    "--scrubbed",
                    "true",
                ],
            ) {
                eprintln!("could not tell the primary that it is scrubbed: {e:#}");
            }
        }
        let _ = db::set_tag(c, id, db::SCRUBBED, true);
    }
}

/// `sb scrub --all`: every chat that still holds a secret, counted on every machine, one table,
/// one y / n, then masked chat by chat. Chats where nothing is left are marked scrubbed right away.
fn scrub_all(c: &rusqlite::Connection, dry: bool, files: bool) -> Result<()> {
    use crate::out::{bad, dim, ok, paint, warn};
    use std::io::Write;
    let uids = db::unscrubbed_alarm_uids(c);
    if uids.is_empty() {
        println!(
            "\n {}\n",
            ok("✓ every chat with a secret is scrubbed: nothing to do")
        );
        return Ok(());
    }
    let list = listed(c, None).unwrap_or_default();
    let name = |uid: &str| -> (String, String) {
        match list.iter().position(|r| r.uid == uid) {
            Some(i) => (
                format!("{}", i + 1),
                list[i].display_title().chars().take(40).collect(),
            ),
            None => ("–".into(), uid.get(..8).unwrap_or(uid).to_string()),
        }
    };
    println!(
        "\n Scrub all · {} chat{} still hold a secret",
        uids.len(),
        if uids.len() == 1 { "" } else { "s" }
    );
    println!(" counting on every machine…\n");
    let mut found = Vec::new();
    for uid in &uids {
        found.push((uid.clone(), scrub::collect(c, uid, true, true)?));
    }
    let row =
        |n: &str, t: &str, k: &str, rest: &str| println!("   {n:>4}  {t:<40}  {k:>7}  {rest}");
    println!(
        "   {}",
        dim(&format!(
            "{:>4}  {:<40}  {:>7}  {}",
            "#", "chat", "secrets", "on"
        ))
    );
    let (mut total, mut to_mask, mut marked) = (0usize, Vec::new(), 0usize);
    for (uid, reps) in &found {
        let (n, t) = name(uid);
        let k: usize = reps.iter().map(scrub::Report::secrets).sum();
        let mut on: Vec<String> = reps
            .iter()
            .filter(|r| r.secrets() > 0)
            .map(|r| r.machine.clone())
            .collect();
        let failed: Vec<&str> = reps
            .iter()
            .filter(|r| matches!(r.state, scrub::State::Failed(_)))
            .map(|r| r.machine.as_str())
            .collect();
        if !failed.is_empty() {
            on.push(bad(&format!("✗ not asked: {}", failed.join(" "))));
        }
        if k == 0 && failed.is_empty() {
            // nothing left in any file (the secret only lives in old index text): done
            if !dry {
                mark_scrubbed(c, uid);
                marked += 1;
            }
            row(
                &n,
                &t,
                "0",
                &paint(
                    if dry {
                        "clean everywhere: would be marked scrubbed"
                    } else {
                        "clean everywhere: marked scrubbed"
                    },
                    crossterm::style::Color::Green,
                    false,
                ),
            );
            continue;
        }
        total += k;
        row(
            &n,
            &t,
            &paint(&format!("{k:>7}"), crossterm::style::Color::Yellow, true),
            &on.join(" "),
        );
        if files {
            for r in reps {
                if let scrub::State::Done { files: fs, .. } = &r.state {
                    for (p, x) in fs {
                        println!(
                            "   {:>4}  {}",
                            "",
                            dim(&format!("{x} in {}:{p}", r.machine))
                        );
                    }
                }
            }
        }
        if k > 0 {
            to_mask.push((uid.clone(), n, t));
        }
    }
    println!("   {}", dim(&"─".repeat(64)));
    println!(
        "   {:>4}  {:<40}  {}",
        "",
        "total",
        paint(&format!("{total:>7}"), crossterm::style::Color::Reset, true)
    );
    if dry {
        println!("\n(dry run: nothing changed)");
        return Ok(());
    }
    if to_mask.is_empty() {
        println!(
            "\n {}",
            ok(&format!(
                "nothing to mask; {marked} chat(s) marked scrubbed"
            ))
        );
        return Ok(());
    }
    print!(
        "\n mask these {total} secrets in {} chat{}? no backup is kept · y / n: ",
        to_mask.len(),
        if to_mask.len() == 1 { "" } else { "s" }
    );
    std::io::stdout().flush()?;
    let mut a = String::new();
    std::io::stdin().read_line(&mut a)?;
    if !a.trim().eq_ignore_ascii_case("y") {
        println!(" nothing masked");
        return Ok(());
    }
    println!();
    let (mut good, mut masked) = (0, 0usize);
    for (uid, n, t) in &to_mask {
        let done = scrub::collect(c, uid, false, true)?;
        let k: usize = done.iter().map(scrub::Report::secrets).sum();
        masked += k;
        if scrub::all_ok(&done) {
            mark_scrubbed(c, uid);
            good += 1;
            row(n, t, &format!("{k:>7}"), &ok("✓ masked everywhere"));
        } else {
            let failed: Vec<&str> = done
                .iter()
                .filter(|r| matches!(r.state, scrub::State::Failed(_)))
                .map(|r| r.machine.as_str())
                .collect();
            row(
                n,
                t,
                &format!("{k:>7}"),
                &warn(&format!(
                    "masked, but not on {} (sb scrub --all again later)",
                    failed.join(" ")
                )),
            );
        }
    }
    println!(
        "\n {}",
        if good == to_mask.len() {
            ok(&format!("✓ {masked} secrets masked in {good} chats"))
        } else {
            warn(&format!(
                "{masked} secrets masked; {} chat(s) not finished",
                to_mask.len() - good
            ))
        }
    );
    Ok(())
}

/// The list's X key: count on every machine, ask, then mask. Runs outside the list (plain terminal).
fn scrub_from_list(c: &rusqlite::Connection, r: &db::SessionRow) -> Result<String> {
    use std::io::Write;
    let title = r.display_title().to_string();
    println!(
        "\n Scrub · {title}  ({})\n",
        r.uid.get(..8).unwrap_or(&r.uid)
    );
    println!(" counting secrets on every machine…\n");
    let found = scrub::collect(c, &r.uid, true, true)?;
    scrub::print_table(&found, true, false);
    let total: usize = found.iter().map(scrub::Report::secrets).sum();
    let places = found.iter().filter(|x| x.secrets() > 0).count();
    let ok = scrub::all_ok(&found);
    let msg = if total == 0 {
        if ok {
            mark_scrubbed(c, &r.uid);
            format!("no secrets left in \"{title}\" anywhere: marked scrubbed")
        } else {
            "nothing found, but not every machine answered (see above)".to_string()
        }
    } else {
        print!(
            "\n mask these {total} secrets on {places} machine{}? no backup is kept · y / n: ",
            if places == 1 { "" } else { "s" }
        );
        std::io::stdout().flush()?;
        let mut a = String::new();
        std::io::stdin().read_line(&mut a)?;
        if a.trim().eq_ignore_ascii_case("y") {
            println!();
            let done = scrub::collect(c, &r.uid, false, true)?;
            scrub::print_table(&done, false, false);
            let masked: usize = done.iter().map(scrub::Report::secrets).sum();
            if scrub::all_ok(&done) {
                mark_scrubbed(c, &r.uid);
                format!("✓ {masked} secrets masked in \"{title}\" on every machine")
            } else {
                format!(
                    "{masked} secrets masked, but not on every machine (see above; X again later)"
                )
            }
        } else {
            "nothing masked".to_string()
        }
    };
    print!("\n {msg}\n\n Enter: back to the list ");
    std::io::stdout().flush()?;
    std::io::stdin().read_line(&mut String::new())?;
    Ok(msg)
}

fn main() -> Result<()> {
    // `sb list | head`: stop quietly when the reader goes away instead of panicking
    std::panic::set_hook(Box::new(|info| {
        let msg = info.to_string();
        if msg.contains("Broken pipe") {
            std::process::exit(0);
        }
        eprintln!("{msg}");
    }));
    let cli = Cli::parse();
    // the status line runs often and must be quick: no index needed
    if matches!(cli.cmd, Some(Cmd::StatuslineCapture)) {
        return limits::statusline_capture();
    }
    let dbp = cli.db.unwrap_or_else(db::default_db);
    let mut c = db::open(&dbp)?;
    match cli.cmd.unwrap_or(Cmd::Tui) {
        Cmd::Index {
            root,
            verbose,
            full,
        } => {
            if db::is_replica(&c) {
                bail!(
                    "this index is a read-only copy (made by `sb replicate` on the primary); index there"
                );
            }
            let t = std::time::Instant::now();
            if full {
                c.execute("UPDATE files SET size=-1", [])?;
            }
            let s = db::index(&mut c, &expand(&root), verbose)?;
            // shown as "synced N min ago" in the list (also on the copies)
            db::set_meta(&c, "synced_at", &chrono::Utc::now().to_rfc3339())?;
            println!(
                "{} chat files, {} (re)indexed, {} messages, {} secrets masked, {} errors, {:.1}s",
                s.seen,
                s.indexed,
                s.messages,
                s.redacted,
                s.errors,
                t.elapsed().as_secs_f32()
            );
            if s.alarms > 0 {
                println!(
                    "⚠ {} secret(s) seen for the first time in the chats: run `sb alarms` (then rotate them)",
                    s.alarms
                );
            }
        }
        Cmd::List { n, tool } => {
            for (i, r) in listed(&c, tool.as_deref())?.iter().take(n).enumerate() {
                print_row(i, r);
            }
        }
        Cmd::Search { query } => {
            for (i, r) in db::sessions(&c, Some(&query.join(" ")), db::Filter::default())?
                .iter()
                .enumerate()
            {
                print_row(i, r);
                let snip = r
                    .snippet
                    .clone()
                    .unwrap_or_default()
                    .replace(['\u{1}', '\u{2}'], "*")
                    .replace('\n', " ");
                println!("       {snip}");
            }
        }
        Cmd::Resume {
            n,
            tool,
            on,
            dir,
            print,
            yes,
        } => {
            let r = pick(listed(&c, tool.as_deref())?, n.unwrap_or(1))?;
            match on {
                Some(to) => continue_on(&c, &r, &to, dir.as_deref(), print, true)?,
                None => match carry::needs_continue(&r) {
                    Some(why) => auto_continue(&c, &r, &why, yes, print)?,
                    None => resume(&r, print, n)?,
                },
            }
        }
        Cmd::Export { n, out } => {
            let r = pick(listed(&c, None)?, n)?;
            let md = export::markdown(&c, &r)?;
            match out {
                Some(p) => {
                    if p.exists() {
                        bail!("{} already exists; not overwriting it", p.display());
                    }
                    std::fs::write(&p, md)?;
                    println!("wrote {}", p.display());
                }
                None => print!("{md}"),
            }
        }
        Cmd::Commands { words, n } => {
            let ws: Vec<&str> = words.iter().map(String::as_str).collect();
            for s in snippets::search(&c, &ws, n)? {
                let runs = if s.runs > 1 {
                    format!(" ×{}", s.runs)
                } else {
                    String::new()
                };
                let lines: Vec<&str> = s.cmd.lines().collect();
                let more = if lines.len() > 6 {
                    format!("\n      … (+{} lines)", lines.len() - 6)
                } else {
                    String::new()
                };
                println!(
                    "{}  {:<6}{runs}  {}{more}",
                    when::date_time(&s.ts),
                    snippets::mark(s.ok),
                    lines
                        .iter()
                        .take(6)
                        .copied()
                        .collect::<Vec<_>>()
                        .join("\n      ")
                );
                println!("      from \"{}\" ({})", s.title, s.machine);
            }
        }
        Cmd::Ask { question } => {
            let q = question.join(" ");
            eprintln!("asking Claude (sonnet) about the best matching chats…");
            for l in ask::lines(&ask::ask(&c, &q)?) {
                println!("{l}");
            }
        }
        Cmd::Timeline { n } => {
            let days = timeline::days(&c)?;
            let max = days.iter().take(n).map(|d| d.messages).max().unwrap_or(1);
            for d in days.iter().take(n) {
                let places: Vec<String> = d
                    .places
                    .iter()
                    .map(|(m, ps)| {
                        format!(
                            "{m}: {}",
                            ps.iter()
                                .take(4)
                                .map(|p| p.0.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })
                    .collect();
                println!(
                    "{}  {:<12} {:>5} msgs {:>3} chats  {}",
                    d.label(),
                    timeline::bar(d.messages, max, 12),
                    d.messages,
                    d.chats,
                    places.join(" · ")
                );
            }
        }
        Cmd::Todos {
            refresh,
            days,
            add,
            dismiss,
        } => {
            if refresh {
                let r = todos::refresh(&c, days)?;
                println!(
                    "{} new follow-ups found, {} suggested, {} already in TickTick",
                    r.found, r.kept, r.already
                );
            }
            let open = todos::open(&c)?;
            let get = |n: usize| {
                open.get(n.wrapping_sub(1))
                    .ok_or_else(|| anyhow::anyhow!("no suggestion {n}"))
            };
            if let Some(n) = add {
                let t = get(n)?;
                let title = db::session_by_uid(&c, &t.machine, &t.tool, &t.uid)
                    .and_then(|id| c.query_row("SELECT coalesce(nullif(custom_title,''), nullif(ai_title,''), title) FROM sessions WHERE id=?1", [id], |r| r.get::<_, String>(0)).ok())
                    .unwrap_or_default();
                println!("{}", todos::add(&c, t, &title)?);
            } else if let Some(n) = dismiss {
                todos::set_state(&c, &get(n)?.key, "dismissed")?;
                println!("dismissed {n}");
            } else {
                if open.is_empty() {
                    println!(
                        "no open suggestions{}",
                        if refresh {
                            ""
                        } else {
                            " (sb todos --refresh looks for new ones)"
                        }
                    );
                }
                for (i, t) in open.iter().enumerate() {
                    println!(
                        "{:>3}  {}  {}\n       from {} on {}: {}",
                        i + 1,
                        when::date_time(&t.ts),
                        t.title,
                        t.tool,
                        t.machine,
                        t.source
                    );
                }
            }
        }
        Cmd::Digest { date, ticktick } => {
            let d = match date {
                Some(s) => db::parse_day(&s)
                    .and_then(|d| chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok())
                    .ok_or_else(|| anyhow::anyhow!("--date wants dd/mm/yyyy"))?,
                None => chrono::Local::now().date_naive(),
            };
            let dg = digest::make(&c, d)?;
            let p = digest::save(&dg)?;
            print!("{}", dg.markdown);
            eprintln!("saved {}", p.display());
            if ticktick {
                eprintln!("{}", digest::to_ticktick(&dg)?);
            }
        }
        Cmd::Doctor => doctor::run(&c)?,
        Cmd::Update { machines, dry_run } => update::run(&c, dry_run, &machines)?,
        Cmd::Scrub {
            pii: true,
            explain: true,
            min_age,
            paths,
            ..
        } => {
            for (ctx, n) in
                scrub::explain_pii(std::time::Duration::from_secs(min_age * 60), 25, &paths)
            {
                println!("{n:>7}  {ctx}");
            }
        }
        Cmd::Scrub {
            pii: true,
            dry_run,
            everywhere,
            files,
            porcelain,
            min_age,
            yes,
            paths,
            ..
        } => {
            let age = std::time::Duration::from_secs(min_age * 60);
            if !paths.is_empty() && !porcelain {
                // one folder on this machine: count, then mask (with --yes) and say how many
                let st = scrub::local_pii(dry_run || !yes, age, &paths)?;
                let r = vec![scrub::Report {
                    machine: crate::resume::this_machine(),
                    state: st,
                }];
                scrub::print_table(&r, dry_run || !yes, files);
                if !dry_run && !yes {
                    println!("\n(add --yes to mask)");
                }
                return Ok(());
            }
            if porcelain {
                if !dry_run && !yes {
                    bail!("--pii --porcelain needs --dry-run or --yes");
                }
                print!(
                    "{}",
                    scrub::porcelain(
                        &scrub::local_pii(dry_run, age, &paths)
                            .unwrap_or_else(|e| scrub::State::Failed(format!("{e:#}")))
                    )
                );
                return Ok(());
            }
            let found = scrub::collect_pii(&c, true, everywhere, age)?;
            scrub::print_table(&found, true, files);
            let total: usize = found.iter().map(scrub::Report::secrets).sum();
            if dry_run || total == 0 {
                println!(
                    "\n{}",
                    if total == 0 {
                        "no personal data or secrets found"
                    } else {
                        "(dry run: nothing changed)"
                    }
                );
                return Ok(());
            }
            if !yes {
                use std::io::Write;
                print!(
                    "\n mask these {total} values in place (same size, '*')? no backup is kept · y / n: "
                );
                std::io::stdout().flush()?;
                let mut a = String::new();
                std::io::stdin().read_line(&mut a)?;
                if !a.trim().eq_ignore_ascii_case("y") {
                    println!(" nothing masked");
                    return Ok(());
                }
            }
            let done = scrub::collect_pii(&c, false, everywhere, age)?;
            println!();
            scrub::print_table(&done, false, files);
            if !scrub::all_ok(&done) {
                println!("\nnot every machine answered: run it again later");
            }
        }
        Cmd::Scrub {
            all: true,
            dry_run,
            files,
            ..
        } => scrub_all(&c, dry_run, files)?,
        Cmd::Scrub {
            chat,
            dry_run,
            everywhere,
            files,
            porcelain,
            ..
        } => {
            let chat = chat.unwrap_or_default();
            let uid = match chat.parse::<usize>() {
                Ok(n) => pick(listed(&c, None)?, n)?.uid,
                // a chat id looks like 306d6c8d-e7b7-…: anything else is a typo (or "help")
                Err(_)
                    if chat.len() >= 8
                        && chat.contains('-')
                        && chat.chars().all(|c| c.is_ascii_hexdigit() || c == '-') =>
                {
                    chat
                }
                Err(_) => bail!(
                    "give a chat number from the list (sb scrub 3) or a chat id (see i in sb); sb scrub --help for more"
                ),
            };
            if porcelain {
                print!(
                    "{}",
                    scrub::porcelain(
                        &scrub::local(&uid, dry_run)
                            .unwrap_or_else(|e| scrub::State::Failed(format!("{e:#}")))
                    )
                );
                return Ok(());
            }
            let reports = scrub::collect(&c, &uid, dry_run, everywhere)?;
            scrub::print_table(&reports, dry_run, files);
            if dry_run {
                println!("\n(dry run: nothing changed)");
            } else if everywhere && scrub::all_ok(&reports) {
                mark_scrubbed(&c, &uid);
                println!("\nthe chat is marked scrubbed (no red ! in the list)");
            }
        }
        Cmd::Alarms { ack } => match ack {
            Some(a) => {
                let id = if a == "all" {
                    None
                } else {
                    Some(
                        a.trim_start_matches('#')
                            .parse::<i64>()
                            .map_err(|_| anyhow::anyhow!("--ack wants an alarm id or all"))?,
                    )
                };
                println!("acknowledged {}", alarms::ack(&c, id)?);
            }
            None => {
                let open = alarms::open(&c)?;
                if open.is_empty() {
                    println!("no open secret alarms");
                }
                for a in open {
                    println!("{}", a.line());
                }
            }
        },
        Cmd::Move {
            n,
            to,
            dir,
            print,
            tool,
        } => {
            let r = pick(listed(&c, tool.as_deref())?, n)?;
            continue_on(&c, &r, &to, dir.as_deref(), print, false)?;
            if !print {
                println!("resume it there with: sb resume {n}");
            }
        }
        Cmd::Replicate {
            machines,
            mirror,
            force,
        } => {
            for l in carry::replicate(&c, &machines, mirror.as_deref(), force)? {
                println!("{l}");
            }
        }
        Cmd::Apply {
            machine,
            tool,
            uid,
            title,
            hidden,
            pinned,
            scrubbed,
            labels,
            moved_to,
            dir,
        } => {
            let Some(id) = db::session_by_uid(&c, &machine, &tool, &uid) else {
                bail!("no such chat here")
            };
            if let Some(t) = title {
                db::set_custom_title(&c, id, Some(&t))?;
            }
            if let Some(h) = hidden {
                db::set_hidden(&c, id, h)?;
            }
            if let Some(p) = pinned {
                db::set_pinned(&c, id, p)?;
            }
            if let Some(x) = scrubbed {
                db::set_tag(&c, id, db::SCRUBBED, x)?;
            }
            if let Some(l) = labels {
                let ls: Vec<String> = l.split_whitespace().map(String::from).collect();
                db::set_labels(&c, &tool, &uid, &ls)?;
            }
            if let Some(to) = moved_to {
                db::record_move(
                    &c,
                    &uid,
                    &tool,
                    &machine,
                    &to,
                    dir.as_deref().unwrap_or("~"),
                )?;
            }
        }
        Cmd::Label { n, labels } => {
            let r = pick(listed(&c, None)?, n)?;
            set_labels(&c, &r, &labels)?;
            let ls: Vec<String> = labels
                .iter()
                .filter_map(|l| db::clean_label(l))
                .map(|l| format!("#{l}"))
                .collect();
            println!(
                "{n}: \"{}\" {}",
                r.display_title(),
                if ls.is_empty() {
                    "has no labels now".to_string()
                } else {
                    ls.join(" ")
                }
            );
        }
        Cmd::Rename { n, title } => {
            let r = pick(listed(&c, None)?, n)?;
            let t = title.join(" ");
            set_title(&c, &r, &t)?;
            if t.trim().is_empty() {
                println!(
                    "{n}: back to the automatic title \"{}\"",
                    r.ai_title
                        .as_deref()
                        .filter(|t| !t.trim().is_empty())
                        .unwrap_or(&r.title)
                );
            } else {
                println!("{n}: \"{}\" -> \"{}\"", r.display_title(), t.trim());
            }
        }
        Cmd::Titles {
            all,
            limit,
            dry_run,
            jobs,
        } => {
            if db::is_replica(&c) {
                bail!("this index is a read-only copy; titles are made on the primary");
            }
            let (_, bad) = titles::run(
                &c,
                &titles::Opts {
                    all,
                    limit,
                    dry_run,
                    jobs,
                },
            )?;
            if bad > 0 {
                std::process::exit(1);
            }
        }
        Cmd::StatuslineCapture => unreachable!("handled before the index is opened"),
        Cmd::Limits { no_refresh } => {
            if !no_refresh && let Err(e) = limits::refresh_codex(&c) {
                eprintln!("codex: no live reading ({e:#})");
            }
            let w = crossterm::terminal::size()
                .map(|(w, _)| w as usize)
                .unwrap_or(100);
            for l in stats::limit_lines(&stats::compute(&c)?) {
                println!("{}", stats::plain(&l).chars().take(w).collect::<String>());
            }
        }
        Cmd::Stats => {
            // a live Codex reading first (0.5 s; quietly skipped where codex isn't logged in)
            let _ = limits::refresh_codex(&c);
            // section lines run to the edge of the terminal, not past it
            let w = crossterm::terminal::size()
                .map(|(w, _)| w as usize)
                .unwrap_or(100);
            for l in stats::lines(&stats::compute(&c)?) {
                let t = stats::plain(&l);
                if t.starts_with(stats::RULE) {
                    println!("{}", t.chars().take(w).collect::<String>());
                } else {
                    println!("{t}");
                }
            }
        }
        Cmd::Machines { cached } => {
            let ms = if cached {
                machines::cached(&c)?
            } else {
                machines::refresh(&c)?
            };
            println!(
                "{:<8} {:<18} {:<7} {:<30} {:<30} cursor-agent",
                "machine", "tailnet", "os", "claude", "codex"
            );
            for m in &ms {
                let net = match m.online {
                    Some(true) => "online".to_string(),
                    Some(false) => format!("offline {}", m.last_seen),
                    None => "not on tailnet".into(),
                };
                let cells: Vec<String> = m.tools.iter().map(|t| machines::cell(t).0).collect();
                let os = if m.os == "Darwin" { "macOS" } else { &m.os };
                println!(
                    "{:<8} {:<18} {:<7} {:<30} {:<30} {}",
                    m.machine, net, os, cells[0], cells[1], cells[2]
                );
                if !m.error.is_empty() {
                    println!("         {}", m.error);
                }
            }
        }
        Cmd::CheckFolders { machines } => {
            let ms = (!machines.is_empty()).then_some(machines);
            for l in folders::refresh(&c, ms.as_deref())? {
                println!("{l}");
            }
        }
        Cmd::Tui => {
            // X (scrub), R (sync) and a new index from chat-sync leave the list for a moment and
            // come back to it where it was
            let mut status = String::new();
            let mut place = None;
            let mut c = c;
            loop {
                match tui::run(&c, &dbp, std::mem::take(&mut status), place.take())? {
                    tui::Outcome::Resume(r) => resume(&r, false, None)?,
                    tui::Outcome::Move(r, to, dir) => {
                        continue_on(&c, &r, &to, dir.as_deref(), false, true)?
                    }
                    tui::Outcome::AutoContinue(r, why) => auto_continue(&c, &r, &why, true, false)?,
                    tui::Outcome::Scrub(r, p) => {
                        status = scrub_from_list(&c, &r)
                            .unwrap_or_else(|e| format!("scrub stopped: {e:#}"));
                        place = Some(p);
                        continue;
                    }
                    // the index file may have been replaced: open it again
                    tui::Outcome::Reopen(s, p) => {
                        status = s;
                        place = Some(p);
                        c = db::open(&dbp)?;
                        continue;
                    }
                    tui::Outcome::Quit => {}
                }
                break;
            }
        }
    }
    Ok(())
}
