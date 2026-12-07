//! Timeline: per local day, how much happened and in which chats (by machine and project).
use anyhow::Result;
use rusqlite::Connection;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default)]
pub struct Day {
    /// yyyy-mm-dd (local)
    pub date: String,
    pub messages: i64,
    pub chats: i64,
    /// machine -> [(project name, messages)], busiest first
    pub places: Vec<(String, Vec<(String, i64)>)>,
}

impl Day {
    pub fn label(&self) -> String {
        chrono::NaiveDate::parse_from_str(&self.date, "%Y-%m-%d")
            .map(|d| d.format("%a %d/%m/%Y").to_string())
            .unwrap_or_else(|_| self.date.clone())
    }
    /// dd/mm/yyyy, for the `day:` search filter
    pub fn filter(&self) -> String {
        chrono::NaiveDate::parse_from_str(&self.date, "%Y-%m-%d")
            .map(|d| d.format("%d/%m/%Y").to_string())
            .unwrap_or_default()
    }
}

fn short(project: &str) -> String {
    let p = project
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("");
    if p.is_empty() {
        "~".into()
    } else {
        p.to_string()
    }
}

/// Newest day first. Helper chats (subagents/forks) are left out.
/// day -> (messages, chats, machine -> project -> messages)
type ByDay = BTreeMap<String, (i64, i64, BTreeMap<String, BTreeMap<String, i64>>)>;

pub fn days(c: &Connection) -> Result<Vec<Day>> {
    let mut st = c.prepare(
        "SELECT date(coalesce(nullif(m.ts,''), s.ended),'localtime') AS d, s.machine, s.project, s.id, count(*)
         FROM messages m JOIN sessions s ON s.id=m.session
         WHERE coalesce(s.helper,0)=0
         GROUP BY d, s.id",
    )?;
    let rows = st
        .query_map([], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                r.get::<_, i64>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut by: ByDay = BTreeMap::new();
    for (d, machine, project, n) in rows {
        if d.is_empty() {
            continue;
        }
        let e = by.entry(d).or_default();
        e.0 += n;
        e.1 += 1;
        *e.2.entry(machine)
            .or_default()
            .entry(short(&project))
            .or_default() += n;
    }
    Ok(by
        .into_iter()
        .rev()
        .map(|(date, (messages, chats, places))| {
            let mut places: Vec<(String, Vec<(String, i64)>)> = places
                .into_iter()
                .map(|(m, ps)| {
                    let mut ps: Vec<(String, i64)> = ps.into_iter().collect();
                    ps.sort_by_key(|p| std::cmp::Reverse(p.1));
                    (m, ps)
                })
                .collect();
            places.sort_by_key(|(_, ps)| -ps.iter().map(|p| p.1).sum::<i64>());
            Day {
                date,
                messages,
                chats,
                places,
            }
        })
        .collect())
}

/// A bar of up to `w` cells for `n` out of `max` (log scale, so quiet days still show).
pub fn bar(n: i64, max: i64, w: usize) -> String {
    if n <= 0 || max <= 0 {
        return String::new();
    }
    let f = ((n as f64).ln_1p() / (max as f64).ln_1p()).clamp(0.0, 1.0);
    let cells = ((f * w as f64).round() as usize).max(1);
    "█".repeat(cells)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    #[test]
    fn days_group_by_machine_and_project() {
        let dir = std::env::temp_dir().join(format!("sb-tl-{}", std::process::id()));
        let c = crate::db::open(&dir.join("t.db")).unwrap();
        for (machine, project, ts, n) in [
            ("box", "/home/a/backup", "2026-01-02T12:00:00Z", 3),
            ("box", "/home/a/web", "2026-01-02T12:00:00Z", 1),
            ("desk", "", "2026-01-05T12:00:00Z", 2),
        ] {
            c.execute(
                "INSERT INTO sessions(uid, tool, machine, project, title, started, ended, n_msgs, redacted) VALUES (?1,'claude',?2,?3,'t',?4,?4,?5,0)",
                params![format!("{machine}{project}"), machine, project, ts, n],
            )
            .unwrap();
            let sid = c.last_insert_rowid();
            for i in 0..n {
                c.execute("INSERT INTO messages(session, ord, role, kind, ts, text) VALUES (?1,?2,'user','text',?3,'x')", params![sid, i, ts]).unwrap();
            }
        }
        let d = days(&c).unwrap();
        assert_eq!(d.len(), 2);
        assert_eq!((d[0].messages, d[0].chats), (2, 1));
        assert_eq!(
            d[1].places,
            vec![(
                "box".to_string(),
                vec![("backup".to_string(), 3), ("web".to_string(), 1)]
            )]
        );
        assert!(d[1].filter().ends_with("/01/2026"));
        assert_eq!(bar(0, 10, 10), "");
        assert_eq!(bar(10, 10, 10).chars().count(), 10);
        assert!(bar(1, 1000, 10).chars().count() >= 1);
        std::fs::remove_dir_all(dir).ok();
    }
}
