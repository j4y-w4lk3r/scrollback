//! Does each chat's folder still exist on the machine it came from?
//! Claude Code can only resume a chat from its folder, so a missing folder is worth showing.
//! This machine is checked directly; others with one SSH call each (key auth only, short
//! timeouts). Results are cached in `folder_status` and refreshed at most once a day.
//! An unreachable machine leaves its chats unmarked (unknown), never "missing".
use crate::resume;
use anyhow::{Result, bail};
use rusqlite::{Connection, params};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub const MAX_AGE: i64 = 24 * 3600;
const REMOTE_DEADLINE: Duration = Duration::from_secs(40);

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Project strings per machine (absolute paths, or Cursor's encoded names).
fn projects(c: &Connection) -> Result<BTreeMap<String, Vec<String>>> {
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut st = c.prepare("SELECT DISTINCT machine, project FROM sessions WHERE coalesce(project,'') != '' ORDER BY 1, 2")?;
    for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (m, p) = r?;
        out.entry(m).or_default().push(p);
    }
    Ok(out)
}

/// Machines whose folder check is missing or older than `max_age` seconds.
pub fn stale(c: &Connection, max_age: i64) -> Result<Vec<String>> {
    let cutoff = now() - max_age;
    let mut out = Vec::new();
    for (m, ps) in projects(c)? {
        let checked: i64 = c.query_row(
            "SELECT count(*) FROM folder_status WHERE machine=?1 AND checked_at >= ?2",
            params![m, cutoff],
            |r| r.get(0),
        )?;
        if (checked as usize) < ps.len() {
            out.push(m);
        }
    }
    Ok(out)
}

/// (project, present, resolved folder)
type Check = (String, bool, Option<String>);

fn check_local(ps: &[String]) -> Vec<Check> {
    ps.iter()
        .map(|p| {
            if p.starts_with('/') {
                (p.clone(), std::path::Path::new(p).is_dir(), Some(p.clone()))
            } else {
                let d = resume::cursor_dir_local(p);
                (p.clone(), d.is_some(), d)
            }
        })
        .collect()
}

/// POSIX sh run on the other machine: reads one project per line, prints `1|0 TAB resolved`.
/// Cursor names ("home-al-my-app", dots dropped) are decoded the same way as `resume::cursor_dir_local`.
const REMOTE_SH: &str = r#"dec() {
  rest=$1; p=""
  while [ -n "$rest" ]; do
    acc=""; r=$rest; found=""
    while :; do
      case $r in *-*) part=${r%%-*}; r=${r#*-} ;; *) part=$r; r="" ;; esac
      if [ -z "$acc" ]; then acc=$part; else acc="$acc-$part"; fi
      if [ -d "$p/$acc" ]; then p="$p/$acc"; rest=$r; found=1; break; fi
      if [ -d "$p/.$acc" ]; then p="$p/.$acc"; rest=$r; found=1; break; fi
      [ -z "$r" ] && break
    done
    [ -z "$found" ] && return 1
  done
  printf '%s' "$p"
}
while IFS= read -r l; do
  case $l in
    /*) if [ -d "$l" ]; then printf '1\t%s\n' "$l"; else printf '0\t%s\n' "$l"; fi ;;
    *) if d=$(dec "$l"); then printf '1\t%s\n' "$d"; else printf '0\t\n'; fi ;;
  esac
done
"#;

fn check_remote(machine: &str, ps: &[String], hosts: &str) -> Result<Vec<Check>> {
    let mut argv = resume::ssh_for(machine, hosts, false);
    // the script goes in as an argument; the projects come over stdin
    argv.push(format!("sh -c {}", resume::sq(REMOTE_SH)));
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let input: String = ps.iter().map(|p| format!("{p}\n")).collect();
    let mut stdin = child.stdin.take().expect("piped");
    std::thread::spawn(move || {
        let _ = stdin.write_all(input.as_bytes());
    });
    let mut stdout = child.stdout.take().expect("piped");
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let start = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait()? {
            break st;
        }
        if start.elapsed() > REMOTE_DEADLINE {
            let _ = child.kill();
            let _ = child.wait();
            bail!("{machine}: no answer within {}s", REMOTE_DEADLINE.as_secs());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let out = reader.join().unwrap_or_default();
    if !status.success() {
        bail!(
            "{machine}: no key login (offline, asleep, or it would need a password; exit {})",
            status.code().unwrap_or(-1)
        );
    }
    let lines: Vec<&str> = out.lines().collect();
    if lines.len() != ps.len() {
        bail!(
            "{machine}: got {} answers for {} folders",
            lines.len(),
            ps.len()
        );
    }
    Ok(ps
        .iter()
        .zip(lines)
        .map(|(p, l)| {
            let (ok, res) = l.split_once('\t').unwrap_or((l, ""));
            (
                p.clone(),
                ok == "1",
                Some(res.to_string()).filter(|r| !r.is_empty()),
            )
        })
        .collect())
}

fn store(c: &Connection, machine: &str, checks: &[Check]) -> Result<()> {
    let t = now();
    let tx = c.unchecked_transaction()?;
    tx.execute("DELETE FROM folder_status WHERE machine=?1", [machine])?;
    {
        let mut ins = tx.prepare(
            "INSERT OR REPLACE INTO folder_status(machine, path, present, resolved, checked_at) VALUES (?1,?2,?3,?4,?5)",
        )?;
        for (p, ok, res) in checks {
            ins.execute(params![machine, p, *ok as i64, res, t])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// One line per machine: "desk: 120 folders, 3 missing" or "laptop: not checked (…)".
pub fn refresh(c: &Connection, machines: Option<&[String]>) -> Result<Vec<String>> {
    let here = resume::this_machine();
    let hosts = resume::hosts_file();
    let mut report = Vec::new();
    for (m, ps) in projects(c)? {
        if machines.is_some_and(|ms| !ms.contains(&m)) {
            continue;
        }
        let res = if m == here {
            Ok(check_local(&ps))
        } else {
            check_remote(&m, &ps, &hosts)
        };
        match res {
            Ok(checks) => {
                store(c, &m, &checks)?;
                let missing = checks.iter().filter(|c| !c.1).count();
                report.push(format!("{m}: {} folders, {missing} missing", checks.len()));
            }
            Err(e) => report.push(format!("{m}: not checked ({e:#}); its chats stay unmarked")),
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shell decoder agrees with the Rust one.
    #[test]
    fn remote_script_decodes_like_rust() {
        let base = std::env::temp_dir().join(format!("sb-fold-{}", std::process::id()));
        std::fs::create_dir_all(base.join("my-app/src")).unwrap();
        std::fs::create_dir_all(base.join(".config/tmux")).unwrap();
        let dot = format!(
            "{}-config-tmux",
            base.to_string_lossy()
                .trim_start_matches('/')
                .replace('/', "-")
        );
        let enc = format!(
            "{}-my-app-src",
            base.to_string_lossy()
                .trim_start_matches('/')
                .replace('/', "-")
        );
        let abs = base.to_string_lossy().into_owned();
        let input = format!("{enc}\n{abs}\n/no/such/dir\nno-such-thing-here\n{dot}\n");
        let mut ch = Command::new("sh")
            .args(["-c", REMOTE_SH])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        ch.stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
        let out = String::from_utf8(ch.wait_with_output().unwrap().stdout).unwrap();
        let want = format!(
            "1\t{}\n1\t{abs}\n0\t/no/such/dir\n0\t\n1\t{}\n",
            base.join("my-app/src").display(),
            base.join(".config/tmux").display()
        );
        assert_eq!(out, want);
        assert_eq!(
            resume::cursor_dir_local(&enc).as_deref(),
            Some(base.join("my-app/src").to_str().unwrap())
        );
        std::fs::remove_dir_all(base).ok();
    }
}
