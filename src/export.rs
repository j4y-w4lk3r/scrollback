//! `sb export`: a chat as clean Markdown (masked text only, as stored in the index).
use crate::db::{self, MsgRow, SessionRow};
use crate::when;
use anyhow::Result;
use rusqlite::Connection;

pub fn markdown(c: &Connection, r: &SessionRow) -> Result<String> {
    Ok(render(r, &db::messages(c, r.id)?))
}

/// A fence that the text itself doesn't contain.
fn fence(text: &str) -> String {
    let mut f = "```".to_string();
    while text.contains(&f) {
        f.push('`');
    }
    f
}

fn one_line(s: &str, max: usize) -> String {
    let l = s.lines().next().unwrap_or("").trim();
    let cut: String = l.chars().take(max).collect();
    let cut = cut.replace('<', "&lt;").replace('>', "&gt;");
    if l.chars().count() > max {
        format!("{cut}…")
    } else {
        cut
    }
}

pub fn render(r: &SessionRow, msgs: &[MsgRow]) -> String {
    let mut out = format!("# {}\n\n", r.display_title());
    let first = msgs
        .iter()
        .map(|m| m.ts.as_str())
        .find(|t| !t.is_empty())
        .unwrap_or(&r.ended);
    out.push_str(&format!(
        "- **Date:** {}{}\n- **Machine:** {}\n- **Tool:** {}\n",
        when::date_time(first),
        if when::day(first) != when::day(&r.ended) && !r.ended.is_empty() {
            format!(" – {}", when::date_time(&r.ended))
        } else {
            String::new()
        },
        r.machine,
        r.tool
    ));
    if !r.project.is_empty() {
        out.push_str(&format!("- **Folder:** `{}`\n", r.project));
    }
    out.push_str(&format!(
        "- **Messages:** {}\n\n_Secrets are masked as `[redacted:…]`._\n\n---\n\n",
        msgs.len()
    ));
    let mut last_day = None;
    for m in msgs {
        if let Some(d) = when::day(&m.ts).filter(|d| Some(*d) != last_day) {
            if last_day.is_some() {
                out.push_str(&format!("---\n\n_{}_\n\n", when::day_label(d)));
            }
            last_day = Some(d);
        }
        let time = when::time(&m.ts);
        let at = if time.is_empty() {
            String::new()
        } else {
            format!(" · {time}")
        };
        match (m.role.as_str(), m.kind.as_str()) {
            (_, "tool_call") | (_, "tool_result") | (_, "thinking") => {
                let what = match m.kind.as_str() {
                    "tool_call" => "tool",
                    "tool_result" => "result",
                    _ => "thinking",
                };
                let f = fence(&m.text);
                out.push_str(&format!(
                    "<details><summary>{what}{at}: {}</summary>\n\n{f}\n{}\n{f}\n\n</details>\n\n",
                    one_line(&m.text, 100),
                    m.text.trim_end()
                ));
            }
            ("user", _) => out.push_str(&format!("### You{at}\n\n{}\n\n", m.text.trim_end())),
            _ => out.push_str(&format!("### Agent{at}\n\n{}\n\n", m.text.trim_end())),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_folds_tools() {
        let r = SessionRow {
            title: "Fix the backup".into(),
            machine: "box".into(),
            tool: "claude".into(),
            project: "/p".into(),
            ended: "2026-11-14T10:05:00Z".into(),
            ..Default::default()
        };
        let m = |role: &str, kind: &str, text: &str| MsgRow {
            role: role.into(),
            kind: kind.into(),
            ts: "2026-11-14T10:00:00Z".into(),
            text: text.into(),
        };
        let md = render(
            &r,
            &[
                m("user", "text", "why does it fail?"),
                m("assistant", "tool_call", "Bash ls ```x```"),
                m("assistant", "text", "fixed [redacted:github-token]"),
            ],
        );
        assert!(md.starts_with("# Fix the backup\n"));
        assert!(md.contains("14/11/2026"), "{md}");
        assert!(md.contains("### You · "));
        assert!(md.contains("<details><summary>tool · "));
        assert!(md.contains("````\nBash ls ```x```\n````"), "{md}");
        assert!(md.contains("[redacted:github-token]"));
    }
}
