//! Resume a chat in the tool that wrote it, on the machine where it lives.
use crate::db::SessionRow;
use std::path::Path;

/// What to run: locally (through the login shell) or over SSH.
#[derive(Debug, PartialEq, Eq)]
pub struct Plan {
    pub argv: Vec<String>,
}

impl Plan {
    /// The command as you could paste it into a shell.
    pub fn display(&self) -> String {
        self.argv
            .iter()
            .map(|a| if is_plain(a) { a.clone() } else { sq(a) })
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn run(&self) -> anyhow::Result<std::process::ExitStatus> {
        Ok(std::process::Command::new(&self.argv[0])
            .args(&self.argv[1..])
            .status()?)
    }
}

fn is_plain(a: &str) -> bool {
    !a.is_empty()
        && a.chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_./@:=+,".contains(c))
}

/// POSIX single-quote.
pub fn sq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Quote only when the shell would otherwise change the word.
fn q(s: &str) -> String {
    if is_plain(s) { s.to_string() } else { sq(s) }
}

/// A directory for `cd`: "~" and "~/x" keep working (the ~ stays unquoted).
pub fn cd_arg(dir: &str) -> String {
    match dir {
        "" | "~" => "~".into(),
        d if d.starts_with("~/") => format!("~/{}", q(&d[2..])),
        d => q(d),
    }
}

/// A setting from ~/.config/scrollback/config (`key = value` or `key: value` lines, # comments).
pub fn config(key: &str) -> Option<String> {
    let p = crate::xdg::config().join("config");
    config_in(&std::fs::read_to_string(p).ok()?, key)
}

/// Set `key = value` in ~/.config/scrollback/config (replaces the key's line, keeps the rest).
pub fn set_config(key: &str, value: &str) -> std::io::Result<()> {
    let dir = crate::xdg::config();
    std::fs::create_dir_all(&dir)?;
    let p = dir.join("config");
    let old = std::fs::read_to_string(&p).unwrap_or_default();
    std::fs::write(&p, set_config_in(&old, key, value))
}

pub fn set_config_in(text: &str, key: &str, value: &str) -> String {
    let is_key = |l: &str| {
        let l = l.trim();
        !l.starts_with('#')
            && l.split_once('=')
                .or_else(|| l.split_once(':'))
                .is_some_and(|(k, _)| k.trim() == key)
    };
    let mut out: Vec<String> = Vec::new();
    let mut done = false;
    for l in text.lines() {
        if is_key(l) {
            if !done {
                out.push(format!("{key} = {value}"));
                done = true;
            }
        } else {
            out.push(l.to_string());
        }
    }
    if !done {
        out.push(format!("{key} = {value}"));
    }
    out.join("\n") + "\n"
}

pub fn config_in(text: &str, key: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once('=').or_else(|| l.split_once(':')))
        .find(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// This machine's name as chat-sync calls it: SCROLLBACK_MACHINE, else `machine = …` in
/// ~/.config/scrollback/config, else the hostname.
pub fn this_machine() -> String {
    if let Ok(m) = std::env::var("SCROLLBACK_MACHINE") {
        return m;
    }
    if let Some(m) = config("machine") {
        return m;
    }
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let o = std::process::Command::new("uname")
                .arg("-n")
                .output()
                .ok()?;
            Some(
                String::from_utf8_lossy(&o.stdout)
                    .trim()
                    .split('.')
                    .next()?
                    .to_string(),
            )
        })
        .unwrap_or_default()
}

/// How to reach a machine, with key authentication only (never a password prompt):
/// a line in ~/.config/scrollback/hosts wins; else, when the tailnet (headscale) knows the machine,
/// `tailscale ssh <this user>@<its tailnet name> -t`; else `ssh -o BatchMode=yes [-t] <machine>`.
/// That file has one line per machine: `name: command words` (the remote command is appended), e.g.
/// `laptop: tailscale ssh me@laptop -t`. Lines starting with # are comments. A plain `ssh` command
/// there gets `-o BatchMode=yes` added. `tty: false` drops `-t` (for background checks).
pub fn ssh_for(machine: &str, hosts: &str, tty: bool) -> Vec<String> {
    let mut argv: Vec<String> = hosts
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#'))
        .filter_map(|l| l.split_once(':'))
        .find(|(name, cmd)| name.trim() == machine && !cmd.trim().is_empty())
        .map(|(_, cmd)| cmd.split_whitespace().map(String::from).collect())
        .or_else(|| {
            let host = tailnet_name(machine)?;
            Some(vec![
                "tailscale".into(),
                "ssh".into(),
                format!("{}@{host}", this_user()?),
                "-t".into(),
            ])
        })
        .unwrap_or_else(|| vec!["ssh".into(), "-t".into(), machine.into()]);
    if !tty {
        argv.retain(|a| a != "-t" && a != "-tt");
    }
    if argv[0] == "ssh" && !argv.iter().any(|a| a.contains("BatchMode")) {
        argv.splice(
            1..1,
            [
                "-o".to_string(),
                "BatchMode=yes".into(),
                "-o".into(),
                "ConnectTimeout=5".into(),
            ],
        );
    }
    argv
}

/// The tailnet's machines (from `tailscale status --json`, i.e. what headscale knows):
/// (host name, tailnet name, OS), read once per run.
pub fn tailnet() -> &'static [(String, String, String)] {
    static T: std::sync::OnceLock<Vec<(String, String, String)>> = std::sync::OnceLock::new();
    T.get_or_init(|| {
        let mut out = Vec::new();
        let Ok(o) = std::process::Command::new("tailscale")
            .args(["status", "--json"])
            .stderr(std::process::Stdio::null())
            .output()
        else {
            return out;
        };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&o.stdout) else {
            return out;
        };
        let node = |p: &serde_json::Value| {
            let s = |k: &str| p.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string();
            let dns = s("DNSName").split('.').next().unwrap_or("").to_lowercase();
            (s("HostName").to_lowercase(), dns, s("OS"))
        };
        if let Some(me) = v.get("Self") {
            out.push(node(me));
        }
        if let Some(peers) = v.get("Peer").and_then(|p| p.as_object()) {
            out.extend(peers.values().map(node));
        }
        out.retain(|(_, dns, _)| !dns.is_empty());
        out
    })
}

/// A machine's tailnet name, when the tailnet knows it (by tailnet name or host name).
pub fn tailnet_name(machine: &str) -> Option<String> {
    let m = machine.to_lowercase();
    let t = tailnet();
    t.iter()
        .find(|(_, dns, _)| *dns == m)
        .or_else(|| t.iter().find(|(h, _, _)| *h == m))
        .map(|(_, dns, _)| dns.clone())
}

/// The login name sb runs as (the same name is used on the other machines).
pub fn this_user() -> Option<String> {
    std::env::var("USER")
        .ok()
        .or_else(|| std::env::var("LOGNAME").ok())
        .filter(|u| !u.is_empty())
}

pub fn hosts_file() -> String {
    std::fs::read_to_string(crate::xdg::config().join("hosts")).unwrap_or_default()
}

/// Cursor stores the project as the path with / turned into - and dots dropped
/// ("home-al-config-my-app" for /home/al/.config/my-app).
/// Rebuild the real path on this machine by checking which dirs exist.
pub fn cursor_dir_local(project: &str) -> Option<String> {
    let parts: Vec<&str> = project.split('-').collect();
    // greedy: join as few parts with '-' as needed so that each prefix exists (also as a dot dir)
    let mut path = std::path::PathBuf::from("/");
    let mut i = 0;
    while i < parts.len() {
        let next = (i + 1..=parts.len()).find_map(|j| {
            let name = parts[i..j].join("-");
            [name.clone(), format!(".{name}")]
                .into_iter()
                .map(|n| path.join(n))
                .find(|p| p.is_dir())
                .map(|p| (j, p))
        })?;
        (i, path) = next;
    }
    Some(path.to_string_lossy().into_owned())
}

/// The folder for a Cursor chat: the one found by the folder check, else decoded here, else a guess.
pub fn cursor_dir(project: &str, local: bool, resolved: Option<&str>) -> String {
    if project.is_empty() {
        return "~".into();
    }
    if let Some(r) = resolved.filter(|r| !r.is_empty()) {
        return r.to_string();
    }
    if local {
        return cursor_dir_local(project).unwrap_or_else(|| "~".into());
    }
    format!("/{}", project.replace('-', "/"))
}

/// Why this chat can't be resumed, if we know it can't.
pub fn blocked(r: &SessionRow) -> Option<String> {
    (r.tool == "claude" && r.folder_missing()).then(|| {
        format!(
            "can't resume: its folder {} no longer exists on {} (Claude Code finds chats by folder). \
             Press m (or sb move N --to MACHINE --dir FOLDER) to continue it in another folder.",
            r.project, r.machine
        )
    })
}

/// The command that resumes this chat.
pub fn plan(r: &SessionRow, here: &str, hosts: &str) -> Plan {
    let local = r.machine == here;
    let id = q(&r.uid);
    let (dir, cmd) = match r.tool.as_str() {
        "codex" => (r.project.clone(), format!("exec codex resume {id}")),
        "cursor" => {
            let d = cursor_dir(&r.project, local, r.resolved.as_deref());
            let ws = cd_arg(&d);
            let c = format!(
                "if command -v cursor-agent >/dev/null; then exec cursor-agent --workspace {ws} --resume={id}; \
                 else exec agent --workspace {ws} --resume={id}; fi"
            );
            (d, c)
        }
        _ => (r.project.clone(), format!("exec claude --resume {id}")),
    };
    // ~/.local/bin is where claude/cursor-agent live and it's not always on a non-login PATH
    let script = format!(
        "export PATH=\"$HOME/.local/bin:$PATH\"; cd {} 2>/dev/null; {cmd}",
        cd_arg(&dir)
    );
    if local {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let shell = if Path::new(&shell).is_file() {
            shell
        } else {
            "/bin/sh".into()
        };
        return Plan {
            argv: vec![shell, "-lc".into(), script],
        };
    }
    let mut argv = ssh_for(&r.machine, hosts, true);
    argv.push(format!("exec $SHELL -lc {}", sq(&script)));
    Plan { argv }
}

#[cfg(test)]
mod tests {
    #[test]
    fn set_config_replaces_or_adds() {
        let t = "# c\nmachine = desk\nhints = on\n";
        assert_eq!(
            super::set_config_in(t, "hints", "off"),
            "# c\nmachine = desk\nhints = off\n"
        );
        assert_eq!(
            super::set_config_in("machine = desk", "hints", "on"),
            "machine = desk\nhints = on\n"
        );
        assert_eq!(
            super::config_in(&super::set_config_in("", "hints", "on"), "hints").as_deref(),
            Some("on")
        );
    }

    use super::*;

    fn row(tool: &str, machine: &str, project: &str) -> SessionRow {
        SessionRow {
            uid: "abc-123".into(),
            tool: tool.into(),
            machine: machine.into(),
            project: project.into(),
            ..Default::default()
        }
    }

    #[test]
    fn claude_local() {
        let p = plan(&row("claude", "box", "/home/al/my dir"), "box", "");
        assert_eq!(p.argv[1], "-lc");
        assert_eq!(
            p.argv[2],
            "export PATH=\"$HOME/.local/bin:$PATH\"; cd '/home/al/my dir' 2>/dev/null; exec claude --resume abc-123"
        );
        // odd ids are quoted
        let mut r = row("claude", "box", "/p");
        r.uid = "a b;rm".into();
        assert!(plan(&r, "box", "").argv[2].ends_with("--resume 'a b;rm'"));
    }

    #[test]
    fn codex_remote() {
        let p = plan(&row("codex", "desk", "/srv/x"), "box", "laptop: other");
        assert_eq!(
            &p.argv[..7],
            [
                "ssh",
                "-o",
                "BatchMode=yes",
                "-o",
                "ConnectTimeout=5",
                "-t",
                "desk"
            ]
        );
        assert!(p.argv[7].starts_with("exec $SHELL -lc '"), "{}", p.argv[7]);
        assert!(
            p.argv[7].contains("exec codex resume abc-123"),
            "{}",
            p.argv[7]
        );
        // background checks: no tty; tailscale ssh is left as it is (already key-only)
        assert!(!ssh_for("desk", "", false).contains(&"-t".to_string()));
        assert_eq!(
            ssh_for("mac", "mac: tailscale ssh al@mac -t", false),
            ["tailscale", "ssh", "al@mac"]
        );
    }

    #[test]
    fn cursor_on_the_mac() {
        let hosts = "# my machines\nmac: tailscale ssh al@mac -t\n";
        let p = plan(&row("cursor", "mac", "Users-al-Downloads"), "box", hosts);
        assert_eq!(&p.argv[..4], ["tailscale", "ssh", "al@mac", "-t"]);
        assert!(
            p.argv[4].contains("--workspace /Users/al/Downloads"),
            "{}",
            p.argv[4]
        );
        assert!(
            p.argv[4].contains("cursor-agent") && p.argv[4].contains("--resume="),
            "{}",
            p.argv[4]
        );
    }

    #[test]
    fn missing_claude_folder_blocks_resume() {
        let mut r = row("claude", "box", "/gone");
        assert!(blocked(&r).is_none()); // unknown: try anyway
        r.folder_ok = Some(false);
        assert!(blocked(&r).unwrap().contains("/gone"));
        r.tool = "codex".into(); // codex finds chats by id
        assert!(blocked(&r).is_none());
    }

    #[test]
    fn empty_project_goes_home() {
        let p = plan(&row("claude", "box", ""), "box", "");
        assert!(p.argv[2].contains("cd ~ 2>/dev/null"));
    }

    #[test]
    fn cursor_dir_decodes_existing_paths() {
        let base = std::env::temp_dir().join(format!("sb-cd-{}", std::process::id()));
        std::fs::create_dir_all(base.join("my-app/src")).unwrap();
        std::fs::create_dir_all(base.join(".config/tmux")).unwrap();
        let pre = base
            .to_string_lossy()
            .trim_start_matches('/')
            .replace('/', "-");
        let enc = format!("{pre}-my-app-src");
        assert_eq!(
            cursor_dir(&enc, true, None),
            base.join("my-app/src").to_string_lossy()
        );
        // dots are dropped in Cursor's names
        assert_eq!(
            cursor_dir(&format!("{pre}-config-tmux"), true, None),
            base.join(".config/tmux").to_string_lossy()
        );
        assert_eq!(cursor_dir("no-such-dir-anywhere", true, None), "~");
        // the folder check's answer wins (e.g. a dir with a dash on another machine)
        assert_eq!(
            cursor_dir("home-al-my-app", false, Some("/home/al/my-app")),
            "/home/al/my-app"
        );
        assert_eq!(cursor_dir("home-al-x", false, None), "/home/al/x");
        std::fs::remove_dir_all(base).ok();
    }
}
