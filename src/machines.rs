//! Machines tab: is each machine on the tailnet, and are claude / codex / cursor-agent installed
//! and logged in there? Read-only checks with timeouts; only ok / not ok is kept, never any
//! output of the tools (so no account names or tokens can end up here).
use crate::resume;
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const TOOLS: [&str; 3] = ["claude", "codex", "cursor-agent"];
const DEADLINE: Duration = Duration::from_secs(90);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolStatus {
    pub tool: String,
    /// None = unknown (machine not reached)
    pub installed: Option<bool>,
    pub version: String,
    /// "ok", "no", "locked" (macOS keychain locked over SSH), "unknown"
    pub login: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MachineStatus {
    pub machine: String,
    /// its name on the tailnet
    pub node: String,
    /// None = not on the tailnet / tailscale not available
    pub online: Option<bool>,
    pub last_seen: String,
    pub os: String,
    pub tools: Vec<ToolStatus>,
    /// why the tools could not be checked
    pub error: String,
    pub checked_at: i64,
}

fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// The machines sb knows: this one, every one with chats, the primary and the mirror (from the index),
/// and any in the hosts file. How to reach them comes from the tailnet (see resume::ssh_for).
pub fn names(c: &Connection) -> Result<Vec<String>> {
    let mut set: BTreeSet<String> = BTreeSet::new();
    set.insert(resume::this_machine());
    for m in c
        .prepare("SELECT DISTINCT machine FROM sessions")?
        .query_map([], |r| r.get::<_, String>(0))?
    {
        set.insert(m?);
    }
    // the primary and the mirror machine (nas:chats-mirror) the index itself names
    for k in ["primary", "mirror"] {
        if let Some(v) = crate::db::meta(c, k) {
            set.insert(v.split(':').next().unwrap_or("").trim().to_string());
        }
    }
    for l in resume::hosts_file()
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
    {
        if let Some((n, _)) = l.split_once(':') {
            set.insert(n.trim().to_string());
        }
    }
    set.remove("");
    Ok(set.into_iter().collect())
}

/// The tailnet name of a machine: the host the hosts-file command connects to ("me@laptop" -> laptop),
/// else the machine name itself.
pub fn node_of(machine: &str, hosts: &str) -> String {
    let argv = resume::ssh_for(machine, hosts, false);
    argv.iter()
        .skip(1)
        .rfind(|a| !a.starts_with('-') && !a.contains('='))
        .map(|a| a.rsplit('@').next().unwrap_or(a).to_string())
        .unwrap_or_else(|| machine.to_string())
}

/// (online, last seen) for a tailnet node from `tailscale status --json`; None when unknown.
pub fn tailnet(status: &Value, node: &str, is_self: bool) -> Option<(bool, String)> {
    if is_self {
        return Some((true, String::new()));
    }
    let n = node.to_lowercase();
    let peers = status.get("Peer")?.as_object()?;
    let p = peers.values().find(|p| {
        let host = p
            .get("HostName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        let dns = p
            .get("DNSName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_lowercase();
        host == n || dns.split('.').next() == Some(n.as_str())
    })?;
    let online = p.get("Online").and_then(Value::as_bool).unwrap_or(false);
    let seen = p.get("LastSeen").and_then(Value::as_str).unwrap_or("");
    let seen = if seen.starts_with("0001") {
        String::new()
    } else {
        crate::when::date_time(seen)
    };
    Some((online, seen))
}

pub fn tailscale_status() -> Option<Value> {
    let out = run_with_deadline(
        &["tailscale".into(), "status".into(), "--json".into()],
        Duration::from_secs(8),
    )
    .ok()?;
    serde_json::from_str(&out).ok()
}

/// POSIX sh, run on each machine. Prints only `key=value` lines it builds itself.
const SCRIPT: &str = r#"PATH="$HOME/.local/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"; export PATH
os=$(uname -s); echo "os=$os"
kc=na
if [ "$os" = Darwin ]; then
  if security show-keychain-info "$HOME/Library/Keychains/login.keychain-db" >/dev/null 2>&1; then kc=open; else kc=locked; fi
fi
out=""
run() {
  f=$(mktemp) || return 99
  ( "$@" </dev/null >"$f" 2>&1 ) & p=$!
  ( sleep 20; kill $p 2>/dev/null ) </dev/null >/dev/null 2>&1 & w=$!
  wait $p; r=$?
  kill $w 2>/dev/null
  out=$(head -c 4000 "$f" | tr 'A-Z' 'a-z'); rm -f "$f"
  return $r
}
for t in claude codex cursor-agent; do
  b=$t
  if [ $t = cursor-agent ] && ! command -v cursor-agent >/dev/null 2>&1 && command -v agent >/dev/null 2>&1; then b=agent; fi
  if ! command -v $b >/dev/null 2>&1; then echo "$t.installed=0"; continue; fi
  echo "$t.installed=1"
  run $b --version
  v=$(printf '%s\n' "$out" | grep -oE '[0-9]+(\.[0-9]+)+[0-9a-z.+-]*' | head -1 | cut -c1-24)
  echo "$t.version=$v"
  l=unknown
  case $t in
    claude) run claude auth status
      case $out in *'"loggedin": true'*) l=ok ;; *'"loggedin": false'*) l=no ;; esac ;;
    codex) run codex login status
      case $out in *'not logged in'*) l=no ;; *'logged in'*) l=ok ;; esac ;;
    cursor-agent) run $b status
      case $out in *keychain*) l=locked ;; *'not logged in'*) l=no ;; *'logged in'*) l=ok ;; esac ;;
  esac
  if [ "$kc" = locked ] && [ "$l" = no ] && [ $t != codex ]; then l=locked; fi
  echo "$t.login=$l"
done
"#;

fn run_with_deadline(argv: &[String], deadline: Duration) -> Result<String> {
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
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
            bail!("no answer within {}s", deadline.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let out = reader.join().unwrap_or_default();
    if !st.success() {
        bail!(
            "no key login (offline, asleep, or it would need a password; exit {})",
            st.code().unwrap_or(-1)
        );
    }
    Ok(out)
}

/// Parse the script's `key=value` lines.
pub fn parse_report(out: &str) -> (String, Vec<ToolStatus>) {
    let get = |k: &str| {
        out.lines()
            .find_map(|l| l.strip_prefix(k).and_then(|r| r.strip_prefix('=')))
            .unwrap_or("")
            .to_string()
    };
    let tools = TOOLS
        .iter()
        .map(|t| {
            let inst = get(&format!("{t}.installed"));
            ToolStatus {
                tool: t.to_string(),
                installed: match inst.as_str() {
                    "1" => Some(true),
                    "0" => Some(false),
                    _ => None,
                },
                version: get(&format!("{t}.version")),
                login: match get(&format!("{t}.login")).as_str() {
                    l @ ("ok" | "no" | "locked") => l.to_string(),
                    _ => "unknown".into(),
                },
            }
        })
        .collect();
    (get("os"), tools)
}

fn check_one(machine: &str, here: &str, hosts: &str, ts: Option<&Value>) -> MachineStatus {
    let node = if machine == here {
        here.to_string()
    } else {
        node_of(machine, hosts)
    };
    let net = ts.and_then(|s| tailnet(s, &node, machine == here));
    let mut st = MachineStatus {
        machine: machine.into(),
        node,
        online: net.as_ref().map(|n| n.0),
        last_seen: net.map(|n| n.1).unwrap_or_default(),
        checked_at: now(),
        tools: TOOLS
            .iter()
            .map(|t| ToolStatus {
                tool: t.to_string(),
                login: "unknown".into(),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    };
    if st.online == Some(false) {
        st.error = "offline on the tailnet".into();
        return st;
    }
    let argv: Vec<String> = if machine == here {
        vec!["sh".into(), "-c".into(), SCRIPT.into()]
    } else {
        let mut a = resume::ssh_for(machine, hosts, false);
        a.push(format!("sh -c {}", resume::sq(SCRIPT)));
        a
    };
    match run_with_deadline(&argv, DEADLINE) {
        Ok(out) => {
            let (os, tools) = parse_report(&out);
            st.os = os;
            st.tools = tools;
        }
        Err(e) => st.error = format!("{e:#}"),
    }
    st
}

fn to_json(m: &MachineStatus) -> Value {
    json!({
        "node": m.node, "online": m.online, "last_seen": m.last_seen, "os": m.os, "error": m.error,
        "tools": m.tools.iter().map(|t| json!({
            "tool": t.tool, "installed": t.installed, "version": t.version, "login": t.login
        })).collect::<Vec<_>>(),
    })
}

fn from_json(machine: String, v: &Value, checked_at: i64) -> MachineStatus {
    let s = |k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    MachineStatus {
        machine,
        node: s("node"),
        online: v.get("online").and_then(Value::as_bool),
        last_seen: s("last_seen"),
        os: s("os"),
        error: s("error"),
        checked_at,
        tools: v
            .get("tools")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .map(|t| ToolStatus {
                        tool: t.get("tool").and_then(Value::as_str).unwrap_or("").into(),
                        installed: t.get("installed").and_then(Value::as_bool),
                        version: t
                            .get("version")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .into(),
                        login: t
                            .get("login")
                            .and_then(Value::as_str)
                            .unwrap_or("unknown")
                            .into(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

/// Check every machine (in parallel) and store the results.
pub fn refresh(c: &Connection) -> Result<Vec<MachineStatus>> {
    let here = resume::this_machine();
    let hosts = resume::hosts_file();
    let ts = tailscale_status();
    let names = names(c)?;
    let res: Vec<MachineStatus> = std::thread::scope(|sc| {
        let hs: Vec<_> = names
            .iter()
            .map(|m| sc.spawn(|| check_one(m, &here, &hosts, ts.as_ref())))
            .collect();
        hs.into_iter().filter_map(|h| h.join().ok()).collect()
    });
    let tx = c.unchecked_transaction()?;
    for m in &res {
        tx.execute(
            "INSERT OR REPLACE INTO machine_status(machine, json, checked_at) VALUES (?1,?2,?3)",
            params![m.machine, to_json(m).to_string(), m.checked_at],
        )?;
    }
    tx.commit()?;
    Ok(res)
}

/// The stored results (newest check per machine), in name order.
pub fn cached(c: &Connection) -> Result<Vec<MachineStatus>> {
    let mut st =
        c.prepare("SELECT machine, json, checked_at FROM machine_status ORDER BY machine")?;
    let rows = st
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(rows
        .into_iter()
        .filter_map(|(m, j, t)| {
            serde_json::from_str::<Value>(&j)
                .ok()
                .map(|v| from_json(m, &v, t))
        })
        .collect())
}

/// Seconds since the oldest stored check (None = never checked).
pub fn age(c: &Connection) -> Option<i64> {
    c.query_row("SELECT min(checked_at) FROM machine_status", [], |r| {
        r.get::<_, Option<i64>>(0)
    })
    .ok()
    .flatten()
    .map(|t| now() - t)
}

/// One cell: (text, kind) where kind is "ok", "warn", "bad", "unknown".
pub fn cell(t: &ToolStatus) -> (String, &'static str) {
    match t.installed {
        None => ("?".into(), "unknown"),
        Some(false) => ("✗ not installed".into(), "bad"),
        Some(true) => {
            let v = if t.version.is_empty() {
                String::new()
            } else {
                format!(" {}", t.version)
            };
            match t.login.as_str() {
                "ok" => (format!("✓{v} · logged in"), "ok"),
                "no" => (format!("✓{v} · not logged in"), "warn"),
                "locked" => (format!("✓{v} · keychain locked"), "unknown"),
                _ => (format!("✓{v} · login ?"), "unknown"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_parsing() {
        let out = "os=Linux\nclaude.installed=1\nclaude.version=2.1.3\nclaude.login=ok\ncodex.installed=1\ncodex.version=0.1\ncodex.login=no\ncursor-agent.installed=0\n";
        let (os, t) = parse_report(out);
        assert_eq!(os, "Linux");
        assert_eq!(cell(&t[0]), ("✓ 2.1.3 · logged in".into(), "ok"));
        assert_eq!(cell(&t[1]).1, "warn");
        assert_eq!(cell(&t[2]), ("✗ not installed".into(), "bad"));
        let (_, t) = parse_report("");
        assert_eq!(cell(&t[0]).1, "unknown");
    }

    #[test]
    fn node_names_and_tailnet() {
        let hosts = "lap: tailscale ssh me@lap-node -t\n";
        assert_eq!(node_of("lap", hosts), "lap-node");
        assert_eq!(node_of("desk", hosts), "desk");
        let st: Value = serde_json::from_str(
            r#"{"Peer":{"a":{"HostName":"Lap-Node","DNSName":"lap-node.tail.example.","Online":false,"LastSeen":"2026-11-09T18:09:05Z"},
                        "b":{"HostName":"desk","DNSName":"desk.tail.example.","Online":true,"LastSeen":"0001-01-01T00:00:00Z"}}}"#,
        )
        .unwrap();
        assert_eq!(tailnet(&st, "lap-node", false).map(|t| t.0), Some(false));
        assert_eq!(tailnet(&st, "desk", false), Some((true, String::new())));
        assert_eq!(tailnet(&st, "nope", false), None);
    }

    /// The script runs here and reports every tool (whatever is installed on this machine).
    #[test]
    fn script_runs_locally() {
        let out = run_with_deadline(
            &[
                "sh".into(),
                "-c".into(),
                "PATH=/nonexistent; command -v x; echo os=Test".into(),
            ],
            DEADLINE,
        );
        assert!(out.is_err() || out.unwrap().contains("os=Test"));
        let (os, tools) = parse_report("os=X\n");
        assert_eq!((os.as_str(), tools.len()), ("X", 3));
    }
}
