//! Readers for the chat formats. Each turns one transcript file into a Session.
//! Layout under the root: <root>/<machine>/<tool>/... (as written by chat-sync).
use regex::Regex;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::LazyLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tool {
    Claude,
    Codex,
    Cursor,
}

impl Tool {
    pub fn name(self) -> &'static str {
        match self {
            Tool::Claude => "claude",
            Tool::Codex => "codex",
            Tool::Cursor => "cursor",
        }
    }
    pub fn from_dir(s: &str) -> Option<Tool> {
        match s {
            "claude" => Some(Tool::Claude),
            "codex" => Some(Tool::Codex),
            "cursor" => Some(Tool::Cursor),
            _ => None,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Msg {
    pub role: String, // user | assistant | tool
    pub kind: String, // text | tool_call | tool_result | thinking
    pub ts: Option<String>,
    pub text: String,
}

/// Tokens of one model call (Claude: one API message; Codex: the growth between two token counts).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Usage {
    pub ts: String,
    pub model: String,
    /// input not served from the cache
    pub input: i64,
    pub output: i64,
    pub cache_write: i64,
    pub cache_read: i64,
}

impl Usage {
    pub fn total(&self) -> i64 {
        self.input + self.output + self.cache_write + self.cache_read
    }
}

/// A rate-limit reading the tool wrote into the chat (Codex does; Claude Code doesn't).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Limit {
    pub ts: String,
    /// "primary" / "secondary"
    pub name: String,
    pub used_percent: f64,
    pub window_minutes: i64,
    /// unix seconds
    pub resets_at: i64,
    pub plan: String,
}

/// A shell command an agent ran, and whether it worked (None = no result seen).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ShellCmd {
    pub ts: String,
    pub cmd: String,
    pub ok: Option<bool>,
}

#[derive(Debug, Default)]
pub struct Session {
    pub id: String,
    pub project: String,
    pub title: String,
    pub started: Option<String>,
    pub ended: Option<String>,
    pub msgs: Vec<Msg>,
    /// Short title from the first user message that yields one (used when the tool gives no title).
    pub auto_title: Option<String>,
    /// A helper chat an agent started itself (subagent / fork), not one the user typed into.
    pub helper: bool,
    pub usage: Vec<Usage>,
    pub limits: Vec<Limit>,
    /// shell commands the agent ran (Claude Bash, Codex shell / exec_command)
    pub commands: Vec<ShellCmd>,
    /// tool call id -> indexes in `commands` (results arrive later)
    cmd_ids: std::collections::HashMap<String, Vec<usize>>,
    /// Claude: message id -> index in `usage` (one API message is written as several lines)
    usage_ids: std::collections::HashMap<String, usize>,
    /// Codex: the last cumulative count [input, cached, cache_write, output] and the model in use
    codex_total: Option<[i64; 4]>,
    codex_model: String,
}

/// Which files are transcripts, per tool.
pub fn is_transcript(tool: Tool, path: &Path) -> bool {
    let ext = path.extension().and_then(|e| e.to_str()) == Some("jsonl");
    match tool {
        Tool::Claude | Tool::Codex => ext,
        Tool::Cursor => {
            ext && path
                .components()
                .any(|c| c.as_os_str() == "agent-transcripts")
        }
    }
}

pub fn parse(tool: Tool, path: &Path, mtime: &str) -> anyhow::Result<Session> {
    let f = std::fs::File::open(path)?;
    let mut s = Session {
        id: path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("?")
            .to_string(),
        ..Default::default()
    };
    if tool == Tool::Cursor {
        // .../<project>/agent-transcripts/<id>/<id>.jsonl
        let comps: Vec<_> = path
            .components()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        if let Some(i) = comps.iter().position(|c| c == "agent-transcripts") {
            s.project = if i >= 1 {
                comps[i - 1].clone()
            } else {
                String::new()
            };
            if s.project == "cursor" {
                s.project = String::new();
            }
        }
    }
    for line in BufReader::new(f).lines() {
        let Ok(line) = line else { continue };
        let Ok(v) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        match tool {
            Tool::Claude => claude_line(&v, &mut s),
            Tool::Codex => codex_line(&v, &mut s),
            Tool::Cursor => cursor_line(&v, &mut s),
        }
    }
    if tool == Tool::Cursor {
        s.started.get_or_insert_with(|| mtime.to_string());
        s.ended = Some(mtime.to_string());
    }
    // subagents and forks: files under subagents/, agent-*.jsonl, or a first message that is boilerplate
    let stem = path.file_stem().and_then(|x| x.to_str()).unwrap_or("");
    if stem.starts_with("agent-")
        || path.components().any(|c| c.as_os_str() == "subagents")
        || s.msgs
            .iter()
            .find(|m| m.role == "user" && m.kind == "text")
            .is_some_and(|m| is_helper_text(&m.text))
    {
        s.helper = true;
    }
    if s.title.is_empty() {
        s.title = s.auto_title.clone().unwrap_or_else(|| {
            s.msgs
                .iter()
                .find(|m| m.role == "user" && m.kind == "text")
                .map(|m| cap_words(&first_line(&m.text), TITLE_MAX))
                .unwrap_or_default()
        });
    }
    Ok(s)
}

/// First user message of a chat an agent started for itself.
fn is_helper_text(t: &str) -> bool {
    let t = t.trim_start();
    [
        "<fork-boilerplate>",
        "<fork-context",
        "<subagent",
        "<teammate-message",
    ]
    .iter()
    .any(|p| t.starts_with(p))
}

fn num(v: &Value, k: &str) -> i64 {
    v.get(k).and_then(Value::as_i64).unwrap_or(0)
}

/// Claude: one usage per API message id (the last line written for it has the final counts).
fn claude_usage(v: &Value, s: &mut Session, ts: Option<&str>) {
    let Some(m) = v.get("message") else { return };
    let Some(u) = m.get("usage") else { return };
    let model = m.get("model").and_then(Value::as_str).unwrap_or("");
    if model == "<synthetic>" {
        return;
    }
    let id = m
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| v.get("requestId").and_then(Value::as_str))
        .map(String::from)
        .unwrap_or_else(|| format!("line{}", s.usage.len()));
    let mut rec = Usage {
        ts: ts.unwrap_or("").to_string(),
        model: model.to_string(),
        input: num(u, "input_tokens"),
        output: num(u, "output_tokens"),
        cache_write: num(u, "cache_creation_input_tokens"),
        cache_read: num(u, "cache_read_input_tokens"),
    };
    match s.usage_ids.get(&id) {
        Some(&i) => {
            rec.ts = std::mem::take(&mut s.usage[i].ts); // keep the time of the first line
            s.usage[i] = rec;
        }
        None => {
            s.usage_ids.insert(id, s.usage.len());
            s.usage.push(rec);
        }
    }
}

/// Codex: token_count events carry running totals; store the growth. Rate limits: keep the latest.
fn codex_tokens(p: &Value, s: &mut Session, ts: Option<&str>) {
    let ts = ts.unwrap_or("").to_string();
    if let Some(t) = p.get("info").and_then(|i| i.get("total_token_usage")) {
        let now = [
            num(t, "input_tokens"),
            num(t, "cached_input_tokens"),
            num(t, "cache_write_input_tokens"),
            num(t, "output_tokens"),
        ];
        let prev = s.codex_total.unwrap_or([0; 4]);
        let d: Vec<i64> = now.iter().zip(prev).map(|(n, p)| (n - p).max(0)).collect();
        if now.iter().sum::<i64>() > prev.iter().sum::<i64>() {
            s.usage.push(Usage {
                ts: ts.clone(),
                model: s.codex_model.clone(),
                // Codex counts cached input inside input_tokens
                input: (d[0] - d[1] - d[2]).max(0),
                cache_read: d[1],
                cache_write: d[2],
                output: d[3],
            });
            s.codex_total = Some(now);
        }
    }
    if let Some(rl) = p.get("rate_limits").filter(|r| r.is_object()) {
        let plan = rl
            .get("plan_type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        for name in ["primary", "secondary"] {
            let Some(w) = rl.get(name).filter(|w| w.is_object()) else {
                continue;
            };
            let lim = Limit {
                ts: ts.clone(),
                name: name.into(),
                used_percent: w.get("used_percent").and_then(Value::as_f64).unwrap_or(0.0),
                window_minutes: num(w, "window_minutes"),
                resets_at: w
                    .get("resets_at")
                    .and_then(Value::as_i64)
                    .unwrap_or_else(|| {
                        // older Codex: seconds from now
                        let secs = num(w, "resets_in_seconds");
                        chrono::DateTime::parse_from_rfc3339(&ts)
                            .map(|d| d.timestamp() + secs)
                            .unwrap_or(0)
                    }),
                plan: plan.clone(),
            };
            s.limits.retain(|l| l.name != name);
            s.limits.push(lim);
        }
    }
}

fn push(s: &mut Session, role: &str, kind: &str, ts: Option<&str>, text: String) {
    let text = text.trim().to_string();
    if text.is_empty() {
        return;
    }
    if let Some(t) = ts {
        if s.started.is_none() {
            s.started = Some(t.to_string());
        }
        s.ended = Some(t.to_string());
    }
    s.msgs.push(Msg {
        role: role.into(),
        kind: kind.into(),
        ts: ts.map(String::from),
        text,
    });
}

fn first_line(t: &str) -> String {
    let l = t
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    l.chars().take(120).collect()
}

const TITLE_MAX: usize = 70;

static PASTE_TAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"</?\\?pasted_content[^>]*>").unwrap());
/// A shell prompt pasted at the end of the question: "...: ~/px @host" or "... dir @host | x".
static TRAILING_PROMPT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?::\s*|\s+)\S+\s+@[\w-]+(?:\s.*)?$").unwrap());
static HOME_PATH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"/(?:home|Users)/[^/\s]+/").unwrap());

/// Cut to at most `max` chars on a word boundary, with … when cut.
fn cap_words(t: &str, max: usize) -> String {
    if t.chars().count() <= max {
        return t.to_string();
    }
    let cut: String = t.chars().take(max).collect();
    let cut = match cut.rfind(' ') {
        Some(i) if i > max / 2 => &cut[..i],
        _ => &cut,
    };
    format!("{}…", cut.trim_end_matches([' ', ',', ';', ':', '-']))
}

/// Is this line terminal noise (a pasted prompt, a box drawing, a status bar) rather than words?
fn noise_line(l: &str) -> bool {
    let first = l.chars().next().unwrap_or(' ');
    if "│┌└┐┘├╭╰●▌❯$#>".contains(first) {
        return true;
    }
    // "~ @host", "~/px @host" shell prompts
    let w: Vec<&str> = l.split_whitespace().collect();
    w.len() >= 2 && w[1].starts_with('@') && (w.len() == 2 || w[0].starts_with(['~', '/']))
}

/// Drop greetings and filler from the start: "hi claude, i have a question could u please ..." -> "...".
fn strip_filler(mut t: &str) -> &str {
    const FILLER: [&str; 16] = [
        "hi claude",
        "hey claude",
        "hello claude",
        "hi there",
        "hi",
        "hey",
        "hello",
        "claude",
        "i have a question about this",
        "i have a question",
        "could u please",
        "could you please",
        "can you please",
        "can u please",
        "please",
        "so",
    ];
    loop {
        let before = t;
        t = t.trim_start_matches([' ', ',', '.', '!', '?', ':', ';', '-']);
        for f in FILLER {
            if t.get(..f.len()).is_some_and(|h| h.eq_ignore_ascii_case(f)) {
                let rest = &t[f.len()..];
                // whole word only
                if rest.is_empty() || !rest.starts_with(|c: char| c.is_alphanumeric()) {
                    t = rest;
                    break;
                }
            }
        }
        if t == before {
            return t;
        }
    }
}

/// A short title from what the user typed: skips pastes, prompts and greetings, max ~70 chars.
pub fn short_title(raw: &str) -> Option<String> {
    let mut in_paste = false;
    let mut paste_first: Option<&str> = None;
    for l in raw.lines().map(str::trim) {
        if l.contains("pasted_content") {
            in_paste = !(l.starts_with("</") || l.contains("</pasted_content"));
            continue;
        }
        if l.is_empty() || noise_line(l) {
            continue;
        }
        if in_paste {
            paste_first.get_or_insert(l);
            continue;
        }
        let t = strip_filler(l);
        if t.chars().filter(|c| c.is_alphanumeric()).count() < 3 {
            continue;
        }
        return Some(tidy(t));
    }
    paste_first
        .map(|l| tidy(strip_filler(l)))
        .filter(|t| !t.is_empty())
}

fn tidy(t: &str) -> String {
    let t = match TRAILING_PROMPT.find(t) {
        Some(m) if m.start() >= 10 => &t[..m.start()],
        _ => t,
    };
    let t = HOME_PATH.replace_all(t, "~/");
    let t = t.trim().trim_end_matches([':', ',']);
    let mut c = t.chars();
    let t = match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect::<String>(),
        None => String::new(),
    };
    cap_words(&t, TITLE_MAX)
}

fn note_title(s: &mut Session, role: &str, raw: &str) {
    if role == "user" && s.auto_title.is_none() {
        s.auto_title = short_title(&strip_tags(raw));
    }
}

/// Content blocks shared by Claude and Cursor: string or [{type: text|tool_use|tool_result|thinking}].
fn blocks(s: &mut Session, role: &str, content: &Value, ts: Option<&str>) {
    match content {
        Value::String(t) => {
            note_title(s, role, t);
            push(s, role, "text", ts, clean_user(role, t))
        }
        Value::Array(items) => {
            for b in items {
                match b.get("type").and_then(Value::as_str) {
                    Some("text") => {
                        let t = b.get("text").and_then(Value::as_str).unwrap_or("");
                        note_title(s, role, t);
                        push(s, role, "text", ts, clean_user(role, t));
                    }
                    Some("thinking") => {
                        let t = b.get("thinking").and_then(Value::as_str).unwrap_or("");
                        push(s, role, "thinking", ts, t.to_string());
                    }
                    Some("tool_use") => {
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let input = b.get("input").map(compact).unwrap_or_default();
                        if name == "Bash"
                            && let Some(cmd) = b
                                .get("input")
                                .and_then(|i| i.get("command"))
                                .and_then(Value::as_str)
                        {
                            let id = b.get("id").and_then(Value::as_str).unwrap_or("");
                            add_cmd(s, id, ts, cmd);
                        }
                        push(s, role, "tool_call", ts, format!("{name} {input}"));
                    }
                    Some("tool_result") => {
                        let t = match b.get("content") {
                            Some(Value::String(t)) => t.clone(),
                            Some(Value::Array(a)) => a
                                .iter()
                                .filter_map(|x| x.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join("\n"),
                            _ => String::new(),
                        };
                        if let Some(id) = b.get("tool_use_id").and_then(Value::as_str) {
                            let err = b.get("is_error").and_then(Value::as_bool) == Some(true)
                                || t.starts_with("Exit code ")
                                || t.starts_with("<tool_use_error>");
                            set_ok(s, id, &[!err]);
                        }
                        push(s, "tool", "tool_result", ts, t);
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn compact(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            // the most useful field first (command, file path, pattern), else the whole object
            for k in [
                "command",
                "file_path",
                "path",
                "pattern",
                "query",
                "url",
                "description",
            ] {
                if let Some(Value::String(x)) = m.get(k) {
                    return x.clone();
                }
            }
            v.to_string()
        }
        _ => v.to_string(),
    }
}

/// Strip wrapper tags that tools put around what the user typed.
fn clean_user(role: &str, t: &str) -> String {
    if role != "user" {
        return t.to_string();
    }
    let t = strip_tags(t);
    PASTE_TAG.replace_all(&t, "").into_owned()
}

/// Remove the wrapper blocks tools add around user input (keeps pasted content).
fn strip_tags(t: &str) -> String {
    let mut t = t.to_string();
    for tag in [
        "timestamp",
        "system-reminder",
        "environment_context",
        "user_info",
        "attached_files",
    ] {
        while let (Some(a), Some(b)) = (t.find(&format!("<{tag}")), t.find(&format!("</{tag}>"))) {
            if b < a {
                break;
            }
            t.replace_range(a..b + tag.len() + 3, "");
        }
    }
    t.replace("<user_query>", "").replace("</user_query>", "")
}

fn claude_line(v: &Value, s: &mut Session) {
    let ts = v.get("timestamp").and_then(Value::as_str);
    if s.project.is_empty()
        && let Some(c) = v.get("cwd").and_then(Value::as_str)
    {
        s.project = c.to_string();
    }
    if let Some(id) = v.get("sessionId").and_then(Value::as_str) {
        s.id = id.to_string();
    }
    if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        s.helper = true;
    }
    if v.get("type").and_then(Value::as_str) == Some("assistant") {
        claude_usage(v, s, ts);
    }
    match v.get("type").and_then(Value::as_str) {
        Some("summary") | Some("ai-title") => {
            if let Some(t) = v
                .get("summary")
                .or_else(|| v.get("title"))
                .and_then(Value::as_str)
            {
                s.title = first_line(t);
            }
        }
        Some(role @ ("user" | "assistant")) => {
            if v.get("isMeta").and_then(Value::as_bool) == Some(true) {
                return;
            }
            if let Some(c) = v.get("message").and_then(|m| m.get("content")) {
                // a slash command or local command output arrives as user text in tags; keep it short
                if let Value::String(t) = c
                    && (t.starts_with("<command-") || t.starts_with("<local-command"))
                {
                    return;
                }
                blocks(s, role, c, ts);
            }
        }
        _ => {}
    }
}

fn codex_line(v: &Value, s: &mut Session) {
    let ts = v.get("timestamp").and_then(Value::as_str);
    let p = v.get("payload").unwrap_or(&Value::Null);
    match v.get("type").and_then(Value::as_str) {
        Some("session_meta") => {
            if let Some(id) = p.get("id").and_then(Value::as_str) {
                s.id = id.to_string();
            }
            if let Some(c) = p.get("cwd").and_then(Value::as_str) {
                s.project = c.to_string();
            }
        }
        Some("turn_context") => {
            if let Some(m) = p.get("model").and_then(Value::as_str) {
                s.codex_model = m.to_string();
            }
        }
        Some("event_msg") if p.get("type").and_then(Value::as_str) == Some("token_count") => {
            codex_tokens(p, s, ts)
        }
        Some("response_item") => match p.get("type").and_then(Value::as_str) {
            Some("message") => {
                let role = p.get("role").and_then(Value::as_str).unwrap_or("");
                if role != "user" && role != "assistant" {
                    return;
                }
                let text = p
                    .get("content")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.get("text").and_then(Value::as_str))
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default();
                if role == "user"
                    && text.trim_start().starts_with('<')
                    && !text.contains("pasted_content")
                {
                    return; // environment / instructions blocks, not typed by the user
                }
                note_title(s, role, &text);
                push(s, role, "text", ts, clean_user(role, &text));
            }
            Some("function_call") => {
                let name = p.get("name").and_then(Value::as_str).unwrap_or("tool");
                let raw = p.get("arguments").and_then(Value::as_str).unwrap_or("");
                let parsed = serde_json::from_str::<Value>(raw).ok();
                if matches!(
                    name,
                    "shell" | "exec_command" | "local_shell" | "container.exec"
                ) && let Some(cmd) = parsed.as_ref().and_then(codex_cmd)
                {
                    let id = p.get("call_id").and_then(Value::as_str).unwrap_or("");
                    add_cmd(s, id, ts, &cmd);
                }
                let args = parsed.as_ref().map(compact).unwrap_or(raw.to_string());
                push(s, "assistant", "tool_call", ts, format!("{name} {args}"));
            }
            Some("custom_tool_call") => {
                // newer Codex: a small script calling tools.exec_command({cmd:"..."})
                let name = p.get("name").and_then(Value::as_str).unwrap_or("tool");
                let input = p.get("input").and_then(Value::as_str).unwrap_or("");
                let cmds = js_exec_cmds(input);
                let id = p.get("call_id").and_then(Value::as_str).unwrap_or("");
                for c in &cmds {
                    add_cmd(s, id, ts, c);
                }
                let shown = if cmds.is_empty() {
                    input.to_string()
                } else {
                    cmds.join("\n")
                };
                push(s, "assistant", "tool_call", ts, format!("{name} {shown}"));
            }
            Some("function_call_output") | Some("custom_tool_call_output") => {
                let out = match p.get("output") {
                    Some(Value::String(t)) => t.clone(),
                    Some(o) => o.to_string(),
                    None => String::new(),
                };
                if let Some(id) = p.get("call_id").and_then(Value::as_str) {
                    set_ok(
                        s,
                        id,
                        &exit_codes(&out).iter().map(|c| *c == 0).collect::<Vec<_>>(),
                    );
                }
                push(s, "tool", "tool_result", ts, out);
            }
            Some("reasoning") => {
                if let Some(a) = p.get("summary").and_then(Value::as_array) {
                    let t: Vec<_> = a
                        .iter()
                        .filter_map(|x| x.get("text").and_then(Value::as_str))
                        .collect();
                    push(s, "assistant", "thinking", ts, t.join("\n"));
                }
            }
            _ => {}
        },
        _ => {}
    }
}

fn add_cmd(s: &mut Session, id: &str, ts: Option<&str>, cmd: &str) {
    let cmd = cmd.trim();
    if cmd.is_empty() {
        return;
    }
    s.cmd_ids
        .entry(id.to_string())
        .or_default()
        .push(s.commands.len());
    s.commands.push(ShellCmd {
        ts: ts.unwrap_or("").to_string(),
        cmd: cmd.to_string(),
        ok: None,
    });
}

/// Results for the commands of call `id`: one per command in order, or one for all of them.
fn set_ok(s: &mut Session, id: &str, oks: &[bool]) {
    if id.is_empty() || oks.is_empty() {
        return;
    }
    let Some(ix) = s.cmd_ids.get(id) else { return };
    for (n, &i) in ix.iter().enumerate() {
        let ok = if oks.len() == ix.len() {
            oks[n]
        } else {
            oks.iter().all(|o| *o)
        };
        s.commands[i].ok = Some(ok);
    }
}

/// Codex shell arguments: {"command": ["bash","-lc","ls"]} or {"command": "ls"} or {"cmd": "ls"}.
fn codex_cmd(a: &Value) -> Option<String> {
    match a.get("command").or_else(|| a.get("cmd"))? {
        Value::String(c) => Some(c.clone()),
        Value::Array(parts) => {
            let p: Vec<&str> = parts.iter().filter_map(Value::as_str).collect();
            // ["bash", "-lc", "the command"] -> the command
            match p.as_slice() {
                [sh, flag, c]
                    if sh.ends_with("sh") && flag.starts_with('-') && flag.contains('c') =>
                {
                    Some(c.to_string())
                }
                _ => Some(p.join(" ")),
            }
        }
        _ => None,
    }
}

static JS_CMD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"exec_command\(\s*\{\s*"?cmd"?\s*:\s*"((?:[^"\\]|\\.)*)""#).unwrap()
});
static EXIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?:\\?"exit_code\\?"\s*:\s*|Exit code:?\s*|exited with code\s*|"exit_code":\s*)(-?\d+)"#,
    )
    .unwrap()
});

/// The commands in a Codex exec script (JS string literals, unescaped).
fn js_exec_cmds(input: &str) -> Vec<String> {
    JS_CMD
        .captures_iter(input)
        .filter_map(|c| serde_json::from_str::<String>(&format!("\"{}\"", &c[1])).ok())
        .collect()
}

/// Exit codes mentioned in a tool output, in order.
fn exit_codes(out: &str) -> Vec<i64> {
    EXIT.captures_iter(out)
        .filter_map(|c| c[1].parse().ok())
        .collect()
}

fn cursor_line(v: &Value, s: &mut Session) {
    let role = v.get("role").and_then(Value::as_str).unwrap_or("");
    if role != "user" && role != "assistant" {
        return;
    }
    if let Some(c) = v.get("message").and_then(|m| m.get("content")) {
        blocks(s, role, c, None);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_commands_and_outcomes() {
        let mut s = Session::default();
        for l in [
            r#"{"type":"assistant","timestamp":"2026-01-01T10:00:00Z","message":{"content":[{"type":"tool_use","id":"t1","name":"Bash","input":{"command":"ls -la"}},{"type":"tool_use","id":"t2","name":"Bash","input":{"command":"false"}},{"type":"tool_use","id":"t3","name":"Read","input":{"file_path":"/x"}}]}}"#,
            r#"{"type":"user","timestamp":"2026-01-01T10:00:01Z","message":{"content":[{"type":"tool_result","tool_use_id":"t1","content":"ok","is_error":false},{"type":"tool_result","tool_use_id":"t2","content":"Exit code 1","is_error":true}]}}"#,
        ] {
            claude_line(&serde_json::from_str(l).unwrap(), &mut s);
        }
        assert_eq!(
            s.commands
                .iter()
                .map(|c| (c.cmd.as_str(), c.ok))
                .collect::<Vec<_>>(),
            [("ls -la", Some(true)), ("false", Some(false))]
        );
        let mut s = Session::default();
        for l in [
            r#"{"type":"response_item","timestamp":"t","payload":{"type":"function_call","name":"shell","call_id":"c1","arguments":"{\"command\":[\"bash\",\"-lc\",\"git status\"]}"}}"#,
            r#"{"type":"response_item","timestamp":"t","payload":{"type":"function_call_output","call_id":"c1","output":"{\"output\":\"x\",\"metadata\":{\"exit_code\":0}}"}}"#,
            r#"{"type":"response_item","timestamp":"t","payload":{"type":"custom_tool_call","name":"exec","call_id":"c2","input":"text(await tools.exec_command({cmd:\"rg -n \\\"x y\\\" .\",max_output_tokens:5})); text(await tools.exec_command({cmd:\"make\"}))"}}"#,
            r#"{"type":"response_item","timestamp":"t","payload":{"type":"custom_tool_call_output","call_id":"c2","output":"[{'text': '{\"exit_code\":0}'}, {'text': '{\"exit_code\":2}'}]"}}"#,
        ] {
            codex_line(&serde_json::from_str(l).unwrap(), &mut s);
        }
        let got: Vec<_> = s.commands.iter().map(|c| (c.cmd.as_str(), c.ok)).collect();
        assert_eq!(
            got,
            [
                ("git status", Some(true)),
                ("rg -n \"x y\" .", Some(true)),
                ("make", Some(false))
            ]
        );
    }

    #[test]
    fn claude_basic() {
        let mut s = Session::default();
        let l1: Value = serde_json::from_str(
            r#"{"type":"user","cwd":"/home/a/p","sessionId":"abc","timestamp":"2026-01-01T10:00:00Z","message":{"role":"user","content":"hello there"}}"#,
        )
        .unwrap();
        let l2: Value = serde_json::from_str(
            r#"{"type":"assistant","timestamp":"2026-01-01T10:00:05Z","message":{"content":[{"type":"text","text":"hi"},{"type":"tool_use","name":"Bash","input":{"command":"ls -la"}}]}}"#,
        )
        .unwrap();
        claude_line(&l1, &mut s);
        claude_line(&l2, &mut s);
        assert_eq!(s.id, "abc");
        assert_eq!(s.project, "/home/a/p");
        assert_eq!(s.msgs.len(), 3);
        assert_eq!(s.msgs[2].text, "Bash ls -la");
        assert_eq!(s.ended.as_deref(), Some("2026-01-01T10:00:05Z"));
    }

    #[test]
    fn cursor_strips_tags() {
        let mut s = Session::default();
        let l: Value = serde_json::from_str(
            r#"{"role":"user","message":{"content":[{"type":"text","text":"<timestamp>Mon</timestamp>\n<user_query>\nmake it nicer\n</user_query>"}]}}"#,
        )
        .unwrap();
        cursor_line(&l, &mut s);
        assert_eq!(s.msgs[0].text, "make it nicer");
        assert_eq!(s.auto_title.as_deref(), Some("Make it nicer"));
    }

    #[test]
    fn titles_skip_noise() {
        assert_eq!(
            short_title(
                "hi claude, i have a question could u please look at /home/alice/work/notes"
            )
            .as_deref(),
            Some("Look at ~/work/notes")
        );
        // a paste first, then the question
        let t = "<\\pasted_content id=\"2148\">\n~ @box\n● ls\n</pasted_content id=\"2148\">\nwhy is the disk full?";
        assert_eq!(short_title(t).as_deref(), Some("Why is the disk full?"));
        // only a paste: fall back to its first real line
        assert_eq!(short_title("<pasted_content id=\"1\">\n~ @box\nerror: no space left\n</pasted_content id=\"1\">").as_deref(), Some("Error: no space left"));
        assert_eq!(short_title("│~/px @host"), None);
        assert_eq!(
            short_title("~ @host 󰔟 3s\nwhy so slow?").as_deref(),
            Some("Why so slow?")
        );
        assert_eq!(
            short_title("do I have postgres installed on this arch: ~ @host").as_deref(),
            Some("Do I have postgres installed on this arch")
        );
        assert_eq!(
            short_title("is the monitor off: monitor @host  |  me  |  0").as_deref(),
            Some("Is the monitor off")
        );
        assert_eq!(
            short_title("email me at a@b.com please").as_deref(),
            Some("Email me at a@b.com please")
        );
        let long = "how could we make sure that when the tailnet is down the backups still run every night without any manual steps";
        let st = short_title(long).unwrap();
        assert!(st.chars().count() <= 71 && st.ends_with('…'), "{st}");
        // a word starting with a filler word is kept
        assert_eq!(
            short_title("history of the repo").as_deref(),
            Some("History of the repo")
        );
        // multi-byte text right where a filler word would end
        assert_eq!(
            short_title("hi—ok what is this").as_deref(),
            Some("—ok what is this")
        );
        assert_eq!(
            short_title("cześć, co to jest?").as_deref(),
            Some("Cześć, co to jest?")
        );
    }

    #[test]
    fn paste_tags_removed_from_text() {
        assert_eq!(
            clean_user(
                "user",
                "<pasted_content id=\"a\">\nout\n</pasted_content id=\"a\">\nok?"
            ),
            "\nout\n\nok?"
        );
    }

    #[test]
    fn claude_usage_dedupes_streamed_lines_and_marks_sidechains() {
        let mut s = Session::default();
        let a = |out: i64, ts: &str| -> Value {
            serde_json::from_str(&format!(
                r#"{{"type":"assistant","timestamp":"{ts}","message":{{"id":"msg_1","model":"m","content":[],"usage":{{"input_tokens":3,"output_tokens":{out},"cache_creation_input_tokens":10,"cache_read_input_tokens":100}}}}}}"#
            ))
            .unwrap()
        };
        claude_line(&a(1, "2026-01-01T10:00:00Z"), &mut s);
        claude_line(&a(50, "2026-01-01T10:00:09Z"), &mut s);
        assert_eq!(s.usage.len(), 1);
        assert_eq!((s.usage[0].output, s.usage[0].total()), (50, 163));
        assert_eq!(s.usage[0].ts, "2026-01-01T10:00:00Z");
        assert!(!s.helper);
        let side: Value =
            serde_json::from_str(r#"{"type":"user","isSidechain":true,"message":{"content":"x"}}"#)
                .unwrap();
        claude_line(&side, &mut s);
        assert!(s.helper);
    }

    #[test]
    fn codex_token_growth_and_limits() {
        let mut s = Session::default();
        let ev = |inp: i64, cached: i64, out: i64, pct: f64| -> Value {
            serde_json::from_str(&format!(
                r#"{{"type":"event_msg","timestamp":"2026-01-01T10:00:00Z","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{inp},"cached_input_tokens":{cached},"output_tokens":{out}}}}},"rate_limits":{{"plan_type":"plus","primary":{{"used_percent":{pct},"window_minutes":300,"resets_at":1800000000}},"secondary":null}}}}}}"#
            ))
            .unwrap()
        };
        codex_line(&ev(100, 40, 10, 1.0), &mut s);
        codex_line(&ev(100, 40, 10, 2.0), &mut s); // repeated count: no new usage
        codex_line(&ev(250, 140, 30, 3.5), &mut s);
        let u: Vec<(i64, i64, i64)> = s
            .usage
            .iter()
            .map(|u| (u.input, u.cache_read, u.output))
            .collect();
        assert_eq!(u, vec![(60, 40, 10), (50, 100, 20)]);
        assert_eq!(s.limits.len(), 1);
        assert_eq!(
            (
                s.limits[0].used_percent,
                s.limits[0].window_minutes,
                s.limits[0].plan.as_str()
            ),
            (3.5, 300, "plus")
        );
    }

    #[test]
    fn helper_files_are_marked() {
        let dir = std::env::temp_dir().join(format!("sb-helper-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("subagents")).unwrap();
        let line =
            r#"{"type":"user","message":{"content":"<fork-boilerplate>\nYou are a worker"}}"#;
        let f1 = dir.join("plain.jsonl");
        std::fs::write(&f1, line).unwrap();
        assert!(parse(Tool::Claude, &f1, "").unwrap().helper);
        let f2 = dir.join("subagents").join("x.jsonl");
        std::fs::write(&f2, r#"{"type":"user","message":{"content":"hello"}}"#).unwrap();
        assert!(parse(Tool::Claude, &f2, "").unwrap().helper);
        let f3 = dir.join("normal.jsonl");
        std::fs::write(&f3, r#"{"type":"user","message":{"content":"hello"}}"#).unwrap();
        assert!(!parse(Tool::Claude, &f3, "").unwrap().helper);
        std::fs::remove_dir_all(dir).ok();
    }
}
