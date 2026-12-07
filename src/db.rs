//! SQLite index with FTS5. Rebuildable at any time from the chat files.
use crate::parse::{self, Tool};
use crate::redact::redact;
use anyhow::{Context, Result};
use rusqlite::{Connection, params};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

/// The index: ~/.local/share/scrollback/index.db, or failover.db while this machine stands in for
/// an offline primary (the failover job leaves an ACTING-PRIMARY marker next to it; see README).
pub fn default_db() -> PathBuf {
    let d = crate::xdg::data();
    if d.join("ACTING-PRIMARY").exists() && d.join("failover.db").exists() {
        return d.join("failover.db");
    }
    d.join("index.db")
}

pub fn open(path: &Path) -> Result<Connection> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let c = Connection::open(path).with_context(|| format!("open {}", path.display()))?;
    // a replica is replaced as a whole file by the primary's push; keep it in rollback-journal mode
    // so no -wal file can outlive the file it belongs to
    if !is_replica(&c) {
        c.execute_batch("PRAGMA journal_mode=WAL;")?;
    }
    c.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE IF NOT EXISTS files(
           path TEXT PRIMARY KEY, size INTEGER, mtime INTEGER, session INTEGER);
         CREATE TABLE IF NOT EXISTS sessions(
           id INTEGER PRIMARY KEY, uid TEXT, tool TEXT, machine TEXT, project TEXT, title TEXT,
           started TEXT, ended TEXT, n_msgs INTEGER, redacted INTEGER, hidden INTEGER DEFAULT 0, tags TEXT DEFAULT '');
         CREATE TABLE IF NOT EXISTS messages(
           id INTEGER PRIMARY KEY, session INTEGER REFERENCES sessions(id) ON DELETE CASCADE,
           ord INTEGER, role TEXT, kind TEXT, ts TEXT, text TEXT);
         CREATE INDEX IF NOT EXISTS messages_session ON messages(session, ord);
         CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
           text, content='messages', content_rowid='id', tokenize='unicode61 remove_diacritics 2');
         CREATE TRIGGER IF NOT EXISTS messages_ai AFTER INSERT ON messages BEGIN
           INSERT INTO messages_fts(rowid, text) VALUES (new.id, new.text); END;
         CREATE TRIGGER IF NOT EXISTS messages_ad AFTER DELETE ON messages BEGIN
           INSERT INTO messages_fts(messages_fts, rowid, text) VALUES ('delete', old.id, old.text); END;",
    )?;
    // v0.2: a title the user set by hand (survives re-index)
    let has_custom: bool = c
        .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name='custom_title'")?
        .exists([])?;
    if !has_custom {
        c.execute_batch("ALTER TABLE sessions ADD COLUMN custom_title TEXT")?;
    }
    // v0.3: a title written by Claude (`sb titles`), and whether each chat's folder still exists
    if !c
        .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name='ai_title'")?
        .exists([])?
    {
        c.execute_batch("ALTER TABLE sessions ADD COLUMN ai_title TEXT")?;
    }
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS folder_status(
           machine TEXT, path TEXT, present INTEGER, resolved TEXT, checked_at INTEGER,
           PRIMARY KEY(machine, path));",
    )?;
    // v0.4: helper chats (subagents/forks), tokens per chat, token usage per model call,
    // Codex rate-limit readings, and the per-machine tool status (Machines tab)
    for (col, decl) in [
        ("helper", "INTEGER DEFAULT 0"),
        ("tokens", "INTEGER DEFAULT 0"),
    ] {
        if !c
            .prepare("SELECT 1 FROM pragma_table_info('sessions') WHERE name=?1")?
            .exists([col])?
        {
            c.execute_batch(&format!("ALTER TABLE sessions ADD COLUMN {col} {decl}"))?;
        }
    }
    let had_usage = c
        .prepare("SELECT 1 FROM sqlite_master WHERE name='usage'")?
        .exists([])?;
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS usage(
           session INTEGER REFERENCES sessions(id) ON DELETE CASCADE, epoch INTEGER, model TEXT,
           input INTEGER, output INTEGER, cache_write INTEGER, cache_read INTEGER);
         CREATE INDEX IF NOT EXISTS usage_session ON usage(session);
         CREATE INDEX IF NOT EXISTS usage_epoch ON usage(epoch);
         CREATE TABLE IF NOT EXISTS rate_limits(
           session INTEGER REFERENCES sessions(id) ON DELETE CASCADE, epoch INTEGER, name TEXT,
           used_percent REAL, window_minutes INTEGER, resets_at INTEGER, plan TEXT);
         CREATE TABLE IF NOT EXISTS machine_status(machine TEXT PRIMARY KEY, json TEXT, checked_at INTEGER);",
    )?;
    // v0.5: key/value facts about this index (role primary/replica, archive root, mirror), and chats
    // continued on another machine or in another folder
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT);
         CREATE TABLE IF NOT EXISTS moves(
           uid TEXT, tool TEXT, from_machine TEXT, to_machine TEXT, dir TEXT, at INTEGER);
         CREATE INDEX IF NOT EXISTS moves_uid ON moves(uid, tool);",
    )?;
    // v0.6: shell commands per chat (snippets), secret alarms, the ideas inbox
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS commands(
           session INTEGER REFERENCES sessions(id) ON DELETE CASCADE, ts TEXT, cmd TEXT, ok INTEGER);
         CREATE INDEX IF NOT EXISTS commands_session ON commands(session);
         CREATE TABLE IF NOT EXISTS alarms(
           id INTEGER PRIMARY KEY, tag TEXT UNIQUE, rule TEXT, prefix TEXT, len INTEGER,
           uid TEXT, tool TEXT, machine TEXT, title TEXT, at INTEGER, ack INTEGER DEFAULT 0);
         CREATE TABLE IF NOT EXISTS todos(
           key TEXT PRIMARY KEY, uid TEXT, tool TEXT, machine TEXT, ts TEXT, source TEXT, title TEXT,
           state TEXT DEFAULT 'new', created INTEGER);",
    )?;
    if meta(&c, "commands_v").is_none() && !is_replica(&c) {
        // older indexes have no commands yet: read every chat again on the next index
        c.execute("UPDATE files SET size=-1", [])?;
        set_meta(&c, "commands_v", "1")?;
    }
    if !had_usage {
        // chats indexed by an older version have no token data yet: read them again on the next index
        c.execute("UPDATE files SET size=-1", [])?;
    }
    Ok(c)
}

/// A value from the meta table.
pub fn meta(c: &Connection, key: &str) -> Option<String> {
    c.query_row("SELECT value FROM meta WHERE key=?1", [key], |r| r.get(0))
        .ok()
}

pub fn set_meta(c: &Connection, key: &str, value: &str) -> Result<()> {
    c.execute("INSERT INTO meta(key, value) VALUES (?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", [key, value])?;
    Ok(())
}

/// Is this index a read-only copy pushed by the primary (`sb replicate`)?
pub fn is_replica(c: &Connection) -> bool {
    meta(c, "role").as_deref() == Some("replica")
}

/// Remember that a chat was continued on `to` in `dir`.
pub fn record_move(
    c: &Connection,
    uid: &str,
    tool: &str,
    from: &str,
    to: &str,
    dir: &str,
) -> Result<()> {
    let last: Option<(String, String)> = c
        .query_row(
            "SELECT to_machine, dir FROM moves WHERE uid=?1 AND tool=?2 ORDER BY at DESC, rowid DESC LIMIT 1",
            [uid, tool],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok();
    if last.as_ref().is_some_and(|(m, d)| m == to && d == dir) {
        return Ok(()); // already the latest place
    }
    c.execute(
        "INSERT INTO moves(uid, tool, from_machine, to_machine, dir, at) VALUES (?1,?2,?3,?4,?5,?6)",
        params![uid, tool, from, to, dir, chrono::Utc::now().timestamp()],
    )?;
    Ok(())
}

/// The archived transcript file of a session (a path on the primary).
pub fn transcript_path(c: &Connection, session: i64) -> Option<String> {
    c.query_row("SELECT path FROM files WHERE session=?1", [session], |r| {
        r.get(0)
    })
    .ok()
}

/// A session by tool + machine + uid (stable across machines, unlike the row id).
pub fn session_by_uid(c: &Connection, machine: &str, tool: &str, uid: &str) -> Option<i64> {
    c.query_row(
        "SELECT id FROM sessions WHERE machine=?1 AND tool=?2 AND uid=?3 ORDER BY ended DESC LIMIT 1",
        [machine, tool, uid],
        |r| r.get(0),
    )
    .ok()
}

#[derive(Default, Debug)]
pub struct IndexStats {
    pub seen: usize,
    pub indexed: usize,
    pub messages: usize,
    pub redacted: usize,
    pub errors: usize,
    /// secrets seen for the first time (secret alarm)
    pub alarms: usize,
}

/// Walk <root>/<machine>/<tool>/..., (re)index every new or changed transcript.
pub fn index(c: &mut Connection, root: &Path, verbose: bool) -> Result<IndexStats> {
    let mut st = IndexStats::default();
    // the first run with secret alarms only takes stock (every chat is read again, nothing alarms)
    let baseline = meta(c, "alarms_baseline").is_none();
    if baseline {
        c.execute("UPDATE files SET size=-1", [])?;
    }
    if !is_replica(c) {
        let abs = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        set_meta(c, "archive_root", &abs.to_string_lossy())?;
    }
    for m in std::fs::read_dir(root).with_context(|| format!("read {}", root.display()))? {
        let m = m?;
        if !m.file_type()?.is_dir() {
            continue;
        }
        let machine = m.file_name().to_string_lossy().into_owned();
        for t in std::fs::read_dir(m.path())? {
            let t = t?;
            let Some(tool) = Tool::from_dir(&t.file_name().to_string_lossy()) else {
                continue;
            };
            for e in walkdir::WalkDir::new(t.path())
                .into_iter()
                .filter_map(|e| e.ok())
            {
                if !e.file_type().is_file() || !parse::is_transcript(tool, e.path()) {
                    continue;
                }
                st.seen += 1;
                match index_file(c, &machine, tool, e.path(), baseline, &mut st) {
                    Ok(true) if verbose => eprintln!("indexed {}", e.path().display()),
                    Ok(_) => {}
                    Err(err) => {
                        st.errors += 1;
                        eprintln!("!! {}: {err:#}", e.path().display());
                    }
                }
            }
        }
    }
    // Claude's plan limits, as its status line saw them (<machine>/limits/claude.json)
    if let Err(e) = crate::limits::index_files(c, root) {
        eprintln!("!! limits: {e:#}");
    }
    if baseline {
        set_meta(c, "alarms_baseline", &chrono::Utc::now().to_rfc3339())?;
    }
    Ok(st)
}

fn index_file(
    c: &mut Connection,
    machine: &str,
    tool: Tool,
    path: &Path,
    baseline: bool,
    st: &mut IndexStats,
) -> Result<bool> {
    let meta = std::fs::metadata(path)?;
    let size = meta.len() as i64;
    let mtime = meta.modified()?.duration_since(UNIX_EPOCH)?.as_secs() as i64;
    let key = path.to_string_lossy().into_owned();
    let prev: Option<(i64, i64, Option<i64>)> = c
        .query_row(
            "SELECT size, mtime, session FROM files WHERE path=?1",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .ok();
    if let Some((s, m, _)) = prev
        && s == size
        && m == mtime
    {
        return Ok(false);
    }
    let mtime_iso = chrono::DateTime::from_timestamp(mtime, 0)
        .map(|d| d.to_rfc3339())
        .unwrap_or_default();
    let sess = parse::parse(tool, path, &mtime_iso)?;
    let tx = c.transaction()?;
    // keep hidden flag, tags, the user's title and Claude's title across re-index
    let mut keep: Option<(i64, String, Option<String>, Option<String>)> = None;
    if let Some((_, _, Some(old))) = prev {
        keep = tx
            .query_row(
                "SELECT hidden, tags, custom_title, ai_title FROM sessions WHERE id=?1",
                [old],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .ok();
        tx.execute("DELETE FROM messages WHERE session=?1", [old])?;
        tx.execute("DELETE FROM usage WHERE session=?1", [old])?;
        tx.execute("DELETE FROM rate_limits WHERE session=?1", [old])?;
        tx.execute("DELETE FROM commands WHERE session=?1", [old])?;
        tx.execute("DELETE FROM sessions WHERE id=?1", [old])?;
    }
    // secret alarm: high-confidence secrets in the raw text (only a fingerprint is kept)
    {
        let shown_title = keep
            .as_ref()
            .and_then(|k| k.2.clone().or(k.3.clone()))
            .unwrap_or_else(|| redact(&sess.title).0);
        let mut ins = tx.prepare(
            "INSERT OR IGNORE INTO alarms(tag, rule, prefix, len, uid, tool, machine, title, at, ack)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        )?;
        let now = chrono::Utc::now().timestamp();
        for text in sess
            .msgs
            .iter()
            .map(|m| m.text.as_str())
            .chain(sess.commands.iter().map(|c| c.cmd.as_str()))
        {
            for h in crate::redact::alarming(text) {
                let n = ins.execute(params![
                    h.tag,
                    h.rule,
                    h.prefix,
                    h.len as i64,
                    sess.id,
                    tool.name(),
                    machine,
                    shown_title,
                    now,
                    baseline as i64
                ])?;
                if n > 0 && !baseline {
                    st.alarms += 1;
                }
            }
        }
    }
    let mut red = 0;
    let msgs: Vec<_> = sess
        .msgs
        .iter()
        .map(|m| {
            let (t, n) = redact(&m.text);
            red += n;
            (m, t)
        })
        .collect();
    let (title, n) = redact(&sess.title);
    red += n;
    let (hidden, tags, custom, ai) = keep.unwrap_or((0, String::new(), None, None));
    let tokens: i64 = sess.usage.iter().map(|u| u.total()).sum();
    tx.execute(
        "INSERT INTO sessions(uid, tool, machine, project, title, started, ended, n_msgs, redacted, hidden, tags, custom_title, ai_title, helper, tokens)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15)",
        params![sess.id, tool.name(), machine, sess.project, title, sess.started, sess.ended, msgs.len() as i64, red as i64, hidden, tags, custom, ai, sess.helper as i64, tokens],
    )?;
    let sid = tx.last_insert_rowid();
    {
        let epoch = |ts: &str| {
            chrono::DateTime::parse_from_rfc3339(ts)
                .map(|d| d.timestamp())
                .ok()
        };
        let mut ins = tx.prepare(
            "INSERT INTO usage(session, epoch, model, input, output, cache_write, cache_read) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        )?;
        for u in &sess.usage {
            ins.execute(params![
                sid,
                epoch(&u.ts),
                u.model,
                u.input,
                u.output,
                u.cache_write,
                u.cache_read
            ])?;
        }
        let mut ins = tx.prepare(
            "INSERT INTO rate_limits(session, epoch, name, used_percent, window_minutes, resets_at, plan) VALUES (?1,?2,?3,?4,?5,?6,?7)",
        )?;
        for l in &sess.limits {
            ins.execute(params![
                sid,
                epoch(&l.ts),
                l.name,
                l.used_percent,
                l.window_minutes,
                l.resets_at,
                l.plan
            ])?;
        }
        let mut ins =
            tx.prepare("INSERT INTO commands(session, ts, cmd, ok) VALUES (?1,?2,?3,?4)")?;
        for cm in &sess.commands {
            let (cmd, _) = redact(&cm.cmd);
            ins.execute(params![sid, cm.ts, cmd, cm.ok.map(|o| o as i64)])?;
        }
    }
    {
        let mut ins = tx.prepare(
            "INSERT INTO messages(session, ord, role, kind, ts, text) VALUES (?1,?2,?3,?4,?5,?6)",
        )?;
        for (i, (m, t)) in msgs.iter().enumerate() {
            ins.execute(params![sid, i as i64, m.role, m.kind, m.ts, t])?;
        }
    }
    tx.execute(
        "INSERT INTO files(path, size, mtime, session) VALUES (?1,?2,?3,?4)
         ON CONFLICT(path) DO UPDATE SET size=excluded.size, mtime=excluded.mtime, session=excluded.session",
        params![key, size, mtime, sid],
    )?;
    tx.commit()?;
    st.indexed += 1;
    st.messages += msgs.len();
    st.redacted += red;
    Ok(true)
}

#[derive(Debug, Clone, Default)]
pub struct SessionRow {
    pub id: i64,
    pub uid: String,
    pub tool: String,
    pub machine: String,
    pub project: String,
    pub title: String,
    pub custom_title: Option<String>,
    pub ai_title: Option<String>,
    pub ended: String,
    pub n_msgs: i64,
    pub snippet: Option<String>,
    /// Does the chat's folder exist on its machine? None = not checked / machine unreachable.
    pub folder_ok: Option<bool>,
    /// The real folder (for Cursor, decoded from its project name), when known.
    pub resolved: Option<String>,
    /// A chat an agent started for itself (subagent / fork)
    pub helper: bool,
    /// All tokens of the chat (input + output + cache write + cache read); 0 = no data (Cursor)
    pub tokens: i64,
    /// Where the chat was last continued (`sb move`): (machine, folder)
    pub moved: Option<(String, String)>,
    /// The same chat (tool + id) also synced from other machines: the machine it started on, when
    /// that isn't the one shown (the newest copy is shown; "moved from → to")
    pub origin: Option<String>,
    /// When the chat started (RFC 3339)
    pub started: String,
    /// Pinned by the user (tag "pin"): shown at the top of the list
    pub pinned: bool,
    /// Its secrets were masked with `sb scrub` (tag "scrubbed"): no red ! any more
    pub scrubbed: bool,
    /// The user's own labels (l), e.g. homelab
    pub labels: Vec<String>,
}

impl SessionRow {
    /// The user's title if set, else Claude's, else the one guessed from the first message.
    pub fn display_title(&self) -> &str {
        [self.custom_title.as_deref(), self.ai_title.as_deref()]
            .into_iter()
            .flatten()
            .find(|t| !t.trim().is_empty())
            .unwrap_or(&self.title)
    }

    /// The folder known to be missing on its machine.
    pub fn folder_missing(&self) -> bool {
        self.folder_ok == Some(false)
    }

    /// The chat as it lives now: at its latest move target, else where it was written.
    pub fn current(&self) -> SessionRow {
        match &self.moved {
            Some((m, d)) => SessionRow {
                machine: m.clone(),
                project: d.clone(),
                folder_ok: None,
                resolved: None,
                ..self.clone()
            },
            None => self.clone(),
        }
    }
}

/// Search words (a trailing * means prefix), without empty ones.
fn words(q: &str) -> Vec<&str> {
    q.split_whitespace()
        .filter(|w| !w.trim_end_matches('*').is_empty())
        .collect()
}

/// Where the words must appear.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Scope {
    /// in the chat text or the title
    #[default]
    All,
    Title,
    Chat,
    /// shell commands from past chats (snippets), not chats
    Commands,
}

impl Scope {
    pub fn next(self) -> Scope {
        match self {
            Scope::All => Scope::Title,
            Scope::Title => Scope::Chat,
            Scope::Chat => Scope::Commands,
            Scope::Commands => Scope::All,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Scope::All => "chat or title",
            Scope::Title => "title only",
            Scope::Chat => "chat text only",
            Scope::Commands => "commands",
        }
    }
}

/// A parsed search: words plus `t:` / `c:` (scope), `m:<machine>` and `tool:<tool>` filters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Query {
    pub words: Vec<String>,
    pub scope: Scope,
    pub machine: Option<String>,
    pub tool: Option<String>,
    /// local day YYYY-MM-DD (`day:15/11/2026`): chats with a message that day
    pub day: Option<String>,
    /// `label:homelab`: only chats with this label
    pub label: Option<String>,
}

/// dd/mm/yyyy (or yyyy-mm-dd) -> yyyy-mm-dd
pub fn parse_day(v: &str) -> Option<String> {
    let d = chrono::NaiveDate::parse_from_str(v, "%d/%m/%Y")
        .or_else(|_| chrono::NaiveDate::parse_from_str(v, "%Y-%m-%d"))
        .ok()?;
    Some(d.format("%Y-%m-%d").to_string())
}

/// `t:` / `c:` (alone or glued to a word) set the scope for the whole search and win over
/// `default` (the scope chosen with Ctrl-T); `m:desk` / `machine:desk` and `tool:codex` filter.
pub fn parse_query(q: &str, default: Scope) -> Query {
    let mut out = Query {
        scope: default,
        ..Default::default()
    };
    for tok in q.split_whitespace() {
        let (k, v) = tok.split_once(':').unwrap_or(("", tok));
        match k.to_lowercase().as_str() {
            "t" | "title" => {
                out.scope = Scope::Title;
                out.words.push(v.to_string());
            }
            "c" | "chat" => {
                out.scope = Scope::Chat;
                out.words.push(v.to_string());
            }
            "cmd" | "command" => {
                out.scope = Scope::Commands;
                out.words.push(v.to_string());
            }
            "m" | "machine" if !v.is_empty() => out.machine = Some(v.to_lowercase()),
            "tool" if !v.is_empty() => out.tool = Some(v.to_lowercase()),
            "day" | "d" if parse_day(v).is_some() => out.day = parse_day(v),
            "label" | "l" if clean_label(v).is_some() => out.label = clean_label(v),
            _ => out.words.push(tok.to_string()),
        }
    }
    out.words.retain(|w| !w.trim_end_matches('*').is_empty());
    out
}

/// Which chats to list.
#[derive(Debug, Clone, Copy, Default)]
pub struct Filter {
    /// also the hidden ones
    pub hidden: bool,
    /// also chats an agent started for itself (subagents, forks)
    pub helpers: bool,
}

/// Sessions, newest first. With a query: sessions with a matching message or a matching title
/// (all words), plus a snippet of the first message hit (or of the title).
pub fn sessions(c: &Connection, query: Option<&str>, f: Filter) -> Result<Vec<SessionRow>> {
    sessions_q(c, &parse_query(query.unwrap_or(""), Scope::All), f)
}

/// What makes two rows the same chat: tool + the chat's own id. Rows without one, and helper chats
/// (subagents/forks carry their parent's session id), always stay apart.
const KEY: &str =
    "CASE WHEN coalesce(s.uid,'')='' OR coalesce(s.helper,0)=1 THEN 'row:' || s.id ELSE s.uid END";

/// The newest chat overall (the green ● goes there, also in search results).
pub fn newest_id(c: &Connection) -> Option<i64> {
    c.query_row(
        "SELECT id FROM sessions WHERE n_msgs > 0 AND coalesce(helper,0)=0 ORDER BY ended DESC LIMIT 1",
        [],
        |r| r.get(0),
    )
    .ok()
}

fn arg(args: &mut Vec<String>, v: String) -> String {
    args.push(v);
    format!("?{}", args.len())
}

/// Sessions for a parsed query. The full-text match runs once for all chats (not once per chat),
/// so even a one-letter search over 100k+ messages stays fast.
pub fn sessions_q(c: &Connection, q: &Query, f: Filter) -> Result<Vec<SessionRow>> {
    let mut args: Vec<String> = Vec::new();
    let mut cond = String::from(if f.hidden { "" } else { "AND s.hidden=0" });
    if !f.helpers {
        cond.push_str(" AND coalesce(s.helper,0)=0");
    }
    if let Some(m) = &q.machine {
        cond.push_str(&format!(
            " AND lower(s.machine)={}",
            arg(&mut args, m.clone())
        ));
    }
    if let Some(t) = &q.tool {
        cond.push_str(&format!(" AND lower(s.tool)={}", arg(&mut args, t.clone())));
    }
    if let Some(l) = &q.label {
        cond.push_str(&format!(
            " AND (' ' || coalesce(s.tags,'') || ' ') LIKE '% ' || {} || ' %'",
            arg(&mut args, l.clone())
        ));
    }
    if let Some(d) = &q.day {
        let p = arg(&mut args, d.clone());
        cond.push_str(&format!(
            " AND EXISTS (SELECT 1 FROM sessions s3 JOIN messages m3 ON m3.session=s3.id
                          WHERE s3.tool=s.tool AND {k3}={k}
                            AND date(coalesce(nullif(m3.ts,''), s3.ended),'localtime')={p})",
            k3 = KEY.replace("s.", "s3."),
            k = KEY
        ));
    }
    // one row per chat: the same tool + id synced from several machines shows its newest copy
    cond.push_str(&format!(
        " AND s.id IN (SELECT id FROM (SELECT s2.id, row_number() OVER (PARTITION BY s2.tool, {k2} ORDER BY s2.ended DESC, s2.id DESC) rn
                                       FROM sessions s2 WHERE s2.n_msgs > 0) WHERE rn=1)",
        k2 = KEY.replace("s.", "s2.")
    ));
    let row = |r: &rusqlite::Row| {
        Ok(SessionRow {
            id: r.get(0)?,
            uid: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
            tool: r.get(2)?,
            machine: r.get(3)?,
            project: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            title: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
            custom_title: r.get(6)?,
            ai_title: r.get(7)?,
            ended: r.get::<_, Option<String>>(8)?.unwrap_or_default(),
            n_msgs: r.get(9)?,
            folder_ok: r.get::<_, Option<i64>>(10)?.map(|p| p != 0),
            resolved: r.get(11)?,
            helper: r.get::<_, Option<i64>>(12)?.unwrap_or(0) != 0,
            tokens: r.get::<_, Option<i64>>(13)?.unwrap_or(0),
            moved: r.get::<_, Option<String>>(14)?.and_then(|m| {
                m.split_once('\t')
                    .map(|(a, b)| (a.to_string(), b.to_string()))
            }),
            origin: r.get::<_, Option<String>>(15)?.filter(|o| !o.is_empty()),
            started: r.get::<_, Option<String>>(16)?.unwrap_or_default(),
            pinned: r
                .get::<_, Option<String>>(17)?
                .is_some_and(|t| has_tag(&t, PIN)),
            scrubbed: r
                .get::<_, Option<String>>(17)?
                .is_some_and(|t| has_tag(&t, SCRUBBED)),
            labels: labels_in(&r.get::<_, Option<String>>(17)?.unwrap_or_default()),
            // column 18: the text of the first matching message (turned into a snippet below)
            snippet: r.get(18)?,
        })
    };
    const COLS: &str = "s.id, s.uid, s.tool, s.machine, s.project, s.title, s.custom_title, s.ai_title, s.ended, s.n_msgs,
        fs.present, fs.resolved, s.helper, s.tokens,
        (SELECT mv.to_machine || char(9) || mv.dir FROM moves mv WHERE mv.uid=s.uid AND mv.tool=s.tool ORDER BY mv.at DESC LIMIT 1),
        (SELECT o.machine FROM sessions o WHERE o.tool=s.tool AND o.uid=s.uid AND o.uid<>'' AND o.machine<>s.machine
           AND coalesce(o.helper,0)=0 AND coalesce(s.helper,0)=0
           ORDER BY o.started LIMIT 1),
        s.started, s.tags";
    const FROM: &str =
        "sessions s LEFT JOIN folder_status fs ON fs.machine=s.machine AND fs.path=s.project";
    let ws: Vec<&str> = q.words.iter().map(String::as_str).collect();
    let run = |sql: &str, args: &[String]| -> Result<Vec<SessionRow>> {
        Ok(c.prepare(sql)?
            .query_map(rusqlite::params_from_iter(args.iter()), row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    };
    if ws.is_empty() {
        let sql = format!(
            "SELECT {COLS}, NULL FROM {FROM} WHERE s.n_msgs > 0 {cond} ORDER BY s.ended DESC"
        );
        return run(&sql, &args);
    }
    // one LIKE pattern per word against "custom title + Claude's title + auto title"
    let like: Vec<String> = ws
        .iter()
        .map(|w| {
            let w = w.trim_end_matches('*').replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
            let p = arg(&mut args, format!("%{w}%"));
            format!("(coalesce(s.custom_title,'') || ' ' || coalesce(s.ai_title,'') || ' ' || coalesce(s.title,'')) LIKE {p} ESCAPE '\\'")
        })
        .collect();
    let like = like.join(" AND ");
    let sql = if q.scope == Scope::Title {
        format!("SELECT {COLS}, NULL FROM {FROM} WHERE ({like}) {cond} ORDER BY s.ended DESC")
    } else {
        let fts = arg(&mut args, fts_query(&ws.join(" ")));
        let hit = if q.scope == Scope::Chat {
            "h.mid IS NOT NULL".to_string()
        } else {
            format!("(h.mid IS NOT NULL OR ({like}))")
        };
        // hits are counted per chat (tool + id), so a hit in any copy of a chat finds its newest copy
        format!(
            "WITH hits AS (SELECT hs.tool, {hk} AS k, min(m.id) AS mid FROM messages_fts f JOIN messages m ON m.id=f.rowid
                           JOIN sessions hs ON hs.id=m.session
                           WHERE messages_fts MATCH {fts} GROUP BY hs.tool, {hk})
             SELECT {COLS}, (SELECT text FROM messages WHERE id=h.mid)
             FROM {FROM} LEFT JOIN hits h ON h.tool=s.tool AND h.k={KEY}
             WHERE {hit} {cond}
             ORDER BY s.ended DESC",
            hk = KEY.replace("s.", "hs.")
        )
    };
    // the LIKE parameters are unused in chat-only searches; SQLite allows unused numbered ones
    let mut out = run(&sql, &args)?;
    // a snippet line only for hits in the chat text; a title hit is visible in the title itself
    for r in out.iter_mut() {
        r.snippet = r.snippet.take().map(|text| snippet(&text, &ws));
    }
    Ok(out)
}

/// About a dozen words around the first hit, hits wrapped in \x01 … \x02 (one line).
pub fn snippet(text: &str, ws: &[&str]) -> String {
    const BEFORE: usize = 5;
    const WORDS: usize = 14;
    let toks: Vec<&str> = text.split_whitespace().collect();
    let lw: Vec<String> = ws
        .iter()
        .map(|w| w.trim_end_matches('*').to_lowercase())
        .collect();
    let hit = toks.iter().position(|t| {
        let t = t.to_lowercase();
        lw.iter().any(|w| t.contains(w.as_str()))
    });
    let start = hit.map(|h| h.saturating_sub(BEFORE)).unwrap_or(0);
    let end = (start + WORDS).min(toks.len());
    let mut s = toks[start..end].join(" ");
    if s.chars().count() > 200 {
        s = s.chars().take(200).collect();
    }
    let s = mark(&s, ws);
    format!(
        "{}{s}{}",
        if start > 0 { "…" } else { "" },
        if end < toks.len() { "…" } else { "" }
    )
}

/// Wrap every case-insensitive occurrence of the words in \x01 … \x02.
fn mark(text: &str, ws: &[&str]) -> String {
    let lower = text.to_lowercase();
    if lower.len() != text.len() {
        return text.to_string(); // lowercasing changed byte offsets; don't risk bad slicing
    }
    let mut hit = vec![false; text.len()];
    for w in ws {
        let w = w.trim_end_matches('*').to_lowercase();
        for (i, _) in lower.match_indices(&w) {
            hit[i..i + w.len()].iter_mut().for_each(|h| *h = true);
        }
    }
    let mut out = String::new();
    let mut on = false;
    for (i, ch) in text.char_indices() {
        if hit[i] != on {
            out.push(if hit[i] { '\u{1}' } else { '\u{2}' });
            on = hit[i];
        }
        out.push(ch);
    }
    if on {
        out.push('\u{2}');
    }
    out
}

/// User input -> safe FTS5 query: every word quoted, all must match; a trailing * keeps prefix search.
pub fn fts_query(q: &str) -> String {
    words(q)
        .into_iter()
        .map(|w| {
            let (w, star) = w.strip_suffix('*').map(|w| (w, "*")).unwrap_or((w, ""));
            format!("\"{}\"{star}", w.replace('"', "\"\""))
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[derive(Debug, Clone)]
pub struct MsgRow {
    pub role: String,
    pub kind: String,
    pub ts: String,
    pub text: String,
}

/// The tag that pins a chat to the top of the list.
pub const PIN: &str = "pin";
pub const SCRUBBED: &str = "scrubbed";

/// Is `tag` in a space-separated tag list?
pub fn has_tag(tags: &str, tag: &str) -> bool {
    tags.split_whitespace().any(|t| t == tag)
}

/// Pin or unpin a chat (the tag "pin" in its tags; tags survive re-indexing).
pub fn set_pinned(c: &Connection, session: i64, pin: bool) -> Result<()> {
    set_tag(c, session, PIN, pin)
}

/// Add or remove one tag of a chat.
pub fn set_tag(c: &Connection, session: i64, tag: &str, on: bool) -> Result<()> {
    let tags: String = c
        .query_row(
            "SELECT coalesce(tags,'') FROM sessions WHERE id=?1",
            [session],
            |r| r.get(0),
        )
        .unwrap_or_default();
    let mut t: Vec<&str> = tags.split_whitespace().filter(|t| *t != tag).collect();
    if on {
        t.push(tag);
    }
    c.execute(
        "UPDATE sessions SET tags=?2 WHERE id=?1",
        params![session, t.join(" ")],
    )?;
    Ok(())
}

/// A label as stored: lower case letters, digits, - and _ (a leading # is dropped). Not "pin" or
/// "scrubbed", which sb uses itself.
pub fn clean_label(s: &str) -> Option<String> {
    let l: String = s
        .trim()
        .trim_start_matches('#')
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    (!l.is_empty() && l != PIN && l != SCRUBBED).then_some(l)
}

/// The user's labels among a chat's tags.
pub fn labels_in(tags: &str) -> Vec<String> {
    tags.split_whitespace()
        .filter(|t| *t != PIN && *t != SCRUBBED)
        .map(String::from)
        .collect()
}

/// Set a chat's labels (every copy of it: same tool and id), keeping pin and scrubbed.
pub fn set_labels(c: &Connection, tool: &str, uid: &str, labels: &[String]) -> Result<()> {
    let mut want: Vec<String> = labels.iter().filter_map(|l| clean_label(l)).collect();
    want.dedup();
    let rows: Vec<(i64, String)> = c
        .prepare("SELECT id, coalesce(tags,'') FROM sessions WHERE tool=?1 AND uid=?2 AND uid<>''")?
        .query_map([tool, uid], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, tags) in rows {
        let mut t: Vec<String> = tags
            .split_whitespace()
            .filter(|t| *t == PIN || *t == SCRUBBED)
            .map(String::from)
            .collect();
        t.extend(want.iter().cloned());
        c.execute(
            "UPDATE sessions SET tags=?2 WHERE id=?1",
            params![id, t.join(" ")],
        )?;
    }
    Ok(())
}

/// Every label in use, sorted.
pub fn all_labels(c: &Connection) -> Vec<String> {
    let mut set = std::collections::BTreeSet::new();
    if let Ok(mut st) = c.prepare("SELECT tags FROM sessions WHERE coalesce(tags,'')<>''") {
        if let Ok(it) = st.query_map([], |r| r.get::<_, String>(0)) {
            for t in it.flatten() {
                set.extend(labels_in(&t));
            }
        }
    }
    set.into_iter().collect()
}

/// Ids of the chats that ever raised a secret alarm (the red ! in the list, until scrubbed).
pub fn alarm_uids(c: &Connection) -> std::collections::HashSet<String> {
    let Ok(mut st) = c.prepare("SELECT DISTINCT uid FROM alarms WHERE uid<>''") else {
        return Default::default();
    };
    st.query_map([], |r| r.get::<_, String>(0))
        .map(|it| it.filter_map(|x| x.ok()).collect())
        .unwrap_or_default()
}

/// Chats with a secret alarm that are not marked scrubbed yet (the red ! in the list).
pub fn unscrubbed_alarm_uids(c: &Connection) -> Vec<String> {
    let sql = "SELECT DISTINCT a.uid FROM alarms a WHERE a.uid<>'' AND NOT EXISTS
                 (SELECT 1 FROM sessions s WHERE s.uid=a.uid AND (' ' || coalesce(s.tags,'') || ' ') LIKE '% scrubbed %')
               ORDER BY a.uid";
    let Ok(mut st) = c.prepare(sql) else {
        return Vec::new();
    };
    st.query_map([], |r| r.get::<_, String>(0))
        .map(|it| it.filter_map(|x| x.ok()).collect())
        .unwrap_or_default()
}

/// For the preview pane: the first `first` and the last `last` text messages of a chat
/// (no tool calls, results or thinking), in order, and how many text messages it has.
pub fn preview_messages(
    c: &Connection,
    session: i64,
    first: usize,
    last: usize,
) -> Result<(Vec<MsgRow>, usize)> {
    const TEXT: &str = "session=?1 AND kind NOT IN ('tool_call','tool_result','thinking')";
    let n: usize = c.query_row(
        &format!("SELECT count(*) FROM messages WHERE {TEXT}"),
        [session],
        |r| r.get::<_, i64>(0),
    )? as usize;
    let get = |sql: String| -> Result<Vec<MsgRow>> {
        let mut st = c.prepare(&sql)?;
        let rows = st
            .query_map([session], |r| {
                Ok(MsgRow {
                    role: r.get(0)?,
                    kind: r.get(1)?,
                    ts: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                    text: r.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    };
    let mut out = get(format!(
        "SELECT role, kind, ts, text FROM messages WHERE {TEXT} ORDER BY ord LIMIT {first}"
    ))?;
    if n > first {
        let tail = last.min(n - first);
        let mut end = get(format!(
            "SELECT role, kind, ts, text FROM messages WHERE {TEXT} ORDER BY ord DESC LIMIT {tail}"
        ))?;
        end.reverse();
        out.extend(end);
    }
    Ok((out, n))
}

pub fn messages(c: &Connection, session: i64) -> Result<Vec<MsgRow>> {
    let mut st =
        c.prepare("SELECT role, kind, ts, text FROM messages WHERE session=?1 ORDER BY ord")?;
    let rows = st
        .query_map([session], |r| {
            Ok(MsgRow {
                role: r.get(0)?,
                kind: r.get(1)?,
                ts: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                text: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows)
}

/// Set the user's title; None or empty goes back to the automatic one.
pub fn set_custom_title(c: &Connection, session: i64, title: Option<&str>) -> Result<()> {
    let t = title.map(str::trim).filter(|t| !t.is_empty());
    c.execute(
        "UPDATE sessions SET custom_title=?2 WHERE id=?1",
        params![session, t],
    )?;
    Ok(())
}

/// Store Claude's title for a session.
pub fn set_ai_title(c: &Connection, session: i64, title: &str) -> Result<()> {
    c.execute(
        "UPDATE sessions SET ai_title=?2 WHERE id=?1",
        params![session, title],
    )?;
    Ok(())
}

pub fn set_hidden(c: &Connection, session: i64, hidden: bool) -> Result<()> {
    c.execute(
        "UPDATE sessions SET hidden=?2 WHERE id=?1",
        params![session, hidden as i64],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_tag_toggles_and_keeps_other_tags() {
        assert!(has_tag("work pin", PIN));
        assert!(!has_tag("pinned", PIN));
    }

    #[test]
    fn quotes_words() {
        assert_eq!(fts_query("wd sync*"), "\"wd\" \"sync\"*");
        assert_eq!(fts_query("a\"b"), "\"a\"\"b\"");
        assert_eq!(fts_query("* x"), "\"x\"");
    }

    fn add(c: &Connection, title: &str, text: &str, ended: &str) -> i64 {
        c.execute(
            "INSERT INTO sessions(uid, tool, machine, project, title, started, ended, n_msgs, redacted)
             VALUES (?1,'claude','m','/p',?1,?2,?2,1,0)",
            params![title, ended],
        )
        .unwrap();
        let id = c.last_insert_rowid();
        c.execute(
            "INSERT INTO messages(session, ord, role, kind, ts, text) VALUES (?1,0,'user','text',?2,?3)",
            params![id, ended, text],
        )
        .unwrap();
        id
    }

    #[test]
    fn commands_scope() {
        let q = parse_query("cmd:wd-sync m:desk", Scope::All);
        assert_eq!(
            (q.scope, q.words.clone(), q.machine.as_deref()),
            (Scope::Commands, vec!["wd-sync".to_string()], Some("desk"))
        );
        let mut s = Scope::All;
        let mut seen = vec![];
        for _ in 0..4 {
            s = s.next();
            seen.push(s);
        }
        assert_eq!(
            seen,
            vec![Scope::Title, Scope::Chat, Scope::Commands, Scope::All]
        );
    }

    #[test]
    fn search_matches_titles_and_text() {
        let dir = std::env::temp_dir().join(format!("sb-test-{}", std::process::id()));
        let c = open(&dir.join("t.db")).unwrap();
        let a = add(
            &c,
            "Backup the NAS",
            "rsync all the things",
            "2026-01-02T00:00:00Z",
        );
        let b = add(
            &c,
            "Fix the monitor",
            "the nas is slow",
            "2026-01-01T00:00:00Z",
        );
        let _ = add(&c, "Other", "nothing here", "2026-01-03T00:00:00Z");
        // "backup": title only; "nas": title of a + text of b
        let r = sessions(&c, Some("backup"), Filter::default()).unwrap();
        assert_eq!(r.iter().map(|r| r.id).collect::<Vec<_>>(), vec![a]);
        assert_eq!(r[0].snippet, None, "title-only hit: no snippet line");
        let r = sessions(&c, Some("nas"), Filter::default()).unwrap();
        assert_eq!(r.iter().map(|r| r.id).collect::<Vec<_>>(), vec![a, b]);
        // a custom title is searchable, shown, and can be cleared
        set_custom_title(&c, b, Some("Dell screen")).unwrap();
        let r = sessions(&c, Some("dell"), Filter::default()).unwrap();
        assert_eq!((r.len(), r[0].display_title()), (1, "Dell screen"));
        set_custom_title(&c, b, Some("  ")).unwrap();
        assert!(
            sessions(&c, Some("dell"), Filter::default())
                .unwrap()
                .is_empty()
        );
        // LIKE wildcards are literal
        assert!(
            sessions(&c, Some("%"), Filter::default())
                .unwrap()
                .is_empty()
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn query_prefixes_and_filters() {
        let l = parse_query("label:#HomeLab backup", Scope::All);
        assert_eq!(
            (l.label.as_deref(), l.words.clone()),
            (Some("homelab"), vec!["backup".to_string()])
        );
        assert_eq!(clean_label("pin"), None);
        assert_eq!(
            labels_in("pin homelab scrubbed boox"),
            vec!["homelab", "boox"]
        );
        let q = parse_query("t:backup nas m:DESK tool:codex", Scope::All);
        assert_eq!(q.scope, Scope::Title);
        assert_eq!(q.words, ["backup", "nas"]);
        assert_eq!(
            (q.machine.as_deref(), q.tool.as_deref()),
            (Some("desk"), Some("codex"))
        );
        assert_eq!(parse_query("c: x", Scope::Title).scope, Scope::Chat);
        assert_eq!(parse_query("x", Scope::Chat).scope, Scope::Chat);
        // a lone "t:" only sets the scope; unknown prefixes stay words (e.g. a URL)
        assert_eq!(parse_query("t: http://x", Scope::All).words, ["http://x"]);
    }

    #[test]
    fn scoped_search_filters_and_moves() {
        let dir = std::env::temp_dir().join(format!("sb-test-s-{}", std::process::id()));
        let c = open(&dir.join("t.db")).unwrap();
        let a = add(
            &c,
            "Backup the NAS",
            "rsync all the things",
            "2026-01-02T00:00:00Z",
        );
        let b = add(
            &c,
            "Fix the monitor",
            "the backup of nas is slow",
            "2026-01-01T00:00:00Z",
        );
        c.execute(
            "UPDATE sessions SET machine='desk', tool='codex' WHERE id=?1",
            [b],
        )
        .unwrap();
        let ids = |q: &str| {
            sessions(&c, Some(q), Filter::default())
                .unwrap()
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("backup"), vec![a, b]);
        assert_eq!(ids("t:backup"), vec![a]);
        assert_eq!(ids("c:backup"), vec![b]);
        assert_eq!(ids("backup m:desk"), vec![b]);
        assert_eq!(ids("tool:claude"), vec![a]);
        assert_eq!(ids("m:desk c:"), vec![b]);
        // moves: the newest one is where the chat lives now
        record_move(&c, "Fix the monitor", "codex", "desk", "box", "/old").unwrap();
        c.execute("UPDATE moves SET at=at-10", []).unwrap();
        record_move(&c, "Fix the monitor", "codex", "desk", "laptop", "/Users/x").unwrap();
        let r = sessions(&c, Some("m:desk"), Filter::default())
            .unwrap()
            .remove(0);
        assert_eq!(r.moved, Some(("laptop".into(), "/Users/x".into())));
        assert_eq!(
            (r.current().machine.as_str(), r.current().project.as_str()),
            ("laptop", "/Users/x")
        );
        // meta / replica role
        assert!(!is_replica(&c));
        set_meta(&c, "role", "replica").unwrap();
        assert!(is_replica(&c));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn one_row_per_chat_and_title_only_scope() {
        let dir = std::env::temp_dir().join(format!("sb-test-m-{}", std::process::id()));
        let c = open(&dir.join("t.db")).unwrap();
        // the same chat synced from two machines: the newest copy is shown, with where it came from
        let a = add(&c, "Backup plan", "rsync over ssh", "2026-01-01T10:00:00Z");
        let b = add(
            &c,
            "Backup plan",
            "rsync over ssh, continued",
            "2026-01-03T10:00:00Z",
        );
        c.execute(
            "UPDATE sessions SET machine='laptop', started='2026-01-01T09:00:00Z' WHERE id=?1",
            [b],
        )
        .unwrap();
        let other = add(&c, "Monitor", "backup cable", "2026-01-02T10:00:00Z");
        let all = sessions(&c, None, Filter::default()).unwrap();
        assert_eq!(all.iter().map(|r| r.id).collect::<Vec<_>>(), vec![b, other]);
        assert_eq!(all[0].origin.as_deref(), Some("m"));
        assert_eq!(all[1].origin, None);
        // a text hit only in the older copy still finds the chat (shown as its newest copy)
        let r = sessions(&c, Some("c:ssh"), Filter::default()).unwrap();
        assert_eq!(r.iter().map(|r| r.id).collect::<Vec<_>>(), vec![b]);
        // title-only: "backup" is in the text of `other` but only in the title of the plan
        let q = parse_query("backup", Scope::Title);
        let r = sessions_q(&c, &q, Filter::default()).unwrap();
        assert_eq!(r.iter().map(|r| r.id).collect::<Vec<_>>(), vec![b]);
        assert_eq!(r[0].snippet, None);
        assert_eq!(
            sessions(&c, Some("backup"), Filter::default())
                .unwrap()
                .len(),
            2
        );
        // day filter (local day of a message)
        let day = crate::when::day("2026-01-02T10:00:00Z")
            .unwrap()
            .format("%d/%m/%Y")
            .to_string();
        let r = sessions(&c, Some(&format!("day:{day}")), Filter::default()).unwrap();
        assert_eq!(r.iter().map(|r| r.id).collect::<Vec<_>>(), vec![other]);
        assert_eq!(newest_id(&c), Some(b));
        // a fork carries its parent's id but stays a separate (helper) chat
        let f = add(&c, "Backup plan", "fork work", "2026-01-09T10:00:00Z");
        c.execute("UPDATE sessions SET helper=1 WHERE id=?1", [f])
            .unwrap();
        assert_eq!(sessions(&c, None, Filter::default()).unwrap()[0].id, b);
        let with = sessions(
            &c,
            None,
            Filter {
                helpers: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            with.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![f, b, other]
        );
        let _ = a;
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn helpers_are_left_out_unless_asked_and_snippets_mark_hits() {
        let dir = std::env::temp_dir().join(format!("sb-test-h-{}", std::process::id()));
        let c = open(&dir.join("t.db")).unwrap();
        let a = add(&c, "Normal", "the backup ran", "2026-01-02T00:00:00Z");
        let b = add(&c, "Fork", "backup worker", "2026-01-01T00:00:00Z");
        c.execute("UPDATE sessions SET helper=1 WHERE id=?1", [b])
            .unwrap();
        let ids = |f| {
            sessions(&c, Some("backup"), f)
                .unwrap()
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids(Filter::default()), vec![a]);
        assert_eq!(
            ids(Filter {
                helpers: true,
                ..Default::default()
            }),
            vec![a, b]
        );
        assert_eq!(sessions(&c, None, Filter::default()).unwrap().len(), 1);
        let s = snippet(
            "one two three four five six seven eight Backup nine ten",
            &["backup"],
        );
        assert_eq!(s, "…four five six seven eight \u{1}Backup\u{2} nine ten");
        std::fs::remove_dir_all(dir).ok();
    }
}
