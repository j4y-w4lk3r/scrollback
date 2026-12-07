//! Terminal UI with three tabs: Chats (numbered list, search, rename, resume, reader),
//! Stats (token usage and limits) and Machines (which agent CLIs work where).
//!
//! Speed: list rows are built once per refresh and only the visible ones are drawn; the reader
//! wraps a chat once (per width and fold state); nothing is redrawn unless something changed;
//! each frame is sent as one synchronized update so the terminal never shows half a frame.
use crate::db::{self, Filter, MsgRow, Query, Scope, SessionRow};
use crate::help::Help;
use crate::machines::{self, MachineStatus};
use crate::{alarms, ask, carry, export, folders, resume, snippets, stats, timeline, todos, when};
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use ratatui::{
    Frame,
    layout::{Alignment, Constraint, Layout, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, BorderType, List, ListItem, ListState, Paragraph},
};
use rusqlite::Connection;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// What the user chose when leaving the TUI.
pub enum Outcome {
    Quit,
    Resume(Box<SessionRow>),
    /// continue the chat on (machine, folder)
    Move(Box<SessionRow>, String, Option<String>),
    /// its folder is gone / machine offline: copy it here under ~/sb-resumed and resume (the reason)
    AutoContinue(Box<SessionRow>, String),
    /// X: scrub this chat's secrets (asks in the plain terminal, then the list comes back where it was)
    Scrub(Box<SessionRow>, Place),
    /// the index changed (R, or chat-sync brought a new copy): open it again where it was (with this message)
    Reopen(String, Place),
}

/// Where the list was: search, order, filters and the selected chat, so a reload keeps it.
#[derive(Clone, Default)]
pub struct Place {
    query: String,
    scope: Scope,
    sort: Sort,
    label_filter: Option<String>,
    show_hidden: bool,
    show_helpers: bool,
    show_tokens: bool,
    /// the selected chat (tool, uid) and how far down the screen it was
    sel: Option<(String, String)>,
    sel_line: usize,
    /// the tab that was open (Chats, or a Stats view)
    tab: Option<Tab>,
}

/// Identifies the index file and its last change: a new copy (new inode) or new chats (synced_at).
#[derive(PartialEq, Clone, Default)]
struct IndexStamp {
    ino: u64,
    synced_at: Option<String>,
}

fn index_stamp(c: &Connection, db_path: &Path) -> IndexStamp {
    use std::os::unix::fs::MetadataExt;
    IndexStamp {
        ino: std::fs::metadata(db_path).map(|m| m.ino()).unwrap_or(0),
        synced_at: db::meta(c, "synced_at"),
    }
}

/// How often the index file is looked at for a new copy.
const INDEX_CHECK: Duration = Duration::from_secs(3);

/// The order of the chat list (o cycles through them).
#[derive(Clone, Copy, PartialEq, Default)]
enum Sort {
    #[default]
    Newest,
    Oldest,
    Messages,
}

impl Sort {
    fn next(self) -> Sort {
        match self {
            Sort::Newest => Sort::Oldest,
            Sort::Oldest => Sort::Messages,
            Sort::Messages => Sort::Newest,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Sort::Newest => "newest first",
            Sort::Oldest => "oldest first",
            Sort::Messages => "most messages first",
        }
    }
}

/// Wait this long after the last key before searching (the typed text shows at once).
const DEBOUNCE: Duration = Duration::from_millis(120);

/// Searches run on their own connection in a thread, so typing never waits for a query.
/// Only the newest request runs; a running stale one is interrupted.
struct Searcher {
    tx: mpsc::Sender<(u64, Query, Filter)>,
    rx: mpsc::Receiver<(u64, Vec<SessionRow>)>,
    interrupt: Option<rusqlite::InterruptHandle>,
    /// generation of the newest request; results of older ones are dropped
    generation: u64,
    /// the query changed at this time and hasn't been sent yet
    changed: Option<Instant>,
    /// a request is out
    busy: bool,
}

impl Searcher {
    fn start(db: &Path) -> Searcher {
        let (tx, req_rx) = mpsc::channel::<(u64, Query, Filter)>();
        let (res_tx, rx) = mpsc::channel();
        let (ih_tx, ih_rx) = mpsc::channel();
        let db = db.to_path_buf();
        std::thread::spawn(move || {
            let Ok(c) = db::open(&db) else { return };
            let _ = ih_tx.send(c.get_interrupt_handle());
            while let Ok(mut req) = req_rx.recv() {
                while let Ok(newer) = req_rx.try_recv() {
                    req = newer;
                }
                let (g, q, f) = req;
                let rows = db::sessions_q(&c, &q, f).unwrap_or_default();
                if res_tx.send((g, rows)).is_err() {
                    return;
                }
            }
        });
        Searcher {
            tx,
            rx,
            interrupt: ih_rx.recv_timeout(Duration::from_secs(5)).ok(),
            generation: 0,
            changed: None,
            busy: false,
        }
    }

    fn send(&mut self, q: Query, f: Filter) {
        self.generation += 1;
        self.changed = None;
        if self.busy
            && let Some(ih) = &self.interrupt
        {
            ih.interrupt();
        }
        self.busy = self.tx.send((self.generation, q, f)).is_ok();
    }
}

enum MoveStage {
    Machine,
    Dir { to: String },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Tab {
    Chats,
    Stats,
    Machines,
    Timeline,
    Inbox,
}

/// The tabs at the top. Stats stands for its three views (Usage, Timeline, Machines).
const TABS: [(Tab, &str); 3] = [
    (Tab::Chats, "Chats"),
    (Tab::Inbox, "Inbox"),
    (Tab::Stats, "Stats"),
];

/// The views inside the Stats tab, switched with ←/→ (h/l).
const STATS_VIEWS: [(Tab, &str); 3] = [
    (Tab::Stats, "Usage"),
    (Tab::Timeline, "Timeline"),
    (Tab::Machines, "Machines"),
];

/// The top tab a view belongs to.
fn group(t: Tab) -> Tab {
    match t {
        Tab::Stats | Tab::Timeline | Tab::Machines => Tab::Stats,
        t => t,
    }
}

/// A list of multi-line items with a selection (Timeline, Inbox, commands).
#[derive(Default)]
struct Pick {
    items: Vec<ListItem<'static>>,
    sel: usize,
    offset: usize,
}

impl Pick {
    fn set(&mut self, items: Vec<ListItem<'static>>) {
        self.items = items;
        self.sel = self.sel.min(self.items.len().saturating_sub(1));
    }
    fn key(&mut self, k: KeyEvent, view_h: usize) -> bool {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        let n = self.items.len() as i64;
        if n == 0 {
            return false;
        }
        let d: i64 = match k.code {
            KeyCode::Char('j') | KeyCode::Down => 1,
            KeyCode::Char('k') | KeyCode::Up => -1,
            KeyCode::Char('d') if ctrl => (view_h / 4).max(1) as i64,
            KeyCode::Char('u') if ctrl => -((view_h / 4).max(1) as i64),
            KeyCode::PageDown => (view_h / 2).max(1) as i64,
            KeyCode::PageUp => -((view_h / 2).max(1) as i64),
            KeyCode::Char('g') | KeyCode::Home => -n,
            KeyCode::Char('G') | KeyCode::End => n,
            _ => return false,
        };
        self.sel = (self.sel as i64 + d).clamp(0, n - 1) as usize;
        true
    }
}

/// An Inbox entry.
enum InboxItem {
    Alarm(alarms::Alarm),
    Todo(todos::Todo),
}

enum Mode {
    List,
    Search,
    Rename {
        row: Box<SessionRow>,
        buf: String,
    },
    Move {
        row: Box<SessionRow>,
        stage: MoveStage,
        buf: String,
    },
    /// y/n: continue this chat here (folder gone / machine offline)
    Confirm {
        row: Box<SessionRow>,
        why: String,
    },
    /// typing a question for `a`
    Ask {
        buf: String,
    },
    /// d: typing a date to jump to
    Jump {
        buf: String,
    },
    /// l: typing the chat's labels
    Label {
        row: Box<SessionRow>,
        buf: String,
    },
    /// Claude's answer (or "asking…")
    Answer {
        question: String,
        page: Page,
    },
    Reader(Box<Reader>),
}

struct Reader {
    row: SessionRow,
    msgs: Vec<MsgRow>,
    expand: bool,
    scroll: usize,
    /// jump to the start of this message once the lines are built
    goto_msg: Option<usize>,
    cache: Option<Wrapped>,
}

struct Wrapped {
    width: u16,
    expand: bool,
    lines: Vec<Line<'static>>,
    /// first line of each message
    msg_start: Vec<usize>,
}

/// A page of text with a scroll position (Stats and Machines tabs).
#[derive(Default)]
struct Page {
    lines: Vec<Line<'static>>,
    scroll: usize,
}

struct App {
    tab: Tab,
    rows: Vec<SessionRow>,
    /// Cursor's dash-encoded folder name -> the real folder name (from the paths other chats know)
    dirs: HashMap<String, String>,
    /// Nerd Font folder icon in front of the folder (config "icons" = off turns it off)
    icons: bool,
    /// inner width of the chat list the items were laid out for (0 = not drawn yet)
    list_w: u16,
    /// per row: the day it belongs to and how many chats that day has (for the day lines),
    /// and whether a new day starts at this row
    row_days: Vec<(String, bool)>,
    /// show only this machine / this tool (f / F cycle through them)
    machine_filter: Option<String>,
    tool_filter: Option<String>,
    /// the preview pane (wide windows): the selected chat's first and last messages
    preview: Option<Preview>,
    /// the last frame had room for the preview pane
    wide: bool,
    /// the preview pane is wanted (v toggles it; saved as config "preview")
    preview_on: bool,
    /// the info box (i) about one chat
    info: Option<SessionRow>,
    /// rows drawn once per refresh (or when the token column is switched)
    items: Vec<ListItem<'static>>,
    sel: Option<usize>,
    /// first row on screen
    offset: usize,
    query: String,
    mode: Mode,
    show_hidden: bool,
    show_helpers: bool,
    show_tokens: bool,
    status: String,
    /// height of the text area in the last frame (for paging)
    view_h: usize,
    /// rows must be reloaded after this batch of events (keep_sel: keep the selected index)
    reload: Option<bool>,
    /// the ? menu, drawn over everything while open
    help: Option<Help>,
    stats: Page,
    machines: Page,
    /// a machine check running in the background
    machines_busy: Option<mpsc::Receiver<Result<Vec<MachineStatus>, String>>>,
    /// a live Codex limits reading running in the background (codex app-server)
    codex_busy: Option<mpsc::Receiver<bool>>,
    db_path: PathBuf,
    /// where search words must match (Ctrl-T)
    scope: Scope,
    searcher: Searcher,
    /// this index is a read-only copy from the primary
    replica: Option<String>,
    /// machines to offer for "continue on…"
    known_machines: Vec<String>,
    /// the newest chat (green ●), also in search results
    newest: Option<i64>,
    /// open secret alarms (red badge)
    alarm_count: i64,
    timeline: Pick,
    days: Vec<timeline::Day>,
    inbox: Pick,
    inbox_items: Vec<InboxItem>,
    /// a todo refresh (Claude) running in the background
    todos_busy: Option<mpsc::Receiver<Result<todos::Refresh, String>>>,
    snippets: Pick,
    snips: Vec<snippets::Snip>,
    /// key hints in the bottom bar (`.` toggles, remembered in the config)
    hints: bool,
    /// the Stats view shown when the Stats tab is opened (the last one used)
    stats_view: Tab,
    /// an `a` question running in the background
    ask_busy: Option<mpsc::Receiver<Result<Vec<String>, String>>>,
    /// chats that raised a secret alarm (red ! until scrubbed)
    alarm_uids: std::collections::HashSet<String>,
    /// list order (o)
    sort: Sort,
    /// show only chats with this label (L cycles)
    label_filter: Option<String>,
    /// when the primary last read the chats (meta synced_at, RFC 3339)
    synced_at: Option<String>,
    /// an R sync running on the primary
    sync_busy: Option<mpsc::Receiver<Result<(), String>>>,
    /// leave the list and open the index again (after a sync), with this message
    reopen: Option<String>,
    /// the index as it was when the list was loaded, and when it was last looked at
    stamp: IndexStamp,
    stamp_checked: Instant,
    /// the short sb doctor (title bar), found in the background when the list opens
    health: Vec<String>,
    health_busy: Option<mpsc::Receiver<Vec<String>>>,
    /// a new index arrived while you were busy (reading, typing): reload once back in the list
    index_changed: bool,
}

const HL: Style = Style::new().fg(Color::Black).bg(Color::Yellow);
const MISSING: Color = Color::LightRed;
// Catppuccin, like the help menu
const MAUVE: Color = Color::Rgb(0xcb, 0xa6, 0xf7);
const BASE: Color = Color::Rgb(0x1e, 0x1e, 0x2e);
const MUTED: Color = Color::Rgb(0x6c, 0x70, 0x86);

/// Check chat folders in the background (machines not checked for a day); says when done.
fn check_folders(db: &Path) -> mpsc::Receiver<()> {
    let (tx, rx) = mpsc::channel();
    let db = db.to_path_buf();
    std::thread::spawn(move || {
        let Ok(c) = db::open(&db) else { return };
        if let Ok(ms) = folders::stale(&c, folders::MAX_AGE)
            && !ms.is_empty()
            && folders::refresh(&c, Some(&ms)).is_ok()
        {
            let _ = tx.send(());
        }
    });
    rx
}

impl App {
    fn new(c: &Connection, db_path: &Path) -> Result<App> {
        let mut app = App {
            tab: Tab::Chats,
            rows: Vec::new(),
            dirs: HashMap::new(),
            list_w: 0,
            row_days: Vec::new(),
            machine_filter: None,
            tool_filter: None,
            preview: None,
            wide: false,
            preview_on: resume::config("preview").as_deref() != Some("off"),
            info: None,
            icons: resume::config("icons").as_deref() != Some("off"),
            items: Vec::new(),
            sel: None,
            offset: 0,
            query: String::new(),
            mode: Mode::List,
            show_hidden: false,
            show_helpers: false,
            show_tokens: false,
            status: String::new(),
            view_h: 20,
            reload: None,
            help: None,
            stats: Page::default(),
            machines: Page::default(),
            machines_busy: None,
            codex_busy: None,
            db_path: db_path.to_path_buf(),
            scope: Scope::All,
            searcher: Searcher::start(db_path),
            replica: db::is_replica(c)
                .then(|| db::meta(c, "primary").unwrap_or_else(|| "?".into())),
            known_machines: machines::names(c).unwrap_or_default(),
            newest: db::newest_id(c),
            alarm_count: alarms::count(c),
            timeline: Pick::default(),
            days: Vec::new(),
            inbox: Pick::default(),
            inbox_items: Vec::new(),
            todos_busy: None,
            snippets: Pick::default(),
            snips: Vec::new(),
            hints: resume::config("hints").as_deref() == Some("on"),
            stats_view: Tab::Stats,
            ask_busy: None,
            alarm_uids: db::alarm_uids(c),
            sort: Sort::default(),
            label_filter: None,
            synced_at: db::meta(c, "synced_at"),
            sync_busy: None,
            reopen: None,
            stamp: index_stamp(c, db_path),
            stamp_checked: Instant::now(),
            index_changed: false,
            health: Vec::new(),
            health_busy: Some(start_health(db_path)),
        };
        app.rows = db::sessions(c, None, app.filter())?;
        app.dirs = known_dirs(app.rows.iter().map(|r| r.project.as_str()));
        app.rebuild_items();
        app.sel = (!app.rows.is_empty()).then_some(0);
        Ok(app)
    }

    fn place(&self) -> Place {
        let r = self.sel.and_then(|i| self.rows.get(i));
        Place {
            query: self.query.clone(),
            scope: self.scope,
            sort: self.sort,
            label_filter: self.label_filter.clone(),
            show_hidden: self.show_hidden,
            show_helpers: self.show_helpers,
            show_tokens: self.show_tokens,
            sel: r.map(|r| (r.tool.clone(), r.uid.clone())),
            sel_line: self.sel.unwrap_or(0).saturating_sub(self.offset),
            tab: Some(self.tab),
        }
    }

    /// Back where the list was before a reload; a chat that is gone leaves the selection at the top.
    fn restore(&mut self, c: &Connection, p: Place) {
        self.query = p.query;
        self.scope = p.scope;
        self.sort = p.sort;
        self.label_filter = p.label_filter;
        self.show_hidden = p.show_hidden;
        self.show_helpers = p.show_helpers;
        self.show_tokens = p.show_tokens;
        refresh(c, self, false);
        if let Some((tool, uid)) = p.sel
            && let Some(i) = self
                .rows
                .iter()
                .position(|r| r.tool == tool && r.uid == uid)
        {
            self.sel = Some(i);
            self.offset = i.saturating_sub(p.sel_line);
        }
        // the Stats views come back too (the Inbox opens on the list: it has its own work running)
        if let Some(t) = p.tab.filter(|t| group(*t) == Tab::Stats) {
            set_tab(c, self, t);
        }
    }

    /// In the plain chat list with nothing open or typed: a reload won't take anything away.
    fn at_rest(&self) -> bool {
        (group(self.tab) == Tab::Stats && self.tab != Tab::Machines
            || self.tab == Tab::Chats && matches!(self.mode, Mode::List))
            && self.help.is_none()
            && self.info.is_none()
            && self.searcher.changed.is_none()
            && !self.searcher.busy
            && self.sync_busy.is_none()
    }

    fn filter(&self) -> Filter {
        Filter {
            hidden: self.show_hidden,
            helpers: self.show_helpers,
        }
    }

    fn parsed(&self) -> Query {
        db::parse_query(&self.query, self.scope)
    }

    /// The search is over commands (snippets), not chats.
    fn cmd_scope(&self) -> bool {
        self.parsed().scope == Scope::Commands
    }

    /// The query text changed: search once the keys stop for a moment.
    fn query_changed(&mut self) {
        self.searcher.changed = Some(Instant::now());
    }

    fn rebuild_items(&mut self) {
        let num_w = self.rows.len().max(1).to_string().len();
        let tok = self.show_tokens;
        let newest = self.newest;
        // f / F filters, then pinned chats first (the rest stays newest first)
        if let Some(m) = &self.machine_filter {
            self.rows.retain(|r| &r.machine == m);
        }
        if let Some(t) = &self.tool_filter {
            self.rows.retain(|r| &r.tool == t);
        }
        if let Some(l) = &self.label_filter {
            self.rows.retain(|r| r.labels.contains(l));
        }
        // o: the order (rows come newest first; after another order they must be put back)
        match self.sort {
            Sort::Newest => self.rows.sort_by(|a, b| b.ended.cmp(&a.ended)),
            Sort::Oldest => self.rows.sort_by(|a, b| a.ended.cmp(&b.ended)),
            Sort::Messages => self.rows.sort_by_key(|r| std::cmp::Reverse(r.n_msgs)),
        }
        self.rows.sort_by_key(|r| !r.pinned);
        let by_day = self.sort != Sort::Messages;
        // day lines: below the pinned ones the rows come by date, so a new day starts where the date changes
        let days: Vec<Option<chrono::NaiveDate>> = self
            .rows
            .iter()
            .map(|r| {
                if r.pinned || !by_day {
                    None
                } else {
                    when::day(&r.ended)
                }
            })
            .collect();
        self.row_days = self
            .rows
            .iter()
            .zip(&days)
            .enumerate()
            .map(|(i, (r, d))| {
                let label = match d {
                    _ if r.pinned => "★ pinned".to_string(),
                    _ if !by_day => "most messages first".to_string(),
                    Some(d) => when::day_label(*d),
                    None => "no date".to_string(),
                };
                let first = i == 0 || days[i - 1] != *d || self.rows[i - 1].pinned != r.pinned;
                (label, first)
            })
            .collect();
        let notes: Vec<String> = self.rows.iter().map(row_notes).collect();
        let notes_w = notes
            .iter()
            .map(|n| n.width())
            .max()
            .unwrap_or(0)
            .min(NOTES_MAX);
        // columns before the title: number, ●, time, tool, machine, tokens, folder mark + folder
        // (each │ separator is 3 columns: " │ ")
        // pinned chats show their date (dd/mm/yyyy) instead of the time: a wider column then
        // (and every chat does when there are no day lines)
        let time_w = if !by_day || self.rows.iter().any(|r| r.pinned) {
            10
        } else {
            5
        };
        let fixed = num_w
            + 1
            + 2
            + time_w
            + 3
            + 7
            + 5
            + 3
            + if tok { 9 } else { 0 }
            + if self.icons { 2 } else { 1 }
            + 18
            + 3;
        let tail = 3 + 7 + if notes_w > 0 { 2 + notes_w } else { 0 };
        let title_w = if self.list_w == 0 {
            TITLE_W
        } else {
            (self.list_w as usize)
                .saturating_sub(fixed + tail)
                .max(TITLE_MIN)
        };
        let words: Vec<String> = if self.cmd_scope() {
            Vec::new()
        } else {
            self.parsed()
                .words
                .iter()
                .map(|w| w.trim_end_matches('*').to_lowercase())
                .filter(|w| w.chars().count() >= 2)
                .collect()
        };
        let look = Look {
            dirs: &self.dirs,
            icons: self.icons,
            title_w,
            notes_w,
            words: &words,
            time_w,
            dated: !by_day,
            alarms: &self.alarm_uids,
        };
        self.items = self
            .rows
            .iter()
            .zip(&notes)
            .enumerate()
            .map(|(i, (r, n))| row_item(i, num_w, r, tok, newest == Some(r.id), &look, n))
            .collect();
    }
}

pub fn run(
    c: &Connection,
    db_path: &Path,
    status: String,
    place: Option<Place>,
) -> Result<Outcome> {
    let mut app = App::new(c, db_path)?;
    if let Some(p) = place {
        app.restore(c, p);
    }
    app.status = status;
    let folders_done = check_folders(db_path);
    let mut term = ratatui::init();
    let res = (|| -> Result<Outcome> {
        let mut dirty = true;
        loop {
            if dirty {
                load_preview(c, &mut app);
                // one synchronized update per frame: no tearing over SSH / tmux
                crossterm::queue!(term.backend_mut(), BeginSynchronizedUpdate)?;
                term.draw(|f| draw(f, &mut app))?;
                crossterm::execute!(term.backend_mut(), EndSynchronizedUpdate)?;
                dirty = false;
                // the frame just found out the window is wide: show the preview right away
                if app.wide
                    && app.tab == Tab::Chats
                    && app.sel.and_then(|i| app.rows.get(i)).map(|r| r.id)
                        != app.preview.as_ref().map(|p| p.id)
                {
                    dirty = true;
                    continue;
                }
            }
            // search results that came in
            while let Ok((g, rows)) = app.searcher.rx.try_recv() {
                if g == app.searcher.generation {
                    app.searcher.busy = false;
                    app.rows = rows;
                    app.rebuild_items();
                    app.sel = (!app.rows.is_empty()).then_some(0);
                    app.offset = 0;
                    dirty = true;
                }
            }
            if dirty {
                continue;
            }
            // a search waiting for the keys to stop
            if let Some(t) = app.searcher.changed
                && t.elapsed() >= DEBOUNCE
            {
                if app.cmd_scope() {
                    app.searcher.changed = None;
                    load_snippets(c, &mut app);
                } else {
                    let (q, f) = (app.parsed(), app.filter());
                    app.searcher.send(q, f);
                }
                dirty = true;
                continue;
            }
            // wait for a key, but look at the background work now and then
            let wait = match app.searcher.changed {
                Some(t) => DEBOUNCE
                    .saturating_sub(t.elapsed())
                    .max(Duration::from_millis(1)),
                None if app.searcher.busy => Duration::from_millis(15),
                None => Duration::from_millis(250),
            };
            if !event::poll(wait)? {
                if folders_done.try_recv().is_ok() {
                    refresh(c, &mut app, true);
                    dirty = true;
                }
                if poll_machines(c, &mut app) {
                    dirty = true;
                }
                if let Some(rx) = &app.codex_busy {
                    match rx.try_recv() {
                        Ok(new) => {
                            app.codex_busy = None;
                            if new && app.tab == Tab::Stats {
                                load_stats(c, &mut app);
                                dirty = true;
                            }
                        }
                        Err(mpsc::TryRecvError::Disconnected) => app.codex_busy = None,
                        Err(mpsc::TryRecvError::Empty) => {}
                    }
                }
                if poll_background(c, &mut app) {
                    dirty = true;
                }
                if let Some(s) = app.reopen.take() {
                    return Ok(Outcome::Reopen(s, app.place()));
                }
                // chat-sync brought a new copy of the index, or new chats on the primary: reload,
                // but only once you are back in the plain list (never while reading or typing)
                if app.stamp_checked.elapsed() >= INDEX_CHECK {
                    app.stamp_checked = Instant::now();
                    if index_stamp(c, db_path) != app.stamp {
                        app.index_changed = true;
                    }
                }
                if app.index_changed && app.at_rest() {
                    let at = chrono::Local::now().format("%H:%M");
                    return Ok(Outcome::Reopen(
                        format!("new chats synced at {at}: refreshed"),
                        app.place(),
                    ));
                }
                continue;
            }
            // handle everything that is already queued before drawing again (smooth key repeat)
            let mut evs = vec![event::read()?];
            while evs.len() < 512 && event::poll(Duration::ZERO)? {
                evs.push(event::read()?);
            }
            for ev in evs {
                match ev {
                    Event::Key(k) if k.kind == KeyEventKind::Press => {
                        dirty = true;
                        if let Some(out) = key(c, &mut app, k)? {
                            return Ok(out);
                        }
                    }
                    Event::Resize(..) => dirty = true,
                    _ => {}
                }
            }
            if let Some(keep_sel) = app.reload.take() {
                refresh(c, &mut app, keep_sel);
            }
        }
    })();
    ratatui::restore();
    res
}

/// Resume; when its folder is gone or its machine is offline, offer to continue it here (y/n).
fn try_resume(app: &mut App, r: SessionRow) -> Option<Outcome> {
    let now = r.current();
    if let Some(why) = carry::needs_continue(&r) {
        app.mode = Mode::Confirm {
            row: Box::new(r),
            why,
        };
        return None;
    }
    if now.machine != resume::this_machine() && carry::online(&now.machine) == Some(false) {
        app.status = format!(
            "{} is offline: press m to continue this chat on another machine",
            now.machine
        );
        return None;
    }
    Some(Outcome::Resume(Box::new(r)))
}

/// sb doctor's short check in the background (it asks the machines, which takes a few seconds).
fn start_health(db_path: &Path) -> mpsc::Receiver<Vec<String>> {
    let (tx, rx) = mpsc::channel();
    let p = db_path.to_path_buf();
    std::thread::spawn(move || {
        if let Ok(c) = db::open(&p) {
            let _ = tx.send(crate::doctor::quick_problems(&c));
        }
    });
    rx
}

/// Finished background work (todo refresh, a question): show it. True when something changed.
fn poll_background(c: &Connection, app: &mut App) -> bool {
    let mut changed = false;
    if let Some(rx) = &app.health_busy {
        match rx.try_recv() {
            Ok(h) => {
                app.health_busy = None;
                changed = app.health != h;
                app.health = h;
            }
            Err(mpsc::TryRecvError::Disconnected) => app.health_busy = None,
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if let Some(rx) = &app.sync_busy {
        match rx.try_recv() {
            Ok(r) => {
                app.sync_busy = None;
                app.reopen = Some(match r {
                    Ok(()) => "synced: the list is fresh".into(),
                    Err(e) => format!("sync finished with problems: {e}"),
                });
                changed = true;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                app.sync_busy = None;
                changed = true;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if let Some(rx) = &app.todos_busy {
        match rx.try_recv() {
            Ok(r) => {
                app.todos_busy = None;
                app.status = match r {
                    Ok(r) => format!(
                        "{} new follow-ups found, {} suggested, {} already in TickTick",
                        r.found, r.kept, r.already
                    ),
                    Err(e) => format!("could not look for follow-ups: {e}"),
                };
                load_inbox(c, app);
                changed = true;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                app.todos_busy = None;
                changed = true;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    if let Some(rx) = &app.ask_busy {
        match rx.try_recv() {
            Ok(r) => {
                app.ask_busy = None;
                let lines: Vec<Line<'static>> = match r {
                    Ok(ls) => ls.into_iter().map(Line::from).collect(),
                    Err(e) => vec![Line::from(format!("no answer: {e}")).fg(MISSING)],
                };
                if let Mode::Answer { page, .. } = &mut app.mode {
                    page.lines = lines;
                    page.scroll = 0;
                }
                changed = true;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                app.ask_busy = None;
                changed = true;
            }
            Err(mpsc::TryRecvError::Empty) => {}
        }
    }
    changed
}

/// Write chat `r` as Markdown into ~/sb-exports (export_dir in the config); never overwrites.
fn export_chat(c: &Connection, r: &SessionRow) -> Result<String> {
    let base = resume::config("export_dir").unwrap_or_else(|| "~/sb-exports".into());
    let dir = match base.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().unwrap_or_default().join(rest),
        None => PathBuf::from(&base),
    };
    std::fs::create_dir_all(&dir)?;
    let date = when::day(&r.ended)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    let slug: String = r
        .display_title()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect::<String>()
        .split('-')
        .filter(|w| !w.is_empty())
        .take(8)
        .collect::<Vec<_>>()
        .join("-");
    let md = export::markdown(c, r)?;
    for i in 0..100 {
        let name = if i == 0 {
            format!("{date}-{slug}.md")
        } else {
            format!("{date}-{slug}-{i}.md")
        };
        let p = dir.join(name);
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&p)
        {
            use std::io::Write;
            f.write_all(md.as_bytes())?;
            return Ok(p.to_string_lossy().into_owned());
        }
    }
    anyhow::bail!("too many exports with that name in {}", dir.display())
}

fn load_timeline(c: &Connection, app: &mut App) {
    app.days = timeline::days(c).unwrap_or_default();
    let max = app
        .days
        .iter()
        .take(60)
        .map(|d| d.messages)
        .max()
        .unwrap_or(1);
    let items = app.days.iter().map(|d| day_item(d, max)).collect();
    app.timeline.set(items);
}

fn day_item(d: &timeline::Day, max: i64) -> ListItem<'static> {
    let today = d.date == chrono::Local::now().format("%Y-%m-%d").to_string();
    let date_style = if today {
        Style::new().fg(Color::LightGreen).bold()
    } else {
        Style::new()
    };
    let mut lines = vec![Line::from(vec![
        Span::styled(format!(" {:<15}", d.label()), date_style),
        Span::styled(
            format!("{:<20}", timeline::bar(d.messages, max, 20)),
            Style::new().fg(MAUVE),
        ),
        Span::raw(format!(" {:>5} msgs  {:>3} chats", d.messages, d.chats)).dim(),
    ])];
    for (m, ps) in &d.places {
        let names: Vec<String> = ps
            .iter()
            .take(6)
            .map(|(p, n)| format!("{p} ({n})"))
            .collect();
        let more = if ps.len() > 6 {
            format!(" +{}", ps.len() - 6)
        } else {
            String::new()
        };
        lines.push(Line::from(vec![
            Span::raw("     "),
            Span::raw(format!("{m:<6} ")).fg(Color::Cyan),
            Span::raw(names.join(", ") + &more).dim(),
        ]));
    }
    ListItem::new(lines)
}

fn load_inbox(c: &Connection, app: &mut App) {
    app.alarm_count = alarms::count(c);
    let mut items = Vec::new();
    for a in alarms::open(c).unwrap_or_default() {
        items.push(InboxItem::Alarm(a));
    }
    for t in todos::open(c).unwrap_or_default() {
        items.push(InboxItem::Todo(t));
    }
    let list = items
        .iter()
        .map(|it| match it {
            InboxItem::Alarm(a) => ListItem::new(vec![
                Line::from(vec![
                    Span::styled(" ⚠ secret  ", Style::new().fg(MISSING).bold()),
                    Span::raw(format!("{} · {}… ({} chars)", a.rule, a.prefix, a.len)),
                ]),
                Line::from(
                    Span::raw(format!(
                        "            in \"{}\" ({} on {}) · rotate it, then x",
                        a.title, a.tool, a.machine
                    ))
                    .dim(),
                ),
            ]),
            InboxItem::Todo(t) => ListItem::new(vec![
                Line::from(vec![
                    Span::styled(" ○ idea    ", Style::new().fg(Color::LightBlue)),
                    Span::raw(t.title.clone()).bold(),
                ]),
                Line::from(
                    Span::raw(format!(
                        "            {} · {} on {} · {}",
                        when::date_time(&t.ts),
                        t.tool,
                        t.machine,
                        t.source
                    ))
                    .dim(),
                ),
            ]),
        })
        .collect();
    app.inbox_items = items;
    app.inbox.set(list);
}

fn load_snippets(c: &Connection, app: &mut App) {
    let q = app.parsed();
    let ws: Vec<&str> = q.words.iter().map(String::as_str).collect();
    app.snips = snippets::search(c, &ws, 500).unwrap_or_default();
    let items = app
        .snips
        .iter()
        .map(|s| {
            let (mark, st) = match s.ok {
                Some(true) => ("ok    ", Style::new().fg(Color::LightGreen)),
                Some(false) => ("failed", Style::new().fg(MISSING)),
                None => ("?     ", Style::new().fg(MUTED)),
            };
            let runs = if s.runs > 1 {
                format!(" ×{}", s.runs)
            } else {
                String::new()
            };
            let first = s.cmd.lines().next().unwrap_or("").to_string();
            let more = s.cmd.lines().count().saturating_sub(1);
            let more = if more > 0 {
                format!("  (+{more} lines)")
            } else {
                String::new()
            };
            ListItem::new(vec![
                Line::from(vec![
                    Span::styled(format!(" {mark} "), st),
                    Span::raw(first),
                    Span::raw(more).dim(),
                ]),
                Line::from(
                    Span::raw(format!(
                        "        {}{runs} · {} · {}",
                        when::date_time(&s.ts),
                        s.machine,
                        s.title
                    ))
                    .dim(),
                ),
            ])
        })
        .collect();
    app.snippets.sel = 0;
    app.snippets.offset = 0;
    app.snippets.set(items);
}

/// Open chat `id` in the reader (Chats tab).
fn open_chat(c: &Connection, app: &mut App, id: i64) -> Result<()> {
    let rows = db::sessions(
        c,
        None,
        Filter {
            hidden: true,
            helpers: true,
        },
    )?;
    let Some(r) = rows.into_iter().find(|r| r.id == id) else {
        app.status = "that chat is not in the index (anymore)".into();
        return Ok(());
    };
    let msgs = db::messages(c, r.id)?;
    app.tab = Tab::Chats;
    app.mode = Mode::Reader(Box::new(Reader {
        row: r,
        msgs,
        expand: false,
        scroll: 0,
        goto_msg: None,
        cache: None,
    }));
    Ok(())
}

/// Start "continue on…" (m): ask for the machine first.
fn start_move(app: &mut App, r: SessionRow) {
    if r.tool == "cursor" {
        app.status = "Cursor chats can't be moved: cursor-agent keeps its chats in its own store (Enter reads it here)".into();
        return;
    }
    app.mode = Mode::Move {
        row: Box::new(r),
        stage: MoveStage::Machine,
        buf: resume::this_machine(),
    };
}

fn set_tab(c: &Connection, app: &mut App, t: Tab) {
    app.tab = t;
    app.status.clear();
    match t {
        Tab::Stats => {
            load_stats(c, app);
            // a fresh Codex reading when the last one here is over 5 minutes old
            if app.codex_busy.is_none() && crate::limits::codex_age(c).is_none_or(|a| a > 300) {
                let (tx, rx) = mpsc::channel();
                let db = app.db_path.clone();
                std::thread::spawn(move || {
                    let ok = db::open(&db)
                        .ok()
                        .and_then(|c| crate::limits::refresh_codex(&c).ok())
                        .unwrap_or(false);
                    let _ = tx.send(ok);
                });
                app.codex_busy = Some(rx);
            }
        }
        Tab::Machines => {
            app.machines.lines = machine_lines(
                &machines::cached(c).unwrap_or_default(),
                app.machines_busy.is_some(),
            );
            // check again when it's been a while (or never)
            if machines::age(c).is_none_or(|a| a > 600) {
                start_machine_check(app);
            }
        }
        Tab::Timeline => load_timeline(c, app),
        Tab::Inbox => load_inbox(c, app),
        Tab::Chats => {}
    }
    if group(t) == Tab::Stats {
        app.stats_view = t;
    }
}

/// ←/→ (h/l) in the Stats tab: the next / previous view. True when the key was one of them.
fn stats_view_key(c: &Connection, app: &mut App, k: KeyEvent) -> bool {
    let d = match k.code {
        KeyCode::Right | KeyCode::Char('l') => 1,
        KeyCode::Left | KeyCode::Char('h') => STATS_VIEWS.len() - 1,
        _ => return false,
    };
    let pos = STATS_VIEWS
        .iter()
        .position(|(t, _)| *t == app.tab)
        .unwrap_or(0);
    set_tab(c, app, STATS_VIEWS[(pos + d) % STATS_VIEWS.len()].0);
    true
}

fn load_stats(c: &Connection, app: &mut App) {
    app.stats.lines = match stats::compute(c) {
        Ok(s) => stats::lines(&s),
        Err(e) => vec![Line::from(format!("could not read the stats: {e:#}"))],
    };
}

fn start_machine_check(app: &mut App) {
    if app.machines_busy.is_some() {
        return;
    }
    let (tx, rx) = mpsc::channel();
    let db = app.db_path.clone();
    std::thread::spawn(move || {
        let r = db::open(&db)
            .and_then(|c| machines::refresh(&c))
            .map_err(|e| format!("{e:#}"));
        let _ = tx.send(r);
    });
    app.machines_busy = Some(rx);
}

/// A finished background machine check: show it. True when something changed.
fn poll_machines(c: &Connection, app: &mut App) -> bool {
    let Some(rx) = &app.machines_busy else {
        return false;
    };
    match rx.try_recv() {
        Ok(r) => {
            app.machines_busy = None;
            let ms = match r {
                Ok(ms) => ms,
                Err(e) => {
                    app.status = format!("machine check failed: {e}");
                    machines::cached(c).unwrap_or_default()
                }
            };
            app.machines.lines = machine_lines(&ms, false);
            true
        }
        Err(mpsc::TryRecvError::Empty) => false,
        Err(mpsc::TryRecvError::Disconnected) => {
            app.machines_busy = None;
            true
        }
    }
}

fn page_key(p: &mut Page, k: KeyEvent, view_h: usize) {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    let max = p.lines.len().saturating_sub(view_h);
    let d: i64 = match k.code {
        KeyCode::Char('j') | KeyCode::Down => 1,
        KeyCode::Char('k') | KeyCode::Up => -1,
        KeyCode::Char('d') if ctrl => (view_h / 2) as i64,
        KeyCode::Char('u') if ctrl => -((view_h / 2) as i64),
        KeyCode::PageDown | KeyCode::Char(' ') => view_h as i64,
        KeyCode::PageUp | KeyCode::Char('b') => -(view_h as i64),
        KeyCode::Char('g') | KeyCode::Home => -(p.scroll as i64),
        KeyCode::Char('G') | KeyCode::End => max as i64,
        _ => 0,
    };
    p.scroll = (p.scroll.min(max) as i64 + d).clamp(0, max as i64) as usize;
}

/// A text field has the keys: search, rename, labels, a date, a question, a move, the help search.
fn types_text(app: &App) -> bool {
    if let Some(h) = &app.help {
        return h.typing();
    }
    app.info.is_none()
        && app.tab == Tab::Chats
        && matches!(
            app.mode,
            Mode::Search
                | Mode::Rename { .. }
                | Mode::Move { .. }
                | Mode::Ask { .. }
                | Mode::Jump { .. }
                | Mode::Label { .. }
        )
}

fn key(c: &Connection, app: &mut App, k: KeyEvent) -> Result<Option<Outcome>> {
    let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
    if ctrl && matches!(k.code, KeyCode::Char('c') | KeyCode::Char('q')) {
        return Ok(Some(Outcome::Quit));
    }
    // q quits from every screen; only where you type text is it a letter (Esc first, then q)
    if k.code == KeyCode::Char('q') && !ctrl && !types_text(app) {
        return Ok(Some(Outcome::Quit));
    }
    if let Some(h) = &mut app.help {
        if !h.key(k) {
            app.help = None;
        }
        return Ok(None);
    }
    if app.info.is_some() {
        app.info = None;
        return Ok(None);
    }
    let typing = matches!(
        app.mode,
        Mode::Search
            | Mode::Rename { .. }
            | Mode::Move { .. }
            | Mode::Ask { .. }
            | Mode::Confirm { .. }
            | Mode::Jump { .. }
            | Mode::Label { .. }
    ) && app.tab == Tab::Chats;
    if !typing {
        if k.code == KeyCode::Char('?') {
            app.help = Some(Help::default());
            return Ok(None);
        }
        if k.code == KeyCode::Char('.') {
            app.hints = !app.hints;
            let v = if app.hints { "on" } else { "off" };
            if let Err(e) = resume::set_config("hints", v) {
                app.status = format!("key hints {v} (not saved: {e})");
            }
            return Ok(None);
        }
        let pos = TABS
            .iter()
            .position(|(t, _)| *t == group(app.tab))
            .unwrap_or(0);
        let next = match k.code {
            KeyCode::Tab => Some(TABS[(pos + 1) % TABS.len()].0),
            KeyCode::BackTab => Some(TABS[(pos + TABS.len() - 1) % TABS.len()].0),
            KeyCode::Char(ch @ '1'..='3') => Some(TABS[ch as usize - '1' as usize].0),
            _ => None,
        };
        if let Some(t) = next {
            // the Stats tab opens on the view used last
            let t = if t == Tab::Stats { app.stats_view } else { t };
            if t != app.tab {
                set_tab(c, app, t);
            }
            return Ok(None);
        }
        if group(app.tab) == Tab::Stats && stats_view_key(c, app, k) {
            return Ok(None);
        }
    }
    match app.tab {
        Tab::Stats => {
            match k.code {
                KeyCode::Char('q') | KeyCode::Esc => set_tab(c, app, Tab::Chats),
                KeyCode::Char('R') => {
                    if index_stamp(c, &app.db_path) != app.stamp {
                        // a newer index copy arrived: open it (the Stats view stays)
                        app.reopen = Some("stats re-read from the newest index".into());
                    } else {
                        load_stats(c, app);
                        app.status = "stats re-read from the index".into();
                    }
                }
                _ => page_key(&mut app.stats, k, app.view_h),
            }
            return Ok(None);
        }
        Tab::Machines => {
            match k.code {
                KeyCode::Char('q') | KeyCode::Esc => set_tab(c, app, Tab::Chats),
                KeyCode::Char('R') => {
                    start_machine_check(app);
                    app.machines.lines =
                        machine_lines(&machines::cached(c).unwrap_or_default(), true);
                }
                _ => page_key(&mut app.machines, k, app.view_h),
            }
            return Ok(None);
        }
        Tab::Timeline => {
            match k.code {
                KeyCode::Char('q') | KeyCode::Esc => set_tab(c, app, Tab::Chats),
                KeyCode::Char('R') => {
                    if index_stamp(c, &app.db_path) != app.stamp {
                        app.reopen = Some("timeline re-read from the newest index".into());
                    } else {
                        load_timeline(c, app);
                    }
                }
                KeyCode::Enter => {
                    if let Some(d) = app.days.get(app.timeline.sel) {
                        app.query = format!("day:{}", d.filter());
                        app.scope = Scope::All;
                        app.tab = Tab::Chats;
                        app.mode = Mode::List;
                        app.reload = Some(false);
                    }
                }
                _ => {
                    app.timeline.key(k, app.view_h);
                }
            }
            return Ok(None);
        }
        Tab::Inbox => {
            match k.code {
                KeyCode::Char('q') | KeyCode::Esc => set_tab(c, app, Tab::Chats),
                KeyCode::Char('x') => {
                    match app.inbox_items.get(app.inbox.sel) {
                        Some(InboxItem::Alarm(a)) => {
                            alarms::ack(c, Some(a.id))?;
                            app.status =
                                format!("alarm #{} acknowledged (did you rotate it?)", a.id);
                        }
                        Some(InboxItem::Todo(t)) => {
                            todos::set_state(c, &t.key, "dismissed")?;
                            app.status = format!("dismissed \"{}\"", t.title);
                        }
                        None => {}
                    }
                    load_inbox(c, app);
                }
                KeyCode::Char('a') => {
                    if let Some(InboxItem::Todo(t)) = app.inbox_items.get(app.inbox.sel) {
                        let title = db::session_by_uid(c, &t.machine, &t.tool, &t.uid)
                            .and_then(|id| {
                                c.query_row("SELECT coalesce(nullif(custom_title,''), nullif(ai_title,''), title) FROM sessions WHERE id=?1", [id], |r| r.get::<_, String>(0)).ok()
                            })
                            .unwrap_or_default();
                        app.status = match todos::add(c, t, &title) {
                            Ok(a) => format!("TickTick: {a}"),
                            Err(e) => format!("not added: {e:#}"),
                        };
                        load_inbox(c, app);
                    }
                }
                KeyCode::Char('R') => {
                    if app.todos_busy.is_none() {
                        let (tx, rx) = mpsc::channel();
                        let db = app.db_path.clone();
                        std::thread::spawn(move || {
                            let r = db::open(&db)
                                .and_then(|c| todos::refresh(&c, 7))
                                .map_err(|e| format!("{e:#}"));
                            let _ = tx.send(r);
                        });
                        app.todos_busy = Some(rx);
                        app.status =
                            "looking for follow-ups in the last 7 days (Claude haiku)…".into();
                    }
                }
                KeyCode::Enter => {
                    let id = match app.inbox_items.get(app.inbox.sel) {
                        Some(InboxItem::Todo(t)) => db::session_by_uid(c, &t.machine, &t.tool, &t.uid),
                        Some(InboxItem::Alarm(a)) => c
                            .query_row(
                                "SELECT s.id FROM alarms al JOIN sessions s ON s.uid=al.uid AND s.tool=al.tool AND s.machine=al.machine WHERE al.id=?1 ORDER BY s.ended DESC LIMIT 1",
                                [a.id],
                                |r| r.get(0),
                            )
                            .ok(),
                        None => None,
                    };
                    if let Some(id) = id {
                        open_chat(c, app, id)?;
                    }
                }
                _ => {
                    app.inbox.key(k, app.view_h);
                }
            }
            return Ok(None);
        }
        Tab::Chats => {}
    }
    let half = (app.view_h / 2).max(1) as i64;
    let page = app.view_h.saturating_sub(1).max(1) as i64;
    let cmd = app.cmd_scope();
    match &mut app.mode {
        Mode::Search => match k.code {
            KeyCode::Esc | KeyCode::Enter => app.mode = Mode::List,
            KeyCode::Backspace => {
                app.query.pop();
                app.query_changed();
            }
            KeyCode::Char('u') if ctrl => {
                app.query.clear();
                app.query_changed();
            }
            KeyCode::Char('t') if ctrl => {
                app.scope = app.scope.next();
                app.query_changed();
            }
            KeyCode::Char(ch) if !ctrl => {
                app.query.push(ch);
                app.query_changed();
            }
            KeyCode::Down | KeyCode::Up if cmd => {
                app.snippets.key(k, app.view_h);
            }
            KeyCode::Down => move_sel(app, 1),
            KeyCode::Up => move_sel(app, -1),
            _ => {}
        },
        Mode::Label { row, buf } => match k.code {
            KeyCode::Esc => app.mode = Mode::List,
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char('u') if ctrl => buf.clear(),
            KeyCode::Char(ch) if !ctrl => buf.push(ch),
            KeyCode::Enter => {
                let ls: Vec<String> = buf.split_whitespace().map(String::from).collect();
                let r = row.clone();
                app.mode = Mode::List;
                app.status = match crate::set_labels(c, &r, &ls) {
                    Ok(()) => {
                        let shown: Vec<String> = ls
                            .iter()
                            .filter_map(|l| db::clean_label(l))
                            .map(|l| format!("#{l}"))
                            .collect();
                        if shown.is_empty() {
                            format!("\"{}\" has no labels now", r.display_title())
                        } else {
                            format!("\"{}\" {}", r.display_title(), shown.join(" "))
                        }
                    }
                    Err(e) => format!("not changed: {e:#}"),
                };
                app.reload = Some(true);
            }
            _ => {}
        },
        Mode::Jump { buf } => match k.code {
            KeyCode::Esc => app.mode = Mode::List,
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char(ch)
                if !ctrl && (ch.is_ascii_digit() || ch == '/' || ch == '.' || ch == '-') =>
            {
                buf.push(ch)
            }
            KeyCode::Enter => {
                let typed = buf.clone();
                app.mode = Mode::List;
                match parse_day(&typed, chrono::Local::now().date_naive()) {
                    Some(d) => jump_to_day(app, d),
                    None => {
                        app.status =
                            format!("\"{typed}\" is not a date: type 01/12/2026, 01/12 or 1")
                    }
                }
            }
            _ => {}
        },
        Mode::Confirm { row, why } => match k.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                return Ok(Some(Outcome::AutoContinue(row.clone(), why.clone())));
            }
            _ => {
                app.status = "not continued (m: pick a machine and folder yourself)".into();
                app.mode = Mode::List;
            }
        },
        Mode::Ask { buf } => {
            match k.code {
                KeyCode::Esc => app.mode = Mode::List,
                KeyCode::Backspace => {
                    buf.pop();
                }
                KeyCode::Char('u') if ctrl => buf.clear(),
                KeyCode::Char(ch) if !ctrl => buf.push(ch),
                KeyCode::Enter => {
                    let q = buf.trim().to_string();
                    if q.is_empty() {
                        app.mode = Mode::List;
                        return Ok(None);
                    }
                    let (tx, rx) = mpsc::channel();
                    let db = app.db_path.clone();
                    let q2 = q.clone();
                    std::thread::spawn(move || {
                        let r = db::open(&db)
                            .and_then(|c| ask::ask(&c, &q2))
                            .map(|a| ask::lines(&a))
                            .map_err(|e| format!("{e:#}"));
                        let _ = tx.send(r);
                    });
                    app.ask_busy = Some(rx);
                    app.mode = Mode::Answer {
                    question: q,
                    page: Page { lines: vec![Line::from("asking Claude (sonnet) about the best matching chats… (10-60 s)").dim()], scroll: 0 },
                };
                }
                _ => {}
            }
        }
        Mode::Answer { page, .. } => match k.code {
            KeyCode::Char('q') | KeyCode::Esc => app.mode = Mode::List,
            KeyCode::Char('a') => app.mode = Mode::Ask { buf: String::new() },
            _ => page_key(page, k, app.view_h),
        },
        Mode::Rename { row, buf } => match k.code {
            KeyCode::Esc => {
                app.status = "rename cancelled".into();
                app.mode = Mode::List;
            }
            KeyCode::Enter => {
                app.status = match crate::set_title(c, row, buf) {
                    Err(e) => format!("not renamed: {e:#}"),
                    Ok(()) if buf.trim().is_empty() => "back to the automatic title".into(),
                    Ok(()) => format!("renamed to \"{}\"", buf.trim()),
                };
                app.mode = Mode::List;
                app.reload = Some(true);
            }
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char('u') if ctrl => buf.clear(),
            KeyCode::Char(ch) if !ctrl => buf.push(ch),
            _ => {}
        },
        Mode::Move { row, stage, buf } => match k.code {
            KeyCode::Esc => {
                app.status = "not moved".into();
                app.mode = Mode::List;
            }
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char('u') if ctrl => buf.clear(),
            KeyCode::Char(ch) if !ctrl => buf.push(ch),
            KeyCode::Enter => match stage {
                MoveStage::Machine => {
                    let to = buf.trim().to_string();
                    if to.is_empty() {
                        app.mode = Mode::List;
                        return Ok(None);
                    }
                    // default folder: the chat's own, unless we know it is gone there
                    let gone = to == row.machine && row.folder_missing();
                    *buf = if gone || row.project.is_empty() {
                        "~".into()
                    } else {
                        row.project.clone()
                    };
                    *stage = MoveStage::Dir { to };
                }
                MoveStage::Dir { to } => {
                    let d = buf.trim();
                    // unchanged default = "its own folder if it exists there, else home"
                    let dir = (d != row.project).then(|| {
                        if d.is_empty() {
                            "~".to_string()
                        } else {
                            d.to_string()
                        }
                    });
                    return Ok(Some(Outcome::Move(row.clone(), to.clone(), dir)));
                }
            },
            _ => {}
        },
        Mode::List if cmd => {
            app.status.clear();
            match k.code {
                KeyCode::Char('q') => return Ok(Some(Outcome::Quit)),
                KeyCode::Esc if !app.query.is_empty() => {
                    app.query.clear();
                    app.reload = Some(false);
                }
                KeyCode::Esc | KeyCode::Char('/') => {
                    app.scope = Scope::All;
                    app.query = app.parsed().words.join(" ");
                    if k.code == KeyCode::Char('/') {
                        app.mode = Mode::Search;
                    }
                    app.reload = Some(false);
                }
                KeyCode::Char('t') if ctrl => {
                    app.scope = app.scope.next();
                    app.reload = Some(false);
                }
                KeyCode::Char('c') => app.mode = Mode::Search,
                KeyCode::Enter | KeyCode::Char('y') => {
                    if let Some(s) = app.snips.get(app.snippets.sel) {
                        app.status = match snippets::copy(&s.cmd) {
                            Ok(how) => {
                                format!("copied with {how}: {}", s.cmd.lines().next().unwrap_or(""))
                            }
                            Err(e) => format!("could not copy: {e:#}"),
                        };
                    }
                }
                KeyCode::Char('o') => {
                    if let Some(id) = app.snips.get(app.snippets.sel).map(|s| s.session) {
                        open_chat(c, app, id)?;
                    }
                }
                _ => {
                    app.snippets.key(k, app.view_h);
                }
            }
        }
        Mode::List => {
            app.status.clear();
            match k.code {
                KeyCode::Char('q') => return Ok(Some(Outcome::Quit)),
                KeyCode::Esc if !app.query.is_empty() => {
                    app.query.clear();
                    app.reload = Some(false);
                }
                KeyCode::Char('t') if ctrl => {
                    app.scope = app.scope.next();
                    app.reload = Some(false);
                }
                KeyCode::Esc => return Ok(Some(Outcome::Quit)),
                KeyCode::Char('/') => {
                    if app.scope != Scope::All {
                        app.scope = Scope::All;
                        app.query_changed();
                    }
                    app.mode = Mode::Search;
                }
                KeyCode::Char('t') => {
                    if app.scope != Scope::Title {
                        app.scope = Scope::Title;
                        app.query_changed();
                    }
                    app.mode = Mode::Search;
                }
                KeyCode::Char('a') => app.mode = Mode::Ask { buf: String::new() },
                KeyCode::Char('e') => {
                    if let Some(r) = selected(app) {
                        app.status = match export_chat(c, &r) {
                            Ok(p) => format!("exported to {p}"),
                            Err(e) => format!("not exported: {e:#}"),
                        };
                    }
                }
                KeyCode::Char('j') | KeyCode::Down => move_sel(app, 1),
                KeyCode::Char('k') | KeyCode::Up => move_sel(app, -1),
                KeyCode::Char('d') if ctrl => move_sel(app, half),
                KeyCode::Char('u') if ctrl => move_sel(app, -half),
                KeyCode::PageDown => move_sel(app, page),
                KeyCode::PageUp => move_sel(app, -page),
                KeyCode::Char('g') | KeyCode::Home => move_sel(app, i64::MIN / 2),
                KeyCode::Char('G') | KeyCode::End => move_sel(app, i64::MAX / 2),
                KeyCode::Char('h') => {
                    if let Some(r) = selected(app) {
                        let hide = !(app.show_hidden && is_hidden(c, r.id));
                        let verb = if hide { "hid" } else { "unhid" };
                        app.status = match crate::set_hidden(c, &r, hide) {
                            Ok(()) => format!("{verb} \"{}\"", r.display_title()),
                            Err(e) => format!("not changed: {e:#}"),
                        };
                        app.reload = Some(true);
                    }
                }
                KeyCode::Char('H') => {
                    app.show_hidden = !app.show_hidden;
                    app.reload = Some(false);
                }
                KeyCode::Char('S') => {
                    app.show_helpers = !app.show_helpers;
                    app.status = if app.show_helpers {
                        "showing helper chats (subagents and forks an agent started itself)".into()
                    } else {
                        "helper chats hidden".into()
                    };
                    app.reload = Some(false);
                }
                KeyCode::Char('T') => {
                    app.show_tokens = !app.show_tokens;
                    app.rebuild_items();
                }
                KeyCode::Char('p') => {
                    if let Some(r) = selected(app) {
                        let pin = !r.pinned;
                        app.status = match crate::set_pinned(c, &r, pin) {
                            Ok(()) => format!(
                                "{} \"{}\"",
                                if pin { "pinned" } else { "unpinned" },
                                r.display_title()
                            ),
                            Err(e) => format!("not changed: {e:#}"),
                        };
                        app.reload = Some(true);
                    }
                }
                KeyCode::Char('i') => app.info = selected(app),
                KeyCode::Char('X') => {
                    if let Some(r) = selected(app) {
                        return Ok(Some(Outcome::Scrub(Box::new(r), app.place())));
                    }
                }
                KeyCode::Char('R') => start_sync(app),
                KeyCode::Char('d') => app.mode = Mode::Jump { buf: String::new() },
                KeyCode::Char('l') => {
                    if let Some(r) = selected(app) {
                        let buf = if r.labels.is_empty() {
                            String::new()
                        } else {
                            format!("{} ", r.labels.join(" "))
                        };
                        app.mode = Mode::Label {
                            row: Box::new(r),
                            buf,
                        };
                    }
                }
                KeyCode::Char('L') => {
                    let all = db::all_labels(c);
                    app.label_filter = next_in(&all, app.label_filter.as_deref());
                    app.status = match &app.label_filter {
                        Some(l) => format!("only #{l} · L next label"),
                        None if all.is_empty() => "no labels yet: l on a chat gives it some".into(),
                        None => "all labels".into(),
                    };
                    app.reload = Some(false);
                }
                KeyCode::Char('o') => {
                    app.sort = app.sort.next();
                    app.status = format!("sorted {}", app.sort.label());
                    let keep = selected(app).map(|r| r.id);
                    app.rebuild_items();
                    app.sel = keep
                        .and_then(|id| app.rows.iter().position(|r| r.id == id))
                        .or((!app.rows.is_empty()).then_some(0));
                    app.offset = 0;
                }
                KeyCode::Char('v') => {
                    app.preview_on = !app.preview_on;
                    let v = if app.preview_on { "on" } else { "off" };
                    app.status = match resume::set_config("preview", v) {
                        Ok(()) => format!(
                            "preview {v}{}",
                            if app.preview_on {
                                " (shows in windows 150+ columns wide)"
                            } else {
                                ""
                            }
                        ),
                        Err(e) => format!("preview {v} (not saved: {e})"),
                    };
                    // the list gets the width back (or gives it up)
                    app.list_w = 0;
                }
                KeyCode::Char('f') => {
                    let mut ms = app.known_machines.clone();
                    if ms.is_empty() {
                        ms = app.rows.iter().map(|r| r.machine.clone()).collect();
                        ms.sort();
                        ms.dedup();
                    }
                    app.machine_filter = next_in(&ms, app.machine_filter.as_deref());
                    app.status = match &app.machine_filter {
                        Some(m) => format!("only {m} · f next machine"),
                        None => "all machines".into(),
                    };
                    app.reload = Some(false);
                }
                KeyCode::Char('F') => {
                    let ts: Vec<String> = ["claude", "codex", "cursor"].map(String::from).to_vec();
                    app.tool_filter = next_in(&ts, app.tool_filter.as_deref());
                    app.status = match &app.tool_filter {
                        Some(t) => format!("only {t} · F next tool"),
                        None => "all tools".into(),
                    };
                    app.reload = Some(false);
                }
                KeyCode::Char('n') => {
                    if let Some(r) = selected(app) {
                        let buf = r.display_title().to_string();
                        app.mode = Mode::Rename {
                            row: Box::new(r),
                            buf,
                        };
                    }
                }
                KeyCode::Char('m') => {
                    if let Some(r) = selected(app) {
                        start_move(app, r);
                    }
                }
                KeyCode::Char('r') => {
                    if let Some(r) = selected(app) {
                        return Ok(try_resume(app, r));
                    }
                }
                KeyCode::Enter => {
                    if let Some(r) = selected(app) {
                        let msgs = db::messages(c, r.id)?;
                        let goto_msg = first_hit(&msgs, &app.parsed().words.join(" "));
                        app.mode = Mode::Reader(Box::new(Reader {
                            row: r,
                            msgs,
                            expand: false,
                            scroll: 0,
                            goto_msg,
                            cache: None,
                        }));
                    }
                }
                _ => {}
            }
        }
        Mode::Reader(r) => match k.code {
            KeyCode::Char('q') | KeyCode::Esc => {
                app.status.clear();
                app.mode = Mode::List;
            }
            KeyCode::Char('j') | KeyCode::Down => scroll_by(r, 1, app.view_h),
            KeyCode::Char('k') | KeyCode::Up => scroll_by(r, -1, app.view_h),
            KeyCode::Char('d') if ctrl => scroll_by(r, half, app.view_h),
            KeyCode::Char('u') if ctrl => scroll_by(r, -half, app.view_h),
            KeyCode::PageDown | KeyCode::Char(' ') => scroll_by(r, page, app.view_h),
            KeyCode::PageUp | KeyCode::Char('b') => scroll_by(r, -page, app.view_h),
            KeyCode::Char('g') | KeyCode::Home => r.scroll = 0,
            KeyCode::Char('G') | KeyCode::End => r.scroll = usize::MAX, // clamped when drawn
            KeyCode::Char('t') => {
                // stay on the same message when folding/unfolding
                r.goto_msg = r.cache.as_ref().map(|w| msg_at(&w.msg_start, r.scroll));
                r.expand = !r.expand;
            }
            KeyCode::Char('r') => {
                let row = r.row.clone();
                return Ok(try_resume(app, row));
            }
            KeyCode::Char('m') => {
                let row = r.row.clone();
                start_move(app, row);
            }
            KeyCode::Char('e') => {
                let row = r.row.clone();
                app.status = match export_chat(c, &row) {
                    Ok(p) => format!("exported to {p}"),
                    Err(e) => format!("not exported: {e:#}"),
                };
            }
            _ => {}
        },
    }
    Ok(None)
}

fn is_hidden(c: &Connection, id: i64) -> bool {
    c.query_row("SELECT hidden FROM sessions WHERE id=?1", [id], |r| {
        r.get::<_, i64>(0)
    })
    .map(|h| h != 0)
    .unwrap_or(false)
}

fn scroll_by(r: &mut Reader, d: i64, view_h: usize) {
    let max = r
        .cache
        .as_ref()
        .map(|w| w.lines.len().saturating_sub(view_h))
        .unwrap_or(0);
    r.scroll = (r.scroll.min(max) as i64 + d).clamp(0, max as i64) as usize;
}

/// Index of the message shown at line `line`.
fn msg_at(starts: &[usize], line: usize) -> usize {
    starts.partition_point(|&s| s <= line).saturating_sub(1)
}

fn refresh(c: &Connection, app: &mut App, keep_sel: bool) {
    if app.cmd_scope() {
        app.searcher.generation += 1;
        app.searcher.changed = None;
        app.searcher.busy = false;
        load_snippets(c, app);
        return;
    }
    let prev = app.sel.unwrap_or(0);
    // this replaces any search still waiting or running
    app.searcher.generation += 1;
    app.searcher.changed = None;
    app.searcher.busy = false;
    app.rows = db::sessions_q(c, &app.parsed(), app.filter()).unwrap_or_default();
    app.rebuild_items();
    let sel = if keep_sel {
        prev.min(app.rows.len().saturating_sub(1))
    } else {
        0
    };
    app.sel = (!app.rows.is_empty()).then_some(sel);
    if !keep_sel {
        app.offset = 0;
    }
}

fn selected(app: &App) -> Option<SessionRow> {
    app.sel.and_then(|i| app.rows.get(i)).cloned()
}

fn move_sel(app: &mut App, d: i64) {
    if app.rows.is_empty() {
        return;
    }
    let i = (app.sel.unwrap_or(0) as i64).saturating_add(d);
    app.sel = Some(i.clamp(0, app.rows.len() as i64 - 1) as usize);
}

/// A typed day: "01/12/2026", "1/12" (this year) or "1" (this month); dots and dashes work too.
fn parse_day(s: &str, today: chrono::NaiveDate) -> Option<chrono::NaiveDate> {
    use chrono::Datelike;
    let p: Vec<&str> = s.split(['/', '.', '-']).filter(|x| !x.is_empty()).collect();
    let n = |x: &str| x.parse::<u32>().ok();
    let (d, m, y) = match p.as_slice() {
        [d] => (n(d)?, today.month(), today.year()),
        [d, m] => (n(d)?, n(m)?, today.year()),
        [d, m, y] => {
            let y = n(y)? as i32;
            (n(d)?, n(m)?, if y < 100 { 2000 + y } else { y })
        }
        _ => return None,
    };
    chrono::NaiveDate::from_ymd_opt(y, m, d)
}

/// Select the first chat of that day (or the nearest one in the list's order).
fn jump_to_day(app: &mut App, d: chrono::NaiveDate) {
    let label = d.format("%d/%m/%Y");
    let day = |r: &SessionRow| when::day(&r.ended);
    let hit = match app.sort {
        Sort::Newest => app
            .rows
            .iter()
            .position(|r| !r.pinned && day(r).is_some_and(|x| x <= d)),
        Sort::Oldest => app
            .rows
            .iter()
            .position(|r| !r.pinned && day(r).is_some_and(|x| x >= d)),
        Sort::Messages => app.rows.iter().position(|r| day(r) == Some(d)),
    };
    match hit {
        Some(i) => {
            let exact = app.rows.get(i).and_then(day) == Some(d);
            app.sel = Some(i);
            app.offset = i.saturating_sub(1);
            app.status = if exact {
                format!("{label}")
            } else {
                format!("no chats on {label}: the nearest day instead")
            };
        }
        None => app.status = format!("no chats on or near {label}"),
    }
}

/// R: run chat-sync on the primary in the background (the same run as its timer), then open the
/// fresh index. The list stays usable meanwhile.
fn start_sync(app: &mut App) {
    if app.sync_busy.is_some() {
        app.status = "already syncing…".into();
        return;
    }
    let primary = app.replica.clone().unwrap_or_else(resume::this_machine);
    let (tx, rx) = mpsc::channel();
    let p = primary.clone();
    std::thread::spawn(move || {
        const SYNC: &str = r#"export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/run/user/$(id -u)}"
if systemctl --user cat chat-sync.service >/dev/null 2>&1; then systemctl --user start chat-sync.service
elif [ -x "$HOME/.local/bin/chat-sync" ]; then "$HOME/.local/bin/chat-sync" >/dev/null 2>&1
else echo "no chat-sync there" >&2; exit 3; fi"#;
        let r = match carry::sh_on(&p, SYNC, Vec::new(), Duration::from_secs(900)) {
            Ok(o) if o.code == 0 => Ok(()),
            Ok(o) if o.code == 3 => Err(format!("{p} has no chat-sync")),
            Ok(_) => Err(format!(
                "a machine was skipped or failed (on {p}: journalctl --user -u chat-sync)"
            )),
            Err(e) => Err(format!("{p} not reached: {e:#}")),
        };
        let _ = tx.send(r);
    });
    app.sync_busy = Some(rx);
    app.status = format!("syncing on {primary}… (the list stays usable; it reloads when done)");
}

/// "synced 4 min ago" for the list title.
fn synced_label(at: Option<&str>) -> String {
    let Some(t) = at.and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok()) else {
        return String::new();
    };
    let mins = (chrono::Utc::now() - t.with_timezone(&chrono::Utc))
        .num_minutes()
        .max(0);
    match mins {
        0 => " · synced just now".into(),
        1..=59 => format!(" · synced {mins} min ago"),
        60..=1439 => format!(" · synced {} h ago", mins / 60),
        _ => format!(
            " · synced {}",
            t.with_timezone(&chrono::Local).format("%d/%m/%Y %H:%M")
        ),
    }
}

/// The first message containing the first search word.
fn first_hit(msgs: &[MsgRow], q: &str) -> Option<usize> {
    let w = q
        .split_whitespace()
        .next()?
        .trim_end_matches('*')
        .to_lowercase();
    msgs.iter().position(|m| m.text.to_lowercase().contains(&w))
}

/// Keep the selected row on screen; returns the range of rows to draw.
/// When the selection leaves the screen, the list jumps so that it lands in the middle (instead of
/// moving one row per key): over SSH a one-row scroll repaints the whole screen on every key,
/// a jump only every half page.
fn visible(items: &[ListItem], sel: usize, offset: &mut usize, h: usize) -> std::ops::Range<usize> {
    visible_by(items.len(), |i| items[i].height().max(1), sel, offset, h)
}

/// `visible` for rows of any height (the chat list adds a day line to some rows).
fn visible_by(
    len: usize,
    height: impl Fn(usize) -> usize,
    sel: usize,
    offset: &mut usize,
    h: usize,
) -> std::ops::Range<usize> {
    let h = h.max(1);
    let height = &height;
    let fits = |off: usize| sel >= off && (off..=sel).map(height).sum::<usize>() <= h;
    if !fits(*offset) {
        let mut off = sel;
        let mut used = height(sel);
        while off > 0 && used + height(off - 1) <= h.div_ceil(2) {
            off -= 1;
            used += height(off);
        }
        // don't leave empty space below the last row
        let mut max_off = len.saturating_sub(1);
        let mut tail = height(max_off);
        while max_off > 0 && tail + height(max_off - 1) <= h {
            max_off -= 1;
            tail += height(max_off);
        }
        *offset = off.min(max_off);
        while !fits(*offset) && *offset < sel {
            *offset += 1;
        }
    }
    let mut end = *offset;
    let mut used = 0;
    while end < len && used + height(end) <= h {
        used += height(end);
        end += 1;
    }
    *offset..end.max((*offset + 1).min(len))
}

fn draw_pick(f: &mut Frame, area: Rect, p: &mut Pick, title: Line<'static>, empty: &'static str) {
    let h = area.height.saturating_sub(2) as usize;
    let mut state = ListState::default();
    let shown: Vec<ListItem> = if p.items.is_empty() {
        vec![ListItem::new(Line::from(format!(" {empty}")).dim())]
    } else {
        let range = visible(&p.items, p.sel, &mut p.offset, h);
        state.select(Some(p.sel - range.start));
        p.items[range].to_vec()
    };
    let list = List::new(shown)
        .block(bordered(title))
        .highlight_style(
            Style::new()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▌");
    f.render_stateful_widget(list, area, &mut state);
}

fn tab_bar(active: Tab, right: String, alarms: i64) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (i, (t, name)) in TABS.iter().enumerate() {
        let label = format!(" {} {name} ", i + 1);
        spans.push(if *t == group(active) {
            Span::styled(
                label,
                Style::new().fg(BASE).bg(MAUVE).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(label, Style::new().fg(MUTED))
        });
        spans.push(Span::raw(" "));
    }
    if alarms > 0 {
        spans.push(Span::styled(
            format!(
                " ⚠ {alarms} secret alarm{} (2 Inbox) ",
                if alarms == 1 { "" } else { "s" }
            ),
            Style::new().fg(Color::White).bg(Color::Red).bold(),
        ));
        spans.push(Span::raw(" "));
    }
    spans.push(Span::styled(right, Style::new().fg(MUTED)));
    Line::from(spans)
}

fn bordered(title: Line<'static>) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(MUTED))
        .title(title)
}

fn draw(f: &mut Frame, app: &mut App) {
    let [top, main, bar] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .areas(f.area());
    app.view_h = main.height.saturating_sub(2).max(1) as usize;
    let right = match app.tab {
        Tab::Machines if app.machines_busy.is_some() => "checking machines…".to_string(),
        Tab::Inbox if app.todos_busy.is_some() => "looking for follow-ups…".to_string(),
        _ => String::new(),
    };
    f.render_widget(tab_bar(app.tab, right, app.alarm_count), top);
    let hints = app.hints;
    match app.tab {
        Tab::Stats => {
            draw_page(
                f,
                main,
                &mut app.stats,
                views_title(Tab::Stats, "tokens from the chat files"),
            );
            bar_text(
                f,
                bar,
                &app.status,
                " ? help · ←/→ views · j/k scroll · R re-read · Tab/1-3 tabs · Esc back · q quit",
                hints,
            );
        }
        Tab::Machines => {
            draw_page(
                f,
                main,
                &mut app.machines,
                views_title(Tab::Machines, "agent CLIs on each machine"),
            );
            bar_text(
                f,
                bar,
                &app.status,
                " ? help · ←/→ views · R check again · j/k scroll · Tab/1-3 tabs · Esc back · q quit",
                hints,
            );
        }
        Tab::Timeline => {
            let title = views_title(
                Tab::Timeline,
                &format!("{} days · Enter: that day's chats", app.days.len()),
            );
            draw_pick(f, main, &mut app.timeline, title, "no days yet");
            bar_text(
                f,
                bar,
                &app.status,
                " ? help · ←/→ views · j/k day · Enter that day's chats · R re-read · Esc back · q quit",
                hints,
            );
        }
        Tab::Inbox => {
            let n_alarm = app
                .inbox_items
                .iter()
                .filter(|i| matches!(i, InboxItem::Alarm(_)))
                .count();
            let title = format!(
                " Inbox · {} secret alarms · {} ideas ",
                n_alarm,
                app.inbox_items.len() - n_alarm
            );
            draw_pick(
                f,
                main,
                &mut app.inbox,
                Line::from(title),
                "empty · R looks for follow-ups in the last 7 days",
            );
            bar_text(
                f,
                bar,
                &app.status,
                " ? help · a add idea to TickTick · x dismiss / acknowledge · Enter open chat · R find ideas · Esc back · q quit",
                hints,
            );
        }
        Tab::Chats => draw_chats(f, main, bar, app),
    }
    if let Some(r) = &app.info {
        draw_info(f, r);
    }
    if let Some(h) = &app.help {
        h.draw(f);
    }
}

/// Preview pane from this window width on (and at most this wide).
const PREVIEW_MIN_W: u16 = 150;
const PREVIEW_MAX_W: u16 = 80;

/// The selected chat's first and last messages, for the preview pane.
struct Preview {
    id: i64,
    msgs: Vec<MsgRow>,
    /// text messages in the whole chat
    n: usize,
}

/// How many messages the preview shows from the start and from the end.
const PREVIEW_FIRST: usize = 2;
const PREVIEW_LAST: usize = 4;

/// Load the preview for the selected chat when it changed (only when the pane is shown).
fn load_preview(c: &Connection, app: &mut App) {
    if !app.wide || app.tab != Tab::Chats {
        return;
    }
    let Some(id) = app.sel.and_then(|i| app.rows.get(i)).map(|r| r.id) else {
        app.preview = None;
        return;
    };
    if app.preview.as_ref().is_some_and(|p| p.id == id) {
        return;
    }
    app.preview = db::preview_messages(c, id, PREVIEW_FIRST, PREVIEW_LAST)
        .ok()
        .map(|(msgs, n)| Preview { id, msgs, n });
}

fn draw_preview(f: &mut Frame, area: Rect, app: &App) {
    let w = area.width.saturating_sub(2).max(10) as usize;
    let h = area.height.saturating_sub(2) as usize;
    let mut lines: Vec<Line<'static>> = Vec::new();
    let sel = app.sel.and_then(|i| app.rows.get(i));
    if let (Some(p), Some(r)) = (&app.preview, sel) {
        if p.id == r.id {
            // each message: its first lines only, so the start and the end both fit
            let per_msg = (h / (PREVIEW_FIRST + PREVIEW_LAST)).clamp(3, 8);
            for (i, m) in p.msgs.iter().enumerate() {
                if i == PREVIEW_FIRST && p.n > PREVIEW_FIRST + PREVIEW_LAST {
                    let skipped = p.n - PREVIEW_FIRST - PREVIEW_LAST;
                    lines.push(
                        Line::from(Span::styled(
                            format!("  ⋯ {skipped} more messages ⋯"),
                            Style::new().fg(Color::DarkGray),
                        ))
                        .alignment(Alignment::Center),
                    );
                    lines.push(Line::default());
                }
                let mut ml = Vec::new();
                for segs in msg_segments(m, false) {
                    wrap_line(&segs, w, &mut ml);
                }
                if ml.len() > per_msg {
                    ml.truncate(per_msg);
                    ml.push(Line::from(Span::styled(
                        "  …",
                        Style::new().fg(Color::DarkGray),
                    )));
                }
                lines.extend(ml);
                lines.push(Line::default());
            }
        }
    }
    if lines.is_empty() {
        lines.push(Line::from(" (no messages)").dim());
    }
    // too long: keep the start and the end, drop the middle
    if lines.len() > h && h > 4 {
        let keep_end = h / 2;
        let mut out: Vec<Line<'static>> = lines[..h - keep_end - 1].to_vec();
        out.push(Line::from(Span::styled(
            "  ⋯",
            Style::new().fg(Color::DarkGray),
        )));
        out.extend(lines[lines.len() - keep_end..].iter().cloned());
        lines = out;
    }
    f.render_widget(
        Paragraph::new(lines).block(bordered(Line::from(" preview "))),
        area,
    );
}

/// The info box (i): everything about one chat.
fn draw_info(f: &mut Frame, r: &SessionRow) {
    let area = f.area();
    let label = Style::new().fg(Color::LightBlue);
    let row = |k: &str, v: String| {
        Line::from(vec![Span::styled(format!("{k:<12}"), label), Span::raw(v)])
    };
    let span = match (
        chrono::DateTime::parse_from_rfc3339(&r.started),
        chrono::DateTime::parse_from_rfc3339(&r.ended),
    ) {
        (Ok(a), Ok(b)) => {
            let m = (b - a).num_minutes().max(0);
            if m >= 60 * 24 {
                format!("{}d {}h", m / 1440, m % 1440 / 60)
            } else {
                format!("{}h {:02}m", m / 60, m % 60)
            }
        }
        _ => "-".into(),
    };
    let mut lines = vec![
        Line::from(Span::styled(
            r.display_title().to_string(),
            Style::new().bold(),
        )),
        Line::default(),
        row("tool", r.tool.clone()),
        row("machine", r.machine.clone()),
        row(
            "folder",
            r.resolved
                .clone()
                .filter(|p| !p.is_empty())
                .unwrap_or_else(|| r.project.clone()),
        ),
        row("started", when::date_time(&r.started)),
        row("ended", when::date_time(&r.ended)),
        row("ran", span),
        row("messages", r.n_msgs.to_string()),
        row(
            "tokens",
            if r.tokens > 0 {
                stats::human(r.tokens)
            } else {
                "-".into()
            },
        ),
    ];
    if let Some((m, d)) = &r.moved {
        lines.push(row("moved to", format!("{m}:{d}")));
    }
    if let Some(o) = &r.origin {
        lines.push(row("started on", o.clone()));
    }
    if r.folder_missing() {
        lines.push(Line::from(Span::styled(
            "folder is gone on its machine",
            Style::new().fg(MISSING),
        )));
    }
    let mut flags = Vec::new();
    if r.pinned {
        flags.push("pinned");
    }
    if r.helper {
        flags.push("helper chat");
    }
    if !flags.is_empty() {
        lines.push(row("marks", flags.join(", ")));
    }
    if !r.title.is_empty() && r.title != r.display_title() {
        lines.push(row("first line", r.title.clone()));
    }
    lines.push(row("chat id", r.uid.clone()));
    lines.push(Line::default());
    lines.push(Line::from(Span::styled(
        "any key closes",
        Style::new().fg(MUTED),
    )));
    let w = area.width.saturating_sub(4).min(100);
    let h = (lines.len() as u16 + 4).min(area.height);
    let rect = Rect {
        x: area.x + area.width.saturating_sub(w) / 2,
        y: area.y + area.height.saturating_sub(h) / 2,
        width: w,
        height: h,
    };
    f.render_widget(ratatui::widgets::Clear, rect);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(MAUVE))
        .title(" info ")
        .padding(ratatui::widgets::Padding::new(2, 2, 1, 1));
    f.render_widget(
        Paragraph::new(lines)
            .wrap(ratatui::widgets::Wrap { trim: false })
            .block(block),
        rect,
    );
}

/// The item after `cur` in `list`, and after the last one: None (= all).
fn next_in(list: &[String], cur: Option<&str>) -> Option<String> {
    match cur.and_then(|c| list.iter().position(|x| x == c)) {
        None => list.first().cloned(),
        Some(i) => list.get(i + 1).cloned(),
    }
}

/// The bottom bar: a status message if there is one, else the key hints (only when switched on with `.`).
fn bar_text(f: &mut Frame, bar: Rect, status: &str, help: &'static str, hints: bool) {
    let l = if !status.is_empty() {
        Line::from(format!(" {status}")).fg(MISSING)
    } else if hints {
        Line::from(help).dim()
    } else {
        Line::default()
    };
    f.render_widget(l, bar);
}

/// Block title for a Stats view: the three views as a segmented header, then `extra`.
fn views_title(active: Tab, extra: &str) -> Line<'static> {
    let mut spans = vec![Span::raw(" ")];
    for (i, (t, name)) in STATS_VIEWS.iter().enumerate() {
        if i > 0 {
            spans.push(Span::styled("│", Style::new().fg(MUTED)));
        }
        spans.push(if *t == active {
            Span::styled(
                format!(" {name} "),
                Style::new().fg(BASE).bg(MAUVE).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(format!(" {name} "), Style::new().fg(MUTED))
        });
    }
    spans.push(Span::raw(format!(" · {extra} ")));
    Line::from(spans)
}

fn draw_page(f: &mut Frame, area: Rect, p: &mut Page, title: Line<'static>) {
    let h = area.height.saturating_sub(2) as usize;
    let max = p.lines.len().saturating_sub(h);
    p.scroll = p.scroll.min(max);
    let end = (p.scroll + h).min(p.lines.len());
    let par = Paragraph::new(p.lines[p.scroll..end].to_vec()).block(bordered(title));
    f.render_widget(par, area);
}

fn draw_chats(f: &mut Frame, main: Rect, bar: Rect, app: &mut App) {
    let view_h = app.view_h;
    let hints = app.hints;
    let cmd = app.cmd_scope();
    if let Mode::Answer { question, page } = &mut app.mode {
        let busy = if app.ask_busy.is_some() {
            " · asking…"
        } else {
            ""
        };
        let title = format!(" ask: {question}{busy} ");
        let h = main.height.saturating_sub(2) as usize;
        let w = main.width.saturating_sub(2).max(10) as usize;
        // wrap the answer to the width once per frame (it is short)
        let mut lines = Vec::new();
        for l in &page.lines {
            let segs: Vec<Seg> = l
                .spans
                .iter()
                .map(|s| (s.style, s.content.to_string()))
                .collect();
            wrap_line(&segs, w, &mut lines);
        }
        let max = lines.len().saturating_sub(h);
        page.scroll = page.scroll.min(max);
        let end = (page.scroll + h).min(lines.len());
        f.render_widget(
            Paragraph::new(lines[page.scroll..end].to_vec()).block(bordered(Line::from(title))),
            main,
        );
        bar_text(
            f,
            bar,
            &app.status,
            " j/k scroll · a ask again · Esc back · q quit (sb resume N / numbers in the list)",
            hints,
        );
        return;
    }
    match &mut app.mode {
        Mode::Reader(r) => {
            let width = main.width.saturating_sub(2);
            if r.cache
                .as_ref()
                .is_none_or(|w| w.width != width || w.expand != r.expand)
            {
                // keep the reader on the same message when the width changes
                if r.goto_msg.is_none() {
                    r.goto_msg = r.cache.as_ref().map(|w| msg_at(&w.msg_start, r.scroll));
                }
                r.cache = Some(wrap_chat(&r.msgs, r.expand, width));
            }
            let w = r.cache.as_ref().expect("built above");
            if let Some(i) = r.goto_msg.take() {
                r.scroll = w.msg_start.get(i).copied().unwrap_or(0);
            }
            let max = w.lines.len().saturating_sub(view_h);
            r.scroll = r.scroll.min(max);
            let end = (r.scroll + view_h).min(w.lines.len());
            let pct = (r.scroll * 100).checked_div(max).unwrap_or(100);
            let tokens = if r.row.tokens > 0 {
                format!(" · {} tokens", stats::human(r.row.tokens))
            } else {
                String::new()
            };
            let mut title = vec![Span::raw(format!(
                " {} · {} {} · {} messages{tokens} · {pct}% ",
                r.row.display_title(),
                r.row.tool,
                r.row.machine,
                r.msgs.len()
            ))];
            if r.row.folder_missing() {
                title.push(Span::styled(
                    format!("✗ folder gone: {} ", r.row.project),
                    Style::new().fg(MISSING),
                ));
            }
            let p =
                Paragraph::new(w.lines[r.scroll..end].to_vec()).block(bordered(Line::from(title)));
            f.render_widget(p, main);
            bar_text(
                f,
                bar,
                &app.status,
                " ? help · j/k scroll · space/b page · t tool calls · r resume · m continue on… · e export · Esc back · q quit",
                hints,
            );
        }
        _ if cmd => {
            let q = app.parsed();
            let title = if q.words.is_empty() {
                format!(
                    " commands · {} from past chats · ok first, newest first ",
                    app.snips.len()
                )
            } else {
                format!(
                    " commands with \"{}\" · {} ",
                    q.words.join(" "),
                    app.snips.len()
                )
            };
            draw_pick(
                f,
                main,
                &mut app.snippets,
                Line::from(title),
                "no commands match",
            );
            let help = match &app.mode {
                Mode::Search => search_prompt(app),
                _ if !app.status.is_empty() => Line::from(format!(" {}", app.status)).dim(),
                _ if hints => Line::from(" Enter/y copy · o open chat · c edit search · Esc clear · / search chats · ^T scope · q quit").dim(),
                _ => Line::default(),
            };
            f.render_widget(help, bar);
        }
        _ => {
            let n = app.rows.len();
            let mut extra = Vec::new();
            if app.show_hidden {
                extra.push("with hidden".to_string());
            }
            if app.show_helpers {
                extra.push("with helper chats".to_string());
            }
            if app.scope != Scope::All {
                extra.push(app.scope.label().to_string());
            }
            if let Some(m) = &app.machine_filter {
                extra.push(format!("only {m}"));
            }
            if let Some(t) = &app.tool_filter {
                extra.push(format!("only {t}"));
            }
            if let Some(l) = &app.label_filter {
                extra.push(format!("only #{l}"));
            }
            if app.sort != Sort::Newest {
                extra.push(app.sort.label().to_string());
            }
            let extra = if extra.is_empty() {
                String::new()
            } else {
                format!(" ({})", extra.join(", "))
            };
            let copy = app
                .replica
                .as_ref()
                .map(|p| format!(" · copy of {p}'s index"))
                .unwrap_or_default();
            let busy = if app.searcher.busy || app.searcher.changed.is_some() {
                " · searching…"
            } else {
                ""
            };
            let synced = if app.sync_busy.is_some() {
                " · syncing…".to_string()
            } else {
                synced_label(app.synced_at.as_deref())
            };
            let busy = format!("{synced}{busy}");
            let title = if app.query.is_empty() {
                format!(
                    " scrollback · {n} {}{extra}{copy}{busy} ",
                    if n == 1 { "chat" } else { "chats" }
                )
            } else {
                format!(
                    " \"{}\" · {n} {}{extra}{copy}{busy} ",
                    app.query,
                    if n == 1 { "chat" } else { "chats" }
                )
            };
            // what sb doctor would warn about, in a few words (sb doctor shows the details)
            let line = if app.health.is_empty() {
                Line::from(title)
            } else {
                Line::from(vec![
                    Span::raw(title),
                    Span::raw(format!("⚠ {} ", app.health.join(" · ")))
                        .fg(Color::Yellow)
                        .bold(),
                ])
            };
            let block = bordered(line);
            // a wide window: the list on the left, the selected chat's first and last messages on the right
            app.wide = app.preview_on && main.width >= PREVIEW_MIN_W;
            let (main, side) = if app.wide {
                let side_w = (main.width * 2 / 5).min(PREVIEW_MAX_W);
                let [l, r] = Layout::horizontal([Constraint::Min(0), Constraint::Length(side_w)])
                    .areas(main);
                (l, Some(r))
            } else {
                (main, None)
            };
            if let Some(side) = side {
                draw_preview(f, side, app);
            }
            // lay the rows out again when the window width changes (the title column fills it)
            let list_w = main.width.saturating_sub(3);
            if list_w != app.list_w {
                app.list_w = list_w;
                app.rebuild_items();
            }
            let mut state = ListState::default();
            let shown: Vec<ListItem> = match app.sel {
                Some(sel) if sel < app.items.len() => {
                    let days = &app.row_days;
                    let items = &app.items;
                    let height = |i: usize| {
                        items[i].height().max(1) + usize::from(days.get(i).is_some_and(|d| d.1))
                    };
                    // one line kept free: the top always says which day the first row is from
                    let range = visible_by(
                        items.len(),
                        height,
                        sel,
                        &mut app.offset,
                        view_h.saturating_sub(1),
                    );
                    let w = list_w as usize;
                    let mut shown = Vec::new();
                    for i in range {
                        if let Some((label, first)) = days.get(i) {
                            if *first || shown.is_empty() {
                                shown.push(ListItem::new(day_line(label, w)));
                            }
                        }
                        if i == sel {
                            state.select(Some(shown.len()));
                        }
                        shown.push(items[i].clone());
                    }
                    shown
                }
                _ => Vec::new(),
            };
            let list = List::new(shown)
                .block(block)
                .highlight_style(
                    Style::new()
                        .bg(Color::DarkGray)
                        .add_modifier(Modifier::BOLD),
                )
                .highlight_symbol("▌");
            f.render_stateful_widget(list, main, &mut state);
            let help = match &app.mode {
                Mode::Search => search_prompt(app),
                Mode::Move { stage: MoveStage::Machine, buf, .. } => Line::from(vec![
                    Span::raw(" continue on machine: "),
                    Span::raw(buf.clone()).bold(),
                    Span::raw("▏"),
                    Span::raw(format!("   ({}) · enter next · esc cancel", app.known_machines.join(" "))).dim(),
                ]),
                Mode::Move { stage: MoveStage::Dir { to }, buf, .. } => Line::from(vec![
                    Span::raw(format!(" folder on {to}: ")),
                    Span::raw(buf.clone()).bold(),
                    Span::raw("▏"),
                    Span::raw("   enter copy + resume (never overwrites) · esc cancel").dim(),
                ]),
                Mode::Confirm { row, why } => Line::from(vec![
                    Span::styled(format!(" {why}: "), Style::new().fg(Color::Yellow)),
                    Span::raw(format!(
                        "continue \"{}\" here ({}) in {}? ",
                        row.display_title(),
                        resume::this_machine(),
                        carry::resumed_folder(row)
                    )),
                    Span::raw("y / n").bold(),
                ]),
                Mode::Label { buf, .. } => Line::from(vec![
                    Span::raw(" labels: "),
                    Span::raw(buf.clone()).bold(),
                    Span::raw("▏"),
                    Span::raw("   words with spaces, e.g. homelab boox · enter save · empty = none · esc cancel").dim(),
                ]),
                Mode::Jump { buf } => Line::from(vec![
                    Span::raw(" jump to day: "),
                    Span::raw(buf.clone()).bold(),
                    Span::raw("▏"),
                    Span::raw("   01/12/2026 · 01/12 · 1 · enter jump · esc cancel").dim(),
                ]),
                Mode::Ask { buf } => Line::from(vec![
                    Span::raw(" ask your chats: "),
                    Span::raw(buf.clone()).bold(),
                    Span::raw("▏"),
                    Span::raw("   enter ask Claude (sonnet; masked excerpts only) · esc cancel").dim(),
                ]),
                Mode::Rename { buf, .. } => Line::from(vec![
                    Span::raw(" title: "),
                    Span::raw(buf.clone()).bold(),
                    Span::raw("▏"),
                    Span::raw("   enter save · esc cancel · empty = automatic title").dim(),
                ]),
                _ if !app.status.is_empty() => Line::from(format!(" {}", app.status)).dim(),
                _ if hints => Line::from(" ? help · / search · t titles · enter read · r resume · p pin · i info · v preview · f/F machine/tool · d day · o sort · l/L labels · R sync · X scrub · m continue on… · n rename · e export · a ask · . hints · q quit").dim(),
                _ => Line::default(),
            };
            f.render_widget(help, bar);
        }
    }
}

/// The search box (always shown while typing); the hint after it only with key hints on.
fn search_prompt(app: &App) -> Line<'static> {
    let mut spans = vec![
        Span::raw(format!(" search [{}]: ", app.parsed().scope.label())),
        Span::raw(app.query.clone()).bold(),
        Span::raw("▏"),
    ];
    if app.hints {
        spans.push(Span::raw("   ^T scope · t: title · c: chat · cmd: commands · m:machine · tool:name · enter keep · esc back").dim());
    }
    Line::from(spans)
}

/// Width of the title column in the chat list: longer titles end in "…", shorter ones are padded,
/// so the message counts after them line up.
const TITLE_W: usize = 60;

/// `s` cut or padded to exactly `w` terminal columns (wide characters counted as 2).
fn fit(s: &str, w: usize) -> String {
    let s = s.trim();
    let mut out = String::new();
    let mut used = 0;
    if s.width() <= w {
        out.push_str(s);
        used = s.width();
    } else {
        for ch in s.chars() {
            let cw = ch.width().unwrap_or(0);
            if used + cw > w.saturating_sub(1) {
                break;
            }
            out.push(ch);
            used += cw;
        }
        let trimmed = out.trim_end().to_string();
        used -= out.width() - trimmed.width();
        out = trimmed;
        out.push('…');
        used += 1;
    }
    out.push_str(&" ".repeat(w.saturating_sub(used)));
    out
}

/// What a chat row needs besides the row itself.
struct Look<'a> {
    dirs: &'a HashMap<String, String>,
    icons: bool,
    /// width of the title column (the rest of the window after the fixed columns)
    title_w: usize,
    /// width of the notes column at the right (0 = no row has notes)
    notes_w: usize,
    /// search words (lower case) to colour in the titles
    words: &'a [String],
    /// width of the time column (10 when pinned chats show their date)
    time_w: usize,
    /// every row shows its date (no day lines in this order)
    dated: bool,
    /// chats that raised a secret alarm
    alarms: &'a std::collections::HashSet<String>,
}

/// `text` as spans in `base`, with every search word in it coloured (case is ignored).
fn highlighted(text: &str, words: &[String], base: Style) -> Vec<Span<'static>> {
    let lower = text.to_lowercase();
    // only when lower-casing keeps every byte offset (true for nearly all titles)
    if words.is_empty() || lower.len() != text.len() {
        return vec![Span::styled(text.to_string(), base)];
    }
    let mut hit = vec![false; text.len()];
    for w in words {
        let mut from = 0;
        while let Some(p) = lower[from..].find(w.as_str()) {
            let a = from + p;
            hit[a..a + w.len()].iter_mut().for_each(|h| *h = true);
            from = a + w.len();
        }
    }
    let mut out = Vec::new();
    let mut start = 0;
    for (i, _) in text.char_indices().skip(1).chain([(text.len(), ' ')]) {
        if i == text.len() || hit[i] != hit[start] {
            let style = if hit[start] { HL } else { base };
            out.push(Span::styled(text[start..i].to_string(), style));
            start = i;
        }
    }
    out
}

/// The notes column is at most this wide; `i` shows a chat's details in full.
const NOTES_MAX: usize = 28;
/// Titles never get narrower than this, even in a small window.
const TITLE_MIN: usize = 20;

/// Short notes about a chat for the column at the right: where it moved, and whether it is a helper.
fn row_notes(r: &SessionRow) -> String {
    let mut n = Vec::new();
    if !r.labels.is_empty() {
        n.push(
            r.labels
                .iter()
                .map(|l| format!("#{l}"))
                .collect::<Vec<_>>()
                .join(" "),
        );
    }
    if let Some((m, d)) = &r.moved {
        n.push(format!("→ {m}:{d}"));
    }
    if let Some(o) = &r.origin {
        n.push(format!("moved {o} → {}", r.machine));
    }
    if r.helper {
        n.push("helper".to_string());
    }
    n.join(" · ")
}

/// The dim line above the first chat of each day: "── 03/12/2026 ─────" (and "── ★ pinned ──").
fn day_line(label: &str, width: usize) -> Line<'static> {
    let head = format!("  ── {label} ");
    let rest = width.saturating_sub(head.width());
    Line::from(Span::styled(
        format!("{head}{}", "─".repeat(rest)),
        Style::new().fg(Color::DarkGray),
    ))
}

/// Nerd Font folder icon (nf-fa-folder).
const FOLDER_ICON: &str = "\u{f07b}";

/// Cursor names a folder by its path with "/" turned into "-" (home-alice-work-notes-todo-cli).
/// Map such names to the real folder name, using every real path the other chats know
/// (and their parent folders): /home/alice/work/notes -> "home-alice-work-notes" -> "notes".
fn known_dirs<'a>(projects: impl Iterator<Item = &'a str>) -> HashMap<String, String> {
    let mut m = HashMap::new();
    for p in projects.filter(|p| p.starts_with('/')) {
        let mut path = p.trim_end_matches('/');
        // stop at top-level folders (/home, /Users): they would swallow the user name
        while path.matches('/').count() >= 2 {
            let enc = path
                .trim_start_matches('/')
                .replace(['/', '.', '_', ' '], "-");
            let name = path.rsplit('/').next().unwrap_or("").to_string();
            if !enc.is_empty() && !name.is_empty() {
                m.entry(enc).or_insert(name);
            }
            path = path.rsplit_once('/').map(|(a, _)| a).unwrap_or("");
        }
    }
    m
}

/// The folder name shown in the list: the last part of a real path; for Cursor's dash names the
/// real folder when a known path matches, else the part after the longest known folder, else the
/// name without "home-USER-" / "Users-USER-".
fn short_folder(project: &str, dirs: &HashMap<String, String>) -> String {
    if project.contains('/') {
        let last = project
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .unwrap_or("");
        return if last.is_empty() {
            "/".into()
        } else {
            last.into()
        };
    }
    if project.is_empty() {
        return String::new();
    }
    if let Some(name) = dirs.get(project) {
        return name.clone();
    }
    // longest known folder that is a prefix: home-alice-work-notes + "-todo-cli" -> "todo-cli"
    let best = dirs
        .keys()
        .filter(|k| {
            project.len() > k.len() + 1
                && project.starts_with(k.as_str())
                && project.as_bytes()[k.len()] == b'-'
        })
        .max_by_key(|k| k.len());
    if let Some(k) = best {
        return project[k.len() + 1..].to_string();
    }
    for home in ["home-", "Users-"] {
        if let Some(rest) = project.strip_prefix(home) {
            return match rest.split_once('-') {
                Some((_, tail)) if !tail.is_empty() => tail.to_string(),
                _ => rest.to_string(),
            };
        }
    }
    project.to_string()
}

/// Message count as text and colour: short chats dim, long ones brighter, very long ones red.
/// (Over all chats on 03/12/2026: half have under 50 messages, 90 % under 320, 97 % under 1,140.)
fn msgs_look(n: i64) -> (String, Style) {
    let style = match n {
        ..=99 => Style::new().add_modifier(Modifier::DIM),
        100..=499 => Style::new(),
        500..=1_999 => Style::new().fg(Color::Yellow),
        2_000..=9_999 => Style::new().fg(Color::LightRed),
        _ => Style::new()
            .fg(Color::LightRed)
            .add_modifier(Modifier::BOLD),
    };
    (format!("({})", stats::human(n)), style)
}

/// The thin column separator in the chat list.
fn sep() -> Span<'static> {
    Span::styled(" │ ", Style::new().fg(Color::DarkGray))
}

fn row_item(
    i: usize,
    num_w: usize,
    r: &SessionRow,
    show_tokens: bool,
    newest: bool,
    look: &Look,
    notes: &str,
) -> ListItem<'static> {
    // the date is on the day line above; the row shows the time (pinned ones: their date)
    let date = if r.pinned || look.dated {
        when::date_time(&r.ended)
            .get(..10)
            .unwrap_or("")
            .to_string()
    } else {
        when::time(&r.ended)
    };
    let tw = look.time_w;
    let date_style = if newest {
        Style::new().fg(Color::LightGreen).bold()
    } else if when::is_today(&r.ended) {
        Style::new().fg(Color::Green)
    } else {
        Style::new().dim()
    };
    let project = match r.resolved.as_deref().filter(|p| p.starts_with('/')) {
        Some(real) => short_folder(real, look.dirs),
        None => short_folder(&r.project, look.dirs),
    };
    let gap = if look.icons { " " } else { "" };
    // a red ! where the folder icon goes: this chat had a secret and isn't scrubbed yet (X)
    let secret = !r.scrubbed && look.alarms.contains(&r.uid);
    let (mark, project_style) = if secret {
        (
            Span::styled(format!("!{gap}"), Style::new().fg(Color::Red).bold()),
            Style::new().add_modifier(Modifier::DIM),
        )
    } else if r.folder_missing() {
        (
            Span::styled(format!("✗{gap}"), Style::new().fg(MISSING).bold()),
            Style::new().fg(MISSING),
        )
    } else if look.icons && !project.is_empty() {
        (
            Span::styled(format!("{FOLDER_ICON}{gap}"), Style::new().fg(Color::Blue)),
            Style::new().add_modifier(Modifier::DIM),
        )
    } else {
        (
            Span::raw(format!(" {gap}")),
            Style::new().add_modifier(Modifier::DIM),
        )
    };
    let tool_color = match r.tool.as_str() {
        "claude" => Color::LightRed,
        "codex" => Color::LightGreen,
        _ => Color::LightBlue,
    };
    let title_text = fit(r.display_title(), look.title_w);
    let title_style = if r
        .custom_title
        .as_deref()
        .is_some_and(|t| !t.trim().is_empty())
    {
        Style::new().add_modifier(Modifier::BOLD)
    } else {
        Style::new()
    };
    let title = highlighted(&title_text, look.words, title_style);
    let mut spans = vec![
        Span::raw(format!("{:>num_w$} ", i + 1)).dim(),
        if r.pinned {
            Span::styled("★ ", Style::new().fg(Color::Yellow))
        } else if newest {
            Span::styled("● ", Style::new().fg(Color::LightGreen))
        } else {
            Span::raw("  ")
        },
        Span::styled(format!("{date:<tw$}"), date_style),
        sep(),
        Span::styled(format!("{:<6} ", r.tool), Style::new().fg(tool_color)),
        Span::raw(format!("{:<5}", r.machine)).fg(Color::Cyan),
        sep(),
    ];
    if show_tokens {
        let t = if r.tokens > 0 {
            stats::human(r.tokens)
        } else if r.tool == "cursor" {
            "n/a".into()
        } else {
            "-".into()
        };
        spans.push(Span::raw(format!("{t:>7}  ")).fg(Color::Yellow));
    }
    spans.extend([mark, Span::styled(fit(&project, 18), project_style), sep()]);
    spans.extend(title);
    let (count, count_style) = msgs_look(r.n_msgs);
    spans.push(sep());
    spans.push(Span::styled(format!("{count:>7}"), count_style));
    if look.notes_w > 0 && !notes.is_empty() {
        let style = if r.helper && r.moved.is_none() && r.origin.is_none() {
            Style::new().fg(MUTED)
        } else {
            Style::new().fg(Color::Cyan).add_modifier(Modifier::DIM)
        };
        spans.push(Span::styled(
            format!("  {}", fit(notes, look.notes_w)),
            style,
        ));
    }
    let mut lines = vec![Line::from(spans)];
    if let Some(s) = &r.snippet {
        lines.push(snippet_line(s, num_w + 3));
    }
    ListItem::new(lines)
}

/// The Machines tab text.
fn machine_lines(ms: &[MachineStatus], busy: bool) -> Vec<Line<'static>> {
    let dim = Style::new().add_modifier(Modifier::DIM);
    let head = Style::new()
        .fg(Color::LightBlue)
        .add_modifier(Modifier::BOLD);
    let mut out = vec![Line::from(Span::styled(
        format!(
            "  {:<7} {:<16} {:<7} {:<30} {:<30} {:<30}",
            "machine", "tailnet", "os", "claude", "codex", "cursor-agent"
        ),
        head,
    ))];
    if ms.is_empty() {
        out.push(Line::from(Span::styled(
            if busy {
                "  checking every machine… (up to a minute)"
            } else {
                "  not checked yet: press R"
            },
            dim,
        )));
    }
    for m in ms {
        let (net, net_style) = match m.online {
            Some(true) => ("● online".to_string(), Style::new().fg(Color::LightGreen)),
            Some(false) if !m.last_seen.is_empty() => (
                format!("○ seen {}", m.last_seen.get(..10).unwrap_or("")),
                Style::new().fg(MISSING),
            ),
            Some(false) => ("○ offline".to_string(), Style::new().fg(MISSING)),
            None => ("? not found".to_string(), Style::new().fg(MUTED)),
        };
        let mut spans = vec![
            Span::raw(format!("  {:<7} ", m.machine)).fg(Color::Cyan),
            Span::styled(format!("{net:<16} "), net_style),
            Span::raw(format!(
                "{:<7} ",
                if m.os == "Darwin" { "macOS" } else { &m.os }
            )),
        ];
        for t in &m.tools {
            let (txt, kind) = machines::cell(t);
            let st = match kind {
                "ok" => Style::new().fg(Color::LightGreen),
                "warn" => Style::new().fg(Color::Yellow),
                "bad" => Style::new().fg(MISSING),
                _ => Style::new().fg(MUTED),
            };
            spans.push(Span::styled(format!("{txt:<30} "), st));
        }
        out.push(Line::from(spans));
        let mut note = Vec::new();
        if !m.node.is_empty() && !m.node.eq_ignore_ascii_case(&m.machine) {
            note.push(format!("tailnet name {}", m.node));
        }
        if !m.error.is_empty() {
            note.push(m.error.clone());
        }
        note.push(format!("checked {}", local_time(m.checked_at)));
        out.push(Line::from(Span::styled(
            format!("          {}", note.join(" · ")),
            dim,
        )));
    }
    out.push(Line::default());
    out.push(Line::from(Span::styled("  green ✓ logged in · yellow: installed but not logged in · red ✗ not installed · grey ?: unknown", dim)));
    out.push(Line::from(Span::styled(
        "  keychain locked: macOS keeps the login in the keychain, which is locked over SSH; it may well work at the Mac itself",
        dim,
    )));
    out.push(Line::from(Span::styled(
        "  checks are read-only (--version, auth/login status); only ok / not ok is kept, never any tool output",
        dim,
    )));
    if busy && !ms.is_empty() {
        out.push(Line::from(Span::styled(
            "  checking again…",
            Style::new().fg(Color::Yellow),
        )));
    }
    out
}

fn local_time(epoch: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(epoch, 0)
        .single()
        .map(|d| d.format("%d/%m/%Y %H:%M").to_string())
        .unwrap_or_default()
}

/// FTS snippet with \x01 … \x02 around the hits.
fn snippet_line(s: &str, indent: usize) -> Line<'static> {
    let mut spans = vec![Span::raw(" ".repeat(indent))];
    let flat = s.replace('\n', " ");
    for (i, part) in flat.split(['\u{1}', '\u{2}']).enumerate() {
        spans.push(if i % 2 == 1 {
            Span::styled(part.to_string(), HL)
        } else {
            Span::raw(part.to_string()).dim()
        });
    }
    Line::from(spans)
}

type Seg = (Style, String);

/// One message as unwrapped lines of styled segments.
fn msg_segments(m: &MsgRow, expand: bool) -> Vec<Vec<Seg>> {
    let time = when::time(&m.ts);
    let (label, color) = match (m.role.as_str(), m.kind.as_str()) {
        (_, "tool_call") => ("▸ tool", Color::Magenta),
        (_, "tool_result") => ("  ↳ result", Color::DarkGray),
        (_, "thinking") => ("  thinking", Color::DarkGray),
        ("user", _) => ("you", Color::LightCyan),
        _ => ("agent", Color::LightYellow),
    };
    let head = (Style::new().fg(color).bold(), format!("{label} {time} "));
    let dim = Style::new().add_modifier(Modifier::DIM);
    let folded = matches!(m.kind.as_str(), "tool_call" | "tool_result" | "thinking") && !expand;
    if folded {
        let first: String = clean(m.text.lines().next().unwrap_or(""))
            .chars()
            .take(160)
            .collect();
        let more = m.text.lines().count().saturating_sub(1);
        let mut l = vec![head, (dim, first)];
        if more > 0 {
            l.push((dim, format!("  (+{more} lines)")));
        }
        return vec![l];
    }
    let mut out = vec![vec![head]];
    out.extend(m.text.lines().map(|l| vec![(Style::default(), clean(l))]));
    out
}

/// Tabs to spaces, other control characters dropped (they would break the layout).
fn clean(s: &str) -> String {
    s.chars()
        .flat_map(|c| match c {
            '\t' => "    ".chars().collect::<Vec<_>>(),
            c if c.is_control() => vec![],
            c => vec![c],
        })
        .collect()
}

/// Lay out a whole chat at `width`: day separators, wrapped lines, a blank line between messages.
fn wrap_chat(msgs: &[MsgRow], expand: bool, width: u16) -> Wrapped {
    let mut lines = Vec::new();
    let mut msg_start = Vec::with_capacity(msgs.len());
    let mut last_day = None;
    let w = width.max(10) as usize;
    for m in msgs {
        if let Some(d) = when::day(&m.ts).filter(|d| Some(*d) != last_day) {
            let label = format!(" {} ", when::day_label(d));
            lines.push(
                Line::from(Span::raw(format!("──{label}──")).fg(Color::DarkGray))
                    .alignment(Alignment::Center),
            );
            lines.push(Line::default());
            last_day = Some(d);
        }
        msg_start.push(lines.len());
        for segs in msg_segments(m, expand) {
            wrap_line(&segs, w, &mut lines);
        }
        lines.push(Line::default());
    }
    Wrapped {
        width,
        expand,
        lines,
        msg_start,
    }
}

/// Word-wrap one styled line to `width` columns (long words are split).
fn wrap_line(segs: &[Seg], width: usize, out: &mut Vec<Line<'static>>) {
    let mut row: Vec<Seg> = Vec::new();
    let mut row_w = 0;
    fn put(row: &mut Vec<Seg>, style: Style, s: &str) {
        match row.last_mut() {
            Some((st, text)) if *st == style => text.push_str(s),
            _ => row.push((style, s.to_string())),
        }
    }
    fn flush(row: &mut Vec<Seg>, out: &mut Vec<Line<'static>>) {
        out.push(Line::from(
            row.drain(..)
                .map(|(s, t)| Span::styled(t, s))
                .collect::<Vec<_>>(),
        ));
    }
    for (style, text) in segs {
        for tok in text.split_inclusive(' ') {
            let tw = tok.width();
            if row_w + tw <= width {
                put(&mut row, *style, tok);
                row_w += tw;
            } else if tw <= width {
                flush(&mut row, out);
                let tok = if tok.trim().is_empty() { "" } else { tok };
                put(&mut row, *style, tok);
                row_w = tok.width();
            } else {
                for ch in tok.chars() {
                    let cw = ch.width().unwrap_or(0);
                    if row_w + cw > width {
                        flush(&mut row, out);
                        row_w = 0;
                    }
                    let mut b = [0u8; 4];
                    put(&mut row, *style, ch.encode_utf8(&mut b));
                    row_w += cw;
                }
            }
        }
    }
    flush(&mut row, out);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn cursor_folders_get_their_real_names() {
        let dirs = known_dirs(
            [
                "/home/alice/work/notes/monitor",
                "/Users/bob",
                "/home/alice/Downloads",
            ]
            .into_iter(),
        );
        assert_eq!(
            short_folder("home-alice-work-notes-monitor", &dirs),
            "monitor"
        );
        assert_eq!(short_folder("home-alice-work-notes", &dirs), "notes");
        assert_eq!(
            short_folder("home-alice-work-notes-todo-cli", &dirs),
            "todo-cli"
        );
        assert_eq!(short_folder("Users-bob", &dirs), "bob");
        assert_eq!(short_folder("home-alice", &dirs), "alice");
        assert_eq!(short_folder("Users-bob-src-thing", &dirs), "src-thing");
        assert_eq!(
            short_folder("/home/alice/night/20260101", &dirs),
            "20260101"
        );
        assert_eq!(short_folder("/", &dirs), "/");
        assert_eq!(short_folder("", &dirs), "");
    }

    #[test]
    fn search_words_coloured_in_titles() {
        let w = vec!["vm".to_string()];
        let spans = highlighted("QEMU VM setup with vm-su", &w, Style::new());
        let hits: Vec<String> = spans
            .iter()
            .filter(|s| s.style == HL)
            .map(|s| s.content.to_string())
            .collect();
        assert_eq!(hits, ["VM", "vm"]);
        let all: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(all, "QEMU VM setup with vm-su");
        assert_eq!(highlighted("no words", &[], Style::new()).len(), 1);
    }

    #[test]
    fn filter_keys_cycle_then_all() {
        let ms: Vec<String> = ["server", "laptop", "desk"].map(String::from).to_vec();
        assert_eq!(next_in(&ms, None).as_deref(), Some("server"));
        assert_eq!(next_in(&ms, Some("server")).as_deref(), Some("laptop"));
        assert_eq!(next_in(&ms, Some("desk")), None);
    }

    #[test]
    fn parse_day_forms() {
        let today = chrono::NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let d = |y, m, dd| chrono::NaiveDate::from_ymd_opt(y, m, dd);
        assert_eq!(parse_day("01/12/2026", today), d(2026, 12, 1));
        assert_eq!(parse_day("1/12", today), d(2026, 12, 1));
        assert_eq!(parse_day("15", today), d(2026, 12, 15));
        assert_eq!(parse_day("15.11.26", today), d(2026, 11, 15));
        assert_eq!(parse_day("31/02/2026", today), None);
        assert_eq!(parse_day("", today), None);
    }

    #[test]
    fn synced_label_forms() {
        let ago = |m: i64| (chrono::Utc::now() - chrono::Duration::minutes(m)).to_rfc3339();
        assert_eq!(synced_label(None), "");
        assert_eq!(synced_label(Some(&ago(0))), " · synced just now");
        assert_eq!(synced_label(Some(&ago(4))), " · synced 4 min ago");
        assert_eq!(synced_label(Some(&ago(150))), " · synced 2 h ago");
        assert!(synced_label(Some(&ago(3000))).contains('/'));
    }

    #[test]
    fn day_line_fills_the_width() {
        let l = day_line("03/12/2026", 60);
        assert_eq!(text(&l).width(), 60);
        assert!(text(&l).starts_with("  ── 03/12/2026"));
    }

    #[test]
    fn visible_by_counts_day_lines() {
        // rows 0 and 3 start a day: they take 2 lines
        let h = |i: usize| if i == 0 || i == 3 { 2 } else { 1 };
        let mut off = 0;
        assert_eq!(visible_by(6, h, 0, &mut off, 4), 0..3); // 2+1+1
        assert_eq!(visible_by(6, h, 5, &mut off, 4), 3..6); // 2+1+1
    }

    #[test]
    fn message_counts_short_and_coloured_by_size() {
        assert_eq!(msgs_look(97).0, "(97)");
        assert_eq!(msgs_look(10_222).0, "(10.2k)");
        assert!(msgs_look(20).1.add_modifier.contains(Modifier::DIM));
        assert_eq!(msgs_look(700).1.fg, Some(Color::Yellow));
        assert_eq!(msgs_look(13_343).1.fg, Some(Color::LightRed));
    }

    #[test]
    fn fit_pads_and_cuts_to_the_same_width() {
        assert_eq!(fit("short", 10), "short     ");
        assert_eq!(fit("a title that is too long", 10), "a title t…");
        assert_eq!(fit("a title that is too long", 10).width(), 10);
        assert_eq!(fit("中文标题很长很长", 9).width(), 9);
        assert_eq!(fit("", 4), "    ");
    }

    #[test]
    fn wraps_on_words_and_splits_long_ones() {
        let mut out = Vec::new();
        wrap_line(
            &[(Style::default(), "aaa bbb ccc dddddddddddd".into())],
            8,
            &mut out,
        );
        let got: Vec<String> = out.iter().map(text).collect();
        assert_eq!(got, ["aaa bbb ", "ccc dddd", "dddddddd"]);
        assert!(out.iter().all(|l| l.width() <= 8));
        // wide characters count as two columns
        let mut out = Vec::new();
        wrap_line(&[(Style::default(), "日本語日本語".into())], 5, &mut out);
        assert!(
            out.iter().all(|l| l.width() <= 5),
            "{:?}",
            out.iter().map(text).collect::<Vec<_>>()
        );
    }

    #[test]
    fn chat_layout_tracks_message_starts() {
        let m = |ts: &str, t: &str| MsgRow {
            role: "user".into(),
            kind: "text".into(),
            ts: ts.into(),
            text: t.into(),
        };
        let msgs = [
            m("2026-01-01T10:00:00Z", "one"),
            m("2026-01-01T10:01:00Z", "two\nlines"),
            m("2026-01-05T10:00:00Z", "x"),
        ];
        let w = wrap_chat(&msgs, false, 40);
        // separator + blank, msg0 (head, text, blank), msg1 (head, 2 lines, blank), separator + blank, msg2
        assert_eq!(w.msg_start, vec![2, 5, 11]);
        assert_eq!(msg_at(&w.msg_start, 0), 0);
        assert_eq!(msg_at(&w.msg_start, 6), 1);
        assert_eq!(msg_at(&w.msg_start, 100), 2);
    }
}

#[cfg(test)]
mod bench {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    struct Count(std::sync::Arc<std::sync::atomic::AtomicUsize>);
    impl std::io::Write for Count {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0
                .fetch_add(b.len(), std::sync::atomic::Ordering::Relaxed);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn visible_window_follows_selection() {
        let items: Vec<ListItem> = (0..10)
            .map(|i| {
                if i % 2 == 0 {
                    ListItem::new("a")
                } else {
                    ListItem::new(vec![Line::raw("b"), Line::raw("c")])
                }
            })
            .collect();
        let mut off = 0;
        assert_eq!(visible(&items, 0, &mut off, 4), 0..3); // 1+2+1
        assert_eq!(visible(&items, 2, &mut off, 4), 0..3); // still on screen: no scroll
        assert_eq!(visible(&items, 3, &mut off, 4), 3..5); // jump: row 3 near the middle
        assert_eq!(visible(&items, 4, &mut off, 4), 3..5); // no scroll again
        assert_eq!(visible(&items, 1, &mut off, 4), 1..3);
        assert_eq!(visible(&items, 9, &mut off, 4), 8..10); // no empty space at the end
        // one-line rows, 10 on screen: moving down past the bottom jumps half a page
        let ones: Vec<ListItem> = (0..100).map(|_| ListItem::new("x")).collect();
        let mut off = 0;
        assert_eq!(visible(&ones, 9, &mut off, 10), 0..10);
        assert_eq!(visible(&ones, 10, &mut off, 10), 6..16);
        for s in 11..=15 {
            assert_eq!(visible(&ones, s, &mut off, 10), 6..16);
        }
        assert_eq!(visible(&ones, 99, &mut off, 10), 90..100);
    }

    /// cargo test --release bench_draw -- --ignored --nocapture   (uses the real index)
    #[test]
    #[ignore]
    fn bench_draw() {
        let c = db::open(&db::default_db()).unwrap();
        let mut app = App::new(&c, &db::default_db()).unwrap();
        let mut term = Terminal::new(TestBackend::new(250, 60)).unwrap();
        let n = 300;
        let t = std::time::Instant::now();
        for _ in 0..n {
            move_sel(&mut app, 1);
            term.draw(|f| draw(f, &mut app)).unwrap();
        }
        println!(
            "list: {} rows, {:.3} ms/frame",
            app.rows.len(),
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        );
        app.help = Some(Help::default());
        let t = std::time::Instant::now();
        for _ in 0..n {
            app.help
                .as_mut()
                .unwrap()
                .key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
            term.draw(|f| draw(f, &mut app)).unwrap();
        }
        println!(
            "help over list: {:.3} ms/frame",
            t.elapsed().as_secs_f64() * 1000.0 / n as f64
        );
        // bytes the terminal receives per key while scrolling past the bottom of the list
        let mut app2 = App::new(&c, &db::default_db()).unwrap();
        let cnt = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let backend = ratatui::backend::CrosstermBackend::new(Count(cnt.clone()));
        let mut t2 = Terminal::with_options(
            backend,
            ratatui::TerminalOptions {
                viewport: ratatui::Viewport::Fixed(Rect::new(0, 0, 250, 60)),
            },
        )
        .unwrap();
        let load = || cnt.load(std::sync::atomic::Ordering::Relaxed);
        t2.draw(|f| draw(f, &mut app2)).unwrap();
        for _ in 0..60 {
            move_sel(&mut app2, 1);
            t2.draw(|f| draw(f, &mut app2)).unwrap();
        }
        let before = load();
        for _ in 0..100 {
            move_sel(&mut app2, 1);
            t2.draw(|f| draw(f, &mut app2)).unwrap();
        }
        println!(
            "terminal bytes per key while scrolling: {}",
            (load() - before) / 100
        );
        // search results (two lines per row)
        app2.query = "the".into();
        refresh(&c, &mut app2, false);
        t2.draw(|f| draw(f, &mut app2)).unwrap();
        let before = load();
        for _ in 0..100 {
            move_sel(&mut app2, 1);
            t2.draw(|f| draw(f, &mut app2)).unwrap();
        }
        println!(
            "terminal bytes per key while scrolling search results: {}",
            (load() - before) / 100
        );
        app2.query.clear();
        refresh(&c, &mut app2, false);
        let before = load();
        app2.help = Some(Help::default());
        t2.draw(|f| draw(f, &mut app2)).unwrap();
        let open = load() - before;
        let before = load();
        for _ in 0..30 {
            app2.help
                .as_mut()
                .unwrap()
                .key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
            t2.draw(|f| draw(f, &mut app2)).unwrap();
        }
        println!(
            "help: open {} bytes, {} bytes per j",
            open,
            (load() - before) / 30
        );
        let big: i64 = c
            .query_row(
                "SELECT id FROM sessions ORDER BY n_msgs DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let t = std::time::Instant::now();
        let msgs = db::messages(&c, big).unwrap();
        let t1 = t.elapsed();
        let w = wrap_chat(&msgs, false, 248);
        println!(
            "reader: {} msgs load {:.0} ms, wrap {:.0} ms ({} lines)",
            msgs.len(),
            t1.as_secs_f64() * 1e3,
            (t.elapsed() - t1).as_secs_f64() * 1e3,
            w.lines.len()
        );
        for q in [
            None,
            Some("hyprland"),
            Some("wd sync"),
            Some("x"),
            Some("the"),
        ] {
            let t = std::time::Instant::now();
            let rows = db::sessions(&c, q, Filter::default()).unwrap();
            println!(
                "sessions query {q:?}: {:.1} ms ({} rows)",
                t.elapsed().as_secs_f64() * 1000.0,
                rows.len()
            );
        }
        let t = std::time::Instant::now();
        let st = stats::compute(&c).unwrap();
        println!(
            "stats: {:.1} ms ({} lines)",
            t.elapsed().as_secs_f64() * 1000.0,
            stats::lines(&st).len()
        );
    }
}
