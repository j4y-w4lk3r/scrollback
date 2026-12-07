//! Secret alarm: high-confidence secrets (private keys, GitHub / Anthropic / OpenAI / OpenRouter /
//! Cursor / AWS keys, age identities) seen for the first time while indexing. Only the rule, the
//! first 4 characters, the length, a fingerprint and the chat are kept, never the value. The index
//! itself masks them anyway; the alarm is the hint to rotate the secret.
use anyhow::Result;
use rusqlite::Connection;

#[derive(Debug, Clone)]
pub struct Alarm {
    pub id: i64,
    pub rule: String,
    pub prefix: String,
    pub len: i64,
    pub tool: String,
    pub machine: String,
    pub title: String,
    pub at: i64,
}

impl Alarm {
    pub fn line(&self) -> String {
        format!(
            "#{:<4} {}  {:<15} {}… ({} chars)  in \"{}\" ({} on {})",
            self.id,
            local(self.at),
            self.rule,
            self.prefix,
            self.len,
            self.title,
            self.tool,
            self.machine
        )
    }
}

fn local(epoch: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(epoch, 0)
        .single()
        .map(|d| d.format("%d/%m/%Y %H:%M").to_string())
        .unwrap_or_default()
}

/// Alarms not acknowledged yet, newest first.
pub fn open(c: &Connection) -> Result<Vec<Alarm>> {
    let mut st = c.prepare("SELECT id, rule, prefix, len, tool, machine, coalesce(title,''), at FROM alarms WHERE ack=0 ORDER BY at DESC, id DESC")?;
    let v = st
        .query_map([], |r| {
            Ok(Alarm {
                id: r.get(0)?,
                rule: r.get(1)?,
                prefix: r.get(2)?,
                len: r.get(3)?,
                tool: r.get(4)?,
                machine: r.get(5)?,
                title: r.get(6)?,
                at: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(v)
}

pub fn count(c: &Connection) -> i64 {
    c.query_row("SELECT count(*) FROM alarms WHERE ack=0", [], |r| r.get(0))
        .unwrap_or(0)
}

/// Acknowledge one alarm (Some(id)) or all of them (None). Returns how many.
pub fn ack(c: &Connection, id: Option<i64>) -> Result<usize> {
    Ok(match id {
        Some(i) => c.execute("UPDATE alarms SET ack=1 WHERE id=?1 AND ack=0", [i])?,
        None => c.execute("UPDATE alarms SET ack=1 WHERE ack=0", [])?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// First index run takes stock silently; a secret that shows up later raises an alarm, once.
    #[test]
    fn alarms_raise_once_after_baseline() {
        let base = std::env::temp_dir().join(format!("sb-alarm-{}", std::process::id()));
        let root = base.join("chats/box/claude/p");
        std::fs::create_dir_all(&root).unwrap();
        let line = |id: &str, text: &str| {
            format!(
                r#"{{"type":"user","sessionId":"{id}","timestamp":"2026-11-15T10:00:00Z","message":{{"role":"user","content":"{text}"}}}}"#
            )
        };
        let old = format!("sk-ant-api03-{}", "a".repeat(90));
        std::fs::write(
            root.join("a.jsonl"),
            line("a", &format!("old key {old}")) + "\n",
        )
        .unwrap();
        let mut c = crate::db::open(&base.join("t.db")).unwrap();
        let st = crate::db::index(&mut c, &base.join("chats"), false).unwrap();
        assert_eq!((st.indexed, st.alarms), (1, 0)); // baseline
        assert_eq!(count(&c), 0);
        let new = format!("ghp_{}", "Zx9".repeat(12));
        std::fs::write(
            root.join("b.jsonl"),
            line("b", &format!("new token {new}, old again {old}")) + "\n",
        )
        .unwrap();
        let st = crate::db::index(&mut c, &base.join("chats"), false).unwrap();
        assert_eq!(st.alarms, 1);
        let a = open(&c).unwrap();
        assert_eq!(
            (a[0].rule.as_str(), a[0].prefix.as_str(), a[0].len),
            ("github-token", "ghp_", 40)
        );
        assert!(!a[0].line().contains("Zx9"));
        // the stored text is masked, and nothing in the alarms table holds the value
        let stored: String = c
            .query_row("SELECT group_concat(text) FROM messages", [], |r| r.get(0))
            .unwrap();
        assert!(!stored.contains(&new) && !stored.contains(&old));
        assert_eq!(ack(&c, None).unwrap(), 1);
        assert_eq!(count(&c), 0);
        std::fs::remove_dir_all(base).ok();
    }
}
