//! The `?` help menu: a centered box listing every key by section, filterable by typing.
//! Same look and keys as ttcli's help menu (Catppuccin colors, rounded mauve border,
//! pink keys, blue section titles, mauve selection bar).
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType, Clear, Padding, Paragraph},
};
use unicode_width::UnicodeWidthStr;

const BASE: Color = Color::Rgb(0x1e, 0x1e, 0x2e);
const TEXT_SUB: Color = Color::Rgb(0xa6, 0xad, 0xc8);
const MUTED: Color = Color::Rgb(0x6c, 0x70, 0x86);
const PINK: Color = Color::Rgb(0xf5, 0xc2, 0xe7);
const MAUVE: Color = Color::Rgb(0xcb, 0xa6, 0xf7);
const BLUE: Color = Color::Rgb(0x89, 0xb4, 0xfa);
const YELLOW: Color = Color::Rgb(0xf9, 0xe2, 0xaf);
const TEAL: Color = Color::Rgb(0x94, 0xe2, 0xd5);
const ICON_HELP: &str = "\u{f0625}"; // nf-md-help-circle-outline

struct Row {
    key: &'static str,
    desc: &'static str,
    section: bool,
}

const fn k(key: &'static str, desc: &'static str) -> Row {
    Row {
        key,
        desc,
        section: false,
    }
}
const fn sec(title: &'static str) -> Row {
    Row {
        key: "",
        desc: title,
        section: true,
    }
}

const ROWS: &[Row] = &[
    sec("Global"),
    k("?", "toggle this help menu"),
    k("q", "quit sb, from any screen (Ctrl+Q also while typing)"),
    k("Esc", "back one step · quit from the chat list"),
    k("Ctrl+C / Ctrl+Q", "quit, even while typing"),
    k(
        ".",
        "show / hide the key hints in the bottom bar (remembered)",
    ),
    sec("Tabs"),
    k("Tab / Shift+Tab", "next / previous tab"),
    k("1 / 2 / 3", "Chats / Inbox / Stats"),
    k("← / → (h / l)", "in Stats: Usage / Timeline / Machines"),
    k(
        "",
        "red ⚠ badge at the top = secret alarms waiting in the Inbox (2)",
    ),
    sec("Help menu"),
    k("type", "filter keys by description text"),
    k("j / k", "move selection in filtered list"),
    k("g / G", "jump to first / last match"),
    k("Backspace", "delete last search character"),
    k("Ctrl+U", "clear search"),
    k("Esc / ?", "close help"),
    sec("Chat list"),
    k("j / k", "move selection"),
    k("PgUp / PgDn", "scroll one page"),
    k("Ctrl+U / Ctrl+D", "scroll half a page"),
    k("g / G", "first / last chat"),
    k(
        "Enter",
        "read the selected chat (jumps to the first search hit)",
    ),
    k(
        "r",
        "resume the chat in its tool, on the machine it came from (or where you continued it)",
    ),
    k(
        "",
        "r on a chat whose folder is gone / machine offline: y = continue it here in ~/sb-resumed/<project>",
    ),
    k(
        "m",
        "continue on… another machine or folder (copies the chat there, then resumes)",
    ),
    k(
        "n",
        "rename · an empty title goes back to the automatic one",
    ),
    k("h", "hide the chat · in the hidden list: unhide it"),
    k("H", "show / leave the hidden chats"),
    k(
        "S",
        "show / hide helper chats (subagents and forks an agent started itself)",
    ),
    k("T", "show / hide the tokens column"),
    k(
        "p",
        "pin / unpin the chat: pinned chats (★) stay at the top",
    ),
    k(
        "i",
        "info about the chat: full title, folder, times, counts, where it moved (any key closes)",
    ),
    k(
        "f",
        "show one machine only · press again for the next machine, then all",
    ),
    k(
        "F",
        "show one tool only (claude, codex, cursor) · press again for the next, then all",
    ),
    k(
        "v",
        "show / hide the preview pane (first and last messages, in windows 150+ columns wide)",
    ),
    k(
        "d",
        "jump to a day: type 01/12/2026, 01/12 or 1, then Enter",
    ),
    k(
        "o",
        "order: newest first → oldest first → most messages first",
    ),
    k(
        "l",
        "labels for the chat: type words like homelab boox, Enter (empty = none); shown as #homelab",
    ),
    k(
        "L",
        "show one label only · press again for the next label, then all",
    ),
    k(
        "R",
        "sync now: collect the chats from every machine (on the primary), then reload the list",
    ),
    k(
        "X",
        "scrub the chat: count its secrets on every machine, then mask them if you say y",
    ),
    k("/", "search chat text and titles as you type"),
    k("t", "search titles only"),
    k(
        "a",
        "ask a question about your chats (Claude answers from masked excerpts, cites chat numbers)",
    ),
    k(
        "e",
        "export the chat as Markdown into ~/sb-exports (never overwrites)",
    ),
    k("Esc", "clear the current search"),
    k(
        "",
        "1 = newest · green ● = most recent · green time = today · a line above each day",
    ),
    k(
        "",
        "titles: yours (bold) > Claude's (sb titles) > first line you typed",
    ),
    k(
        "",
        "red ✗ = the chat's folder is gone; press m to continue it in another folder",
    ),
    k(
        "",
        "red ! = a secret was seen in the chat (see Inbox); X masks it on every machine",
    ),
    k(
        "",
        "synced N min ago (top) = when the primary last collected the chats; the list reloads by itself (keeping your place) when new chats arrive",
    ),
    k(
        "",
        "⚠ … (top, yellow) = what sb doctor would warn about: chat-sync failed, no sync for hours, a machine with another sb version",
    ),
    k(
        "",
        "→ machine:folder = where you last continued the chat (m / sb move)",
    ),
    k(
        "",
        "moved A → B = the same chat was synced from two machines; the newest copy is shown",
    ),
    k(
        "",
        "on a copy (replica) of the index: rename and hide are sent to the primary",
    ),
    sec("Search"),
    k(
        "type",
        "words must all match, in the chat text or its title",
    ),
    k("word*", "prefix search"),
    k(
        "Ctrl+T",
        "scope: chat or title → title only → chat text only → commands",
    ),
    k("t:word", "title only (also t: alone, for the whole search)"),
    k("c:word", "chat text only"),
    k(
        "cmd:word",
        "commands from past chats (snippets) instead of chats",
    ),
    k("m:desk", "only chats from this machine"),
    k("day:15/11/2026", "only chats with a message that day"),
    k("tool:codex", "only this tool: claude, codex or cursor"),
    k("label:homelab", "only chats with this label"),
    k("Up / Down", "move selection while typing"),
    k("Ctrl+U", "clear search"),
    k("Enter / Esc", "back to the list (Enter keeps the results)"),
    sec("Rename"),
    k("type", "new title"),
    k("Ctrl+U", "clear"),
    k("Enter", "save"),
    k("Esc", "cancel"),
    sec("Reader"),
    k("j / k", "scroll one line"),
    k("Space / b", "page down / up"),
    k("PgUp / PgDn", "page up / down"),
    k("Ctrl+D / Ctrl+U", "half a page down / up"),
    k("g / G", "top / end"),
    k("t", "show / fold tool calls, results and thinking"),
    k("r", "resume this chat"),
    k("m", "continue on another machine or folder"),
    k("e", "export as Markdown"),
    k("Esc", "back to the list"),
    sec("Ask"),
    k(
        "type",
        "your question, Enter · Claude (sonnet) answers from the best matching masked messages",
    ),
    k("j / k", "scroll the answer"),
    k("a", "ask another one"),
    k("Esc", "back"),
    sec("Continue on…"),
    k("type", "machine name, Enter · then the folder, Enter"),
    k(
        "",
        "Claude: the chat is copied into that machine's ~/.claude/projects (never overwrites)",
    ),
    k(
        "",
        "Codex: copied into ~/.codex/sessions · Cursor chats can't be moved",
    ),
    k("Esc", "cancel"),
    sec("Stats › Usage"),
    k("j / k", "scroll"),
    k(
        "R",
        "read the numbers again (from the newest index copy; new chats also refresh it by itself)",
    ),
    k(
        "",
        "tokens per tool and machine: last 5h, today, 7 days, all time",
    ),
    k(
        "",
        "Claude: current 5-hour block; % of limit not in the chat files",
    ),
    k("", "Codex: its own limit readings (% used, reset time)"),
    k("", "Cursor: no token data in its chat files (n/a)"),
    k("Esc", "back to the chats"),
    sec("Stats › Timeline"),
    k("j / k", "move between days (newest first)"),
    k("Enter", "the chats of that day (search day:dd/mm/yyyy)"),
    k("R", "read again (from the newest index copy)"),
    k(
        "",
        "bar = messages that day; per machine the projects with the most messages",
    ),
    sec("Inbox"),
    k(
        "",
        "⚠ secret alarms: a real-looking secret seen for the first time; rotate it, then x",
    ),
    k(
        "",
        "○ ideas: follow-ups found in chats (later / TODO / next step), condensed by Claude",
    ),
    k("a", "add the idea to TickTick (ttcli)"),
    k("x", "dismiss the idea / acknowledge the alarm"),
    k("Enter", "open the chat it came from"),
    k("R", "look for new ideas in the last 7 days (Claude haiku)"),
    sec("Commands (search scope cmd:)"),
    k(
        "cmd:words",
        "commands containing all the words (or Ctrl+T to the commands scope)",
    ),
    k(
        "Enter / y",
        "copy the command (wl-copy, pbcopy or the terminal)",
    ),
    k("o", "open the chat it came from"),
    k("c", "edit the search"),
    k(
        "",
        "ok / failed = how it ended (exit code); ones that worked first, newest first",
    ),
    k("Esc", "clear the words · again: back to the chats"),
    sec("Stats › Machines"),
    k("R", "check every machine again (runs in the background)"),
    k("j / k", "scroll"),
    k(
        "",
        "per machine: tailnet online, and claude / codex / cursor-agent installed and logged in",
    ),
    k("Esc", "back to the chats"),
];

#[derive(Default)]
pub struct Help {
    filter: String,
    cursor: usize,
    /// typing goes into the search (after "/"); otherwise keys scroll and close
    typing: bool,
}

fn matches(r: &Row, toks: &[String]) -> bool {
    if r.section {
        let hay = r.desc.to_lowercase();
        return toks.iter().any(|t| hay.contains(t.as_str()));
    }
    let hay = format!("{} {}", r.key, r.desc).to_lowercase();
    toks.iter().all(|t| hay.contains(t.as_str()))
}

impl Help {
    fn filtered(&self) -> Vec<usize> {
        let toks: Vec<String> = self
            .filter
            .to_lowercase()
            .split_whitespace()
            .map(String::from)
            .collect();
        (0..ROWS.len())
            .filter(|&i| toks.is_empty() || matches(&ROWS[i], &toks))
            .collect()
    }

    fn nav(&self) -> Vec<usize> {
        self.filtered()
            .into_iter()
            .filter(|&i| !ROWS[i].section)
            .collect()
    }

    fn clamp(&mut self) {
        let n = self.nav().len();
        self.cursor = if n == 0 { 0 } else { self.cursor.min(n - 1) };
    }

    /// Handle a key; false = close the menu.
    /// "/" starts a search; while typing, every letter goes into the search, Enter keeps it and
    /// goes back to scrolling, Esc clears it. Otherwise j/k scroll and q, ? or Esc close.
    pub fn key(&mut self, k: KeyEvent) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        match k.code {
            KeyCode::Down => self.down(),
            KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Char('u') if ctrl => {
                self.filter.clear();
                self.cursor = 0;
            }
            _ if self.typing => match k.code {
                KeyCode::Enter => self.typing = false,
                KeyCode::Esc => {
                    self.typing = false;
                    self.filter.clear();
                    self.cursor = 0;
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.clamp();
                }
                KeyCode::Char(c) if !ctrl => {
                    self.filter.push(c);
                    if !self.nav().is_empty() {
                        self.cursor = 0;
                    }
                }
                _ => {}
            },
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.cursor = 0;
            }
            KeyCode::Esc | KeyCode::Char('?') | KeyCode::Char('q') => return false,
            KeyCode::Char('/') => self.typing = true,
            KeyCode::Char('j') => self.down(),
            KeyCode::Char('k') => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Char('g') => self.cursor = 0,
            KeyCode::Char('G') => self.cursor = self.nav().len().saturating_sub(1),
            _ => {}
        }
        true
    }

    /// True while letters go into the help search (q is a letter then, not "quit").
    pub fn typing(&self) -> bool {
        self.typing
    }

    fn down(&mut self) {
        let n = self.nav().len();
        if n > 0 {
            self.cursor = (self.cursor + 1).min(n - 1);
        }
    }

    pub fn draw(&self, f: &mut Frame) {
        let area = f.area();
        let mut box_w = area.width.saturating_sub(4).min(96);
        if box_w < 40 {
            box_w = area.width.saturating_sub(2);
        }
        let inner_w = box_w.saturating_sub(6).max(20) as usize; // border + padding 2 each side
        let key_col = 3
            + ROWS
                .iter()
                .filter(|r| !r.section)
                .map(|r| r.key.width())
                .max()
                .unwrap_or(0)
            + 2;

        let muted = Style::new().fg(MUTED);
        let mut lines = vec![
            Line::from(Span::styled(
                format!("{ICON_HELP}  Keybindings"),
                Style::new().fg(BLUE).bold(),
            )),
            Line::from(Span::styled(
                if self.typing {
                    "type to search · enter done · esc clear"
                } else {
                    "/ search · j/k scroll · esc or ? close"
                },
                muted,
            )),
        ];
        let q = self.filter.trim();
        if self.typing || !q.is_empty() {
            let cursor = if self.typing { "▏" } else { "" };
            lines.push(Line::from(Span::styled(
                format!("search: {}{cursor}", self.filter),
                Style::new().fg(TEAL).bold(),
            )));
        }
        lines.push(Line::default());

        let idx = self.filtered();
        if idx.is_empty() {
            lines.push(Line::from(Span::styled("(no matches)", muted)));
        } else {
            let nav = self.nav();
            let sel = nav
                .get(self.cursor.min(nav.len().saturating_sub(1)))
                .copied();
            let sel_pos = idx.iter().position(|&i| Some(i) == sel).unwrap_or(0);
            let reserve = if self.typing || !q.is_empty() { 11 } else { 10 };
            let max_rows = (area.height as usize)
                .saturating_sub(reserve)
                .max(6)
                .min(idx.len());
            let start = if sel_pos >= max_rows {
                sel_pos + 1 - max_rows
            } else {
                0
            };
            let tok = q
                .to_lowercase()
                .split_whitespace()
                .next()
                .unwrap_or("")
                .to_string();
            for &i in &idx[start..(start + max_rows).min(idx.len())] {
                lines.push(row_line(&ROWS[i], Some(i) == sel, inner_w, key_col, &tok));
            }
        }

        let h = (lines.len() as u16 + 4).min(area.height);
        let rect = Rect {
            x: area.x + area.width.saturating_sub(box_w) / 2,
            y: area.y + area.height.saturating_sub(h) / 2,
            width: box_w.min(area.width),
            height: h,
        };
        f.render_widget(Clear, area);
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Style::new().fg(MAUVE))
            .padding(Padding::new(2, 2, 1, 1));
        f.render_widget(Paragraph::new(lines).block(block), rect);
    }
}

fn trunc(s: &str, w: usize) -> String {
    if s.width() <= w {
        return s.to_string();
    }
    let mut out = String::new();
    for c in s.chars() {
        if out.width() + 2 > w {
            break;
        }
        out.push(c);
    }
    out + "…"
}

fn row_line(r: &Row, selected: bool, width: usize, key_col: usize, tok: &str) -> Line<'static> {
    if r.section {
        return Line::from(Span::styled(
            trunc(r.desc, width.saturating_sub(2)),
            Style::new().fg(BLUE).bold(),
        ));
    }
    let desc_w = width.saturating_sub(key_col).max(8);
    let desc = trunc(r.desc, desc_w);
    let key = trunc(r.key, key_col - 3);
    let pad = " ".repeat((key_col - 3).saturating_sub(key.width()));
    if selected {
        let text = format!("▸  {key}{pad}{desc}");
        let fill = " ".repeat(width.saturating_sub(text.width()));
        let st = Style::new().fg(BASE).bg(MAUVE).add_modifier(Modifier::BOLD);
        return Line::from(Span::styled(text + &fill, st));
    }
    let mut spans = vec![Span::raw("   ")];
    spans.extend(highlight(&key, tok, Style::new().fg(PINK).bold()));
    spans.push(Span::raw(pad));
    spans.extend(highlight(&desc, tok, Style::new().fg(TEXT_SUB)));
    Line::from(spans)
}

/// The first case-insensitive match of `tok` in yellow bold, the rest in `base`.
fn highlight(text: &str, tok: &str, base: Style) -> Vec<Span<'static>> {
    let lower = text.to_lowercase();
    match (!tok.is_empty() && lower.len() == text.len())
        .then(|| lower.find(tok))
        .flatten()
    {
        Some(i) => vec![
            Span::styled(text[..i].to_string(), base),
            Span::styled(
                text[i..i + tok.len()].to_string(),
                Style::new().fg(YELLOW).bold(),
            ),
            Span::styled(text[i + tok.len()..].to_string(), base),
        ],
        None => vec![Span::styled(text.to_string(), base)],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyEvent;

    fn press(h: &mut Help, c: KeyCode) -> bool {
        h.key(KeyEvent::new(c, KeyModifiers::NONE))
    }

    #[test]
    fn filters_and_closes() {
        let mut h = Help::default();
        // letters do nothing until "/" starts the search
        assert!(press(&mut h, KeyCode::Char('x')));
        assert_eq!(h.filter, "");
        assert!(press(&mut h, KeyCode::Char('/')));
        assert!(press(&mut h, KeyCode::Char('r')));
        assert!(press(&mut h, KeyCode::Char('e')));
        assert!(press(&mut h, KeyCode::Char('s')));
        // "res" matches resume lines (and sections stay out of navigation)
        let nav = h.nav();
        assert!(!nav.is_empty() && nav.iter().all(|&i| !ROWS[i].section));
        assert!(nav.iter().any(|&i| ROWS[i].desc.contains("resume")));
        press(&mut h, KeyCode::Backspace);
        assert_eq!(h.filter, "re");
        // while typing, q and ? are letters, not "close"
        assert!(press(&mut h, KeyCode::Char('q')));
        assert_eq!(h.filter, "req");
        press(&mut h, KeyCode::Backspace);
        // Enter keeps the search and goes back to j/k; Esc then clears it; Esc again closes
        assert!(press(&mut h, KeyCode::Enter));
        assert!(press(&mut h, KeyCode::Char('j')));
        assert_eq!(h.filter, "re");
        assert!(press(&mut h, KeyCode::Esc));
        assert_eq!(h.filter, "");
        assert!(!press(&mut h, KeyCode::Esc));
        assert!(!press(&mut h, KeyCode::Char('?')));
    }
}
