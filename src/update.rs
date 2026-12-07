//! `sb update`: build sb from its source on this machine, then put that version on every machine
//! sb knows. Machines like this one (same `uname -sm`) get a copy of the binary; others (the Mac)
//! get the source as a git bundle and build it themselves. The old binary of each machine is kept
//! first under <backup_dir>/<machine>/<dd-mm-yyyy>/scrollback-<old version>, and a new binary only
//! replaces the old one after it ran there (`--version`).
use crate::{carry, machines, resume};
use anyhow::{Context, Result, bail};
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

/// Install the binary on stdin, but only if it runs there.
const INSTALL_SH: &str = r#"set -e
mkdir -p "$HOME/.local/bin"; N="$HOME/.local/bin/.scrollback.new"
cat > "$N"; chmod 755 "$N"
v=$("$N" --version 2>/dev/null) || { rm -f "$N"; echo "the new binary does not run there" >&2; exit 7; }
mv -f "$N" "$HOME/.local/bin/scrollback"; echo "$v"
"#;

/// Build from the git bundle on stdin (BRANCH is filled in), then install like INSTALL_SH.
const BUILD_SH: &str = r#"set -e
PATH="$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH"
B=$(mktemp); trap 'rm -f "$B"' EXIT; cat > "$B"
S="$HOME/src/scrollback"
# the copy there only builds: it becomes exactly the commit that was sent
if [ -d "$S/.git" ]; then git -C "$S" fetch -q "$B" BRANCH && git -C "$S" checkout -q -B BRANCH FETCH_HEAD && git -C "$S" reset -q --hard FETCH_HEAD
else mkdir -p "$HOME/src"; git clone -q -b BRANCH "$B" "$S"; fi
cd "$S"; cargo build --release -q
mkdir -p "$HOME/.local/bin"; N="$HOME/.local/bin/.scrollback.new"
cp target/release/scrollback "$N"; chmod 755 "$N"
v=$("$N" --version 2>/dev/null) || { rm -f "$N"; echo "the new binary does not run there" >&2; exit 7; }
mv -f "$N" "$HOME/.local/bin/scrollback"; echo "$v"
"#;

/// What a machine has now: `uname -sm`, version, binary size, commit of its source copy.
const PROBE_SH: &str = r#"uname -sm
"$HOME/.local/bin/scrollback" --version 2>/dev/null || echo none
wc -c < "$HOME/.local/bin/scrollback" 2>/dev/null | tr -d ' ' || echo 0
git -C "$HOME/src/scrollback" rev-parse HEAD 2>/dev/null || echo none
"#;

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
        None => PathBuf::from(p),
    }
}

fn git(src: &Path, args: &[&str]) -> Result<String> {
    let o = Command::new("git")
        .arg("-C")
        .arg(src)
        .args(args)
        .output()
        .context("git")?;
    if !o.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&o.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// A file name that isn't taken yet: path, path-2, path-3…
fn free_name(p: PathBuf) -> PathBuf {
    if !p.exists() {
        return p;
    }
    (2..)
        .map(|i| PathBuf::from(format!("{}-{i}", p.display())))
        .find(|q| !q.exists())
        .unwrap()
}

pub fn run(c: &Connection, dry: bool, only: &[String]) -> Result<()> {
    let src = expand(&resume::config("source").unwrap_or_else(|| "~/src/scrollback".into()));
    if !src.join("Cargo.toml").is_file() {
        bail!(
            "no sb source in {} here: run sb update where the source is (config: source = …)",
            src.display()
        );
    }
    if !git(&src, &["status", "--porcelain", "--untracked-files=no"])?.is_empty() {
        bail!(
            "{} has changes that aren't committed: commit them first (every machine gets the same commit)",
            src.display()
        );
    }
    println!("building sb in {}…", src.display());
    let o = Command::new("cargo")
        .args(["build", "--release", "-q"])
        .current_dir(&src)
        .output()
        .context("cargo")?;
    if !o.status.success() {
        let err = String::from_utf8_lossy(&o.stderr);
        let tail: Vec<&str> = err.lines().rev().take(20).collect();
        bail!(
            "the build failed:\n{}",
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    }
    let bin = src.join("target/release/scrollback");
    let new_v = String::from_utf8_lossy(&Command::new(&bin).arg("--version").output()?.stdout)
        .trim()
        .to_string();
    let bytes = std::fs::read(&bin)?;
    let commit = git(&src, &["rev-parse", "HEAD"])?;
    let branch = git(&src, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    let here_os = String::from_utf8_lossy(&Command::new("uname").arg("-sm").output()?.stdout)
        .trim()
        .to_string();
    let backups = expand(&resume::config("backup_dir").unwrap_or_else(|| {
        crate::xdg::data()
            .join("old-versions")
            .display()
            .to_string()
    }));
    let day = chrono::Local::now().format("%d-%m-%Y").to_string();
    println!("new: {new_v} (commit {})\n", &commit[..commit.len().min(7)]);

    let mut bundle: Option<Vec<u8>> = None;
    let (mut done, mut fine, mut bad) = (0, 0, 0);
    for m in machines::names(c)?
        .into_iter()
        .filter(|m| only.is_empty() || only.contains(m))
    {
        let probe = match carry::sh_on(&m, PROBE_SH, Vec::new(), Duration::from_secs(30)) {
            Ok(o) if o.code == 0 => String::from_utf8_lossy(&o.stdout).to_string(),
            Ok(o) => {
                println!("{m:<6} not checked: {}", o.stderr.trim());
                bad += 1;
                continue;
            }
            Err(e) => {
                println!("{m:<6} not reached ({e:#})");
                bad += 1;
                continue;
            }
        };
        let l: Vec<&str> = probe.lines().map(str::trim).collect();
        let (os, old_v, size, their_commit) = (
            l.first().copied().unwrap_or(""),
            l.get(1).copied().unwrap_or("none"),
            l.get(2).copied().unwrap_or("0"),
            l.get(3).copied().unwrap_or("none"),
        );
        let copy = os == here_os;
        let current = old_v == new_v
            && if copy {
                size == bytes.len().to_string()
            } else {
                their_commit == commit
            };
        if current {
            println!("{m:<6} up to date ({old_v})");
            fine += 1;
            continue;
        }
        let how = if copy { "copy" } else { "build there" };
        if dry {
            println!("{m:<6} {old_v} → {new_v} ({how})");
            continue;
        }
        // the old binary first
        let mut kept = String::from("nothing to keep");
        if old_v != "none" {
            let o = carry::sh_on(
                &m,
                r#"cat "$HOME/.local/bin/scrollback""#,
                Vec::new(),
                Duration::from_secs(300),
            )?;
            if o.code != 0 || o.stdout.len().to_string() != size {
                println!("{m:<6} skipped: could not keep a copy of its old binary first");
                bad += 1;
                continue;
            }
            let ver = old_v.rsplit(' ').next().unwrap_or("old");
            let dir = backups.join(&m).join(&day);
            std::fs::create_dir_all(&dir)?;
            let f = free_name(dir.join(format!("scrollback-{ver}")));
            std::fs::write(&f, &o.stdout)?;
            kept = format!("old one kept in {}", f.display());
        }
        let o = if copy {
            carry::sh_on(&m, INSTALL_SH, bytes.clone(), Duration::from_secs(300))
        } else {
            if bundle.is_none() {
                let tmp = crate::xdg::cache().join("sb-update.bundle");
                std::fs::create_dir_all(crate::xdg::cache())?;
                git(&src, &["bundle", "create", &tmp.to_string_lossy(), &branch])?;
                bundle = Some(std::fs::read(&tmp)?);
                let _ = std::fs::remove_file(&tmp);
            }
            let script = BUILD_SH.replace("BRANCH", &resume::sq(&branch));
            carry::sh_on(
                &m,
                &script,
                bundle.clone().unwrap_or_default(),
                Duration::from_secs(1200),
            )
        };
        match o {
            Ok(o)
                if o.code == 0
                    && String::from_utf8_lossy(&o.stdout)
                        .lines()
                        .last()
                        .map(str::trim)
                        == Some(new_v.as_str()) =>
            {
                println!("{m:<6} {old_v} → {new_v} ✓ ({how}; {kept})");
                done += 1;
            }
            Ok(o) => {
                let err = o
                    .stderr
                    .trim()
                    .lines()
                    .rev()
                    .take(6)
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .collect::<Vec<_>>()
                    .join("\n       ");
                println!("{m:<6} failed, still {old_v}: {err}");
                bad += 1;
            }
            Err(e) => {
                println!("{m:<6} failed, still {old_v}: {e:#}");
                bad += 1;
            }
        }
    }
    if dry {
        println!("\n(dry run: nothing changed)");
    } else {
        println!("\n{done} updated, {fine} already up to date, {bad} not done");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_name_counts_up() {
        let d = std::env::temp_dir().join(format!("sb-upd-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("scrollback-0.6.4");
        assert_eq!(free_name(p.clone()), p);
        std::fs::write(&p, "x").unwrap();
        assert_eq!(free_name(p.clone()), d.join("scrollback-0.6.4-2"));
        std::fs::remove_dir_all(&d).unwrap();
    }
}
