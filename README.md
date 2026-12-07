# scrollback (`sb`)

Search, read, resume and reuse your coding-agent chats (Claude Code, Codex, Cursor) from all your
machines, in one terminal UI. Everything lives in one SQLite file with full-text search; secrets
are masked before anything reaches the index, and the original chat files are never changed.

```
sb                      # the TUI (keys: ? in the TUI; q quits from any screen, Esc goes back)
sb search t:backup m:desk
sb resume               # newest chat, in its tool, on the machine it came from
sb ask "how did we fix the network card?"
sb cmd rsync            # commands agents ran, ok/failed
sb label 3 homelab      # your own labels (l / L in the TUI, label:homelab in a search)
sb scrub 3 --everywhere # mask the secrets in chat 3's files on every machine
sb scrub --all          # every chat that still holds a secret: one table, one y / n
sb doctor               # machines, versions, last sync, secrets: one screen
sb update               # build sb here and install it on every machine
```

## Install

```
brew install --cask j4y-w4lk3r/scrollback/scrollback   # macOS (arm64, x86_64)
yay -S scrollback-bin                                  # Arch Linux (AUR)
```

Or take a binary for Linux (x86_64, arm64; static) or macOS from the
[releases](https://github.com/j4y-w4lk3r/scrollback/releases), or build it (see Build).
The binary is called `scrollback`; the short name used here is an alias: `alias sb=scrollback`.

## Layout

`sb index ROOT` reads `ROOT/<machine>/<claude|codex|cursor>/…`, the layout a sync job produces by
pulling `~/.claude/projects`, `~/.codex/sessions` and `~/.cursor/projects` from every machine
(rsync over SSH works well; the archive should be append-only). Run it after each sync; only new
or changed files are read.

Settings go in `~/.config/scrollback/config` (`key = value`):

| key | default | what |
|---|---|---|
| `machine` | hostname | this machine's name, as the sync job calls it |
| `resumed_dir` | `~/sb-resumed` | where auto-continue puts chats whose folder or machine is gone |
| `export_dir` | `~/sb-exports` | where `e` in the TUI writes Markdown |
| `ticktick_list` | `Inbox` | the TickTick list for ideas and digests (via `ttcli`) |
| `source` | `~/src/scrollback` | where `sb update` builds from |
| `backup_dir` | `~/.local/share/scrollback/old-versions` | where `sb update` keeps each machine's old binary (`<machine>/<dd-mm-yyyy>/`) |

**Machines.** sb knows the machines that have chats in the index, plus the primary and the mirror;
there is no list to keep. It reaches them over the tailnet: when `tailscale status` knows a machine,
`tailscale ssh <your login>@<machine>`, else `ssh -o BatchMode=yes NAME` (key login only, never a
password). Remote exit codes travel as text, because some SSH servers (the macOS Tailscale app)
always report success. `~/.config/scrollback/hosts` can override one machine:
`name: command words` (e.g. `box: ssh -p 2222 me@box -t`).

## Tabs

1. **Chats**: numbered list (1 = newest; one row per chat even when it was synced from several
   machines: "moved A → B"), search as you type (`/` everything, `t` titles only, `c:` chat text,
   `m:machine`, `tool:codex`, `day:15/11/2026`, `label:homelab`), reader, rename, hide, pin, labels,
   resume, continue elsewhere, export, ask. `d` jumps to a day, `o` changes the order (newest,
   oldest, most messages), `R` syncs now (runs the sync job on the primary, then reloads), and the
   title shows when the chats were last collected.
2. **Inbox**: secret alarms and follow-up ideas found in chats; `a` adds an idea to TickTick.
3. **Stats**, three views switched with ←/→ (h/l):
   - **Usage**: how close you are to each plan limit, then tokens per tool and machine (5 hours,
     today, 7 days, all). See "Plan limits" below.
   - **Timeline**: per day, how much happened and in which projects; Enter lists that day's chats.
   - **Machines**: online, and whether claude / codex / cursor-agent are installed and logged in.

Shell commands agents ran (snippets) are a search scope in Chats: `cmd:words` or Ctrl-T; ok/failed,
Enter copies, `o` opens the chat. Key hints in the bottom bar are off by default; `.` toggles them
(saved as `hints = on|off` in the config). `?` lists every key.

## Plan limits

`sb limits` (and the top of Stats) shows how much of each plan limit is used and when it resets.
sb never reads, copies or refreshes a login token for this:

- **Claude**: Claude Code hands its status line the 5-hour and weekly numbers. Make sb that status
  line, in `~/.claude/settings.json`:
  `"statusLine": {"type": "command", "command": "~/.local/bin/scrollback statusline-capture"}`.
  It prints `model · 5h 23% (resets 14:00) · week 41%` and keeps only those numbers in
  `~/.local/share/scrollback/limits/claude.json`, which chat-sync collects with the chats.
- **Codex**: sb asks `codex app-server` (Codex's own login, read-only) for a live reading when
  Stats opens and in `sb stats` / `sb limits`; the Codex chat files carry readings too.
- **Cursor**: no supported way to read its plan usage, so it isn't shown.

The limits belong to the account, so the newest reading from any machine is the one shown.

## Resume and continue elsewhere

`r` / `sb resume N` runs `claude --resume`, `codex resume` or `cursor-agent --resume` in the chat's
folder on its machine. When that folder is gone or the machine is offline, sb offers to copy the
chat to this machine under `~/sb-resumed/<project>` and resume it there (one y/n, or `--yes`).
`m` / `sb move N --to MACHINE --dir FOLDER` does the same for any machine and folder. Files are
never overwritten. Cursor chats live in cursor-agent's own store and can't be moved.

## Claude-powered extras

All of these use `claude -p` with no tools, no MCP, no settings files and no saved session, and
send only text from the index (already masked):

- `sb titles` short titles for chats.
- `sb ask QUESTION` answers from the best matching messages and cites chats by number.
- `sb todos --refresh` finds follow-ups ("later", "TODO", "next step") of the last days and
  condenses them into task titles, minus what is already in TickTick. Nothing is added on its own.
- `sb digest [--date dd/mm/yyyy] [--ticktick]` what was done that day per project, tomorrow's
  tasks, and three short lines to repeat before sleep; saved under
  `~/.local/share/scrollback/digests/`. A daily timer can run it with `--ticktick` in the evening.

## Secrets

Masked before indexing: private keys, age identities (also plugin identities), GitHub, Anthropic,
OpenAI, OpenRouter, Cursor, Google, AWS, Slack, Tailscale and OpenBao/Vault tokens, JWTs, bearer
tokens, passwords in URLs, Wi-Fi PSKs and `password = …`-style assignments. The **secret alarm**
records a high-confidence secret the first time it shows up (rule, first 4 characters, length and a
fingerprint, never the value): `sb index` prints a warning, the TUI shows a red badge, `sb alarms`
lists them. The first index run only takes stock. After adding rules, `sb index --full` re-masks
the whole index.

The index is masked, but the chat files themselves still hold the secret. `sb scrub N` overwrites
each secret in chat N's files with `*` of the same length (the file keeps its size, so a tool still
writing to the chat is not disturbed; no backup is kept, since it would keep the secret).
`--everywhere` does it on every machine, `--dry-run` only counts, `--files` lists the files. In the
TUI a red `!` marks chats with a secret, and `X` counts, asks, and masks them everywhere.
`sb scrub --all` does that for every chat that still has a red `!`, with one table and one y / n.

### Personal data

The index also masks personal data: email addresses (not technical ones such as `git@github.com`
or noreply addresses), phone numbers with a country code, public IPv4 addresses (not private,
Tailscale, documentation or version numbers such as `Chrome/120.0.1.2`) and IBANs (checked with
mod 97). Your own public addresses are read from `tailscale netcheck` / `tailscale status` at start
(in memory only, never saved) and are always masked, also as IPv6. `SB_KNOWN_IPS=off` turns that off.

`sb scrub --pii` does the same in the chat files themselves, in place with `*`, on all cores:

```
sb scrub --pii --dry-run --everywhere   # count on every machine
sb scrub --pii --explain                # most common contexts per kind (digits as #, never values)
sb scrub --pii --everywhere --yes       # mask everywhere (files changed in the last 2 h are left alone)
sb scrub --pii --path DIR --min-age 0   # one folder only, e.g. a snapshot before it is copied
```

It works on bytes, so it also cleans binary files such as Cursor's databases. No backup is kept:
make one yourself first if you may want the originals back.

## Copies and failover

The machine that runs the sync is the **primary**. `sb replicate MACHINE…` pushes a read-only copy
of the index to other machines (only when it changed), so sb runs locally there; renames, hides and
moves made on a copy are sent to the primary. When the primary is unreachable, a move waits in
`~/.local/share/scrollback/pending-moves` and the primary takes it over on its next `replicate`.
`--mirror host:dir` names a mirror of the raw archive (the primary rsyncs it) from which copies
fetch chat files when the primary is down.

**Failover**: on the mirror machine, a timer can run the same sync job whenever the primary is
offline: pull the chats into the mirror, `sb --db ~/.local/share/scrollback/failover.db index
MIRROR`, and leave a marker file `~/.local/share/scrollback/ACTING-PRIMARY`. While the marker
exists, sb on that machine uses `failover.db` (a full, writable index) and hands moves to the
primary later through the pending file. When the primary is back, the job removes the marker and
the primary's next sync catches up (it pulls from the machines itself). Nothing writes into the
primary's archive.

## Health and updates

`sb doctor` checks everything on one screen: each machine (reachable, sb version), when the chats
were last collected and how the sync job's runs went (systemd's `chat-sync` user service on the
primary), open secret alarms, chats still holding a secret, and the index.
The list shows the short version in its title bar (yellow `⚠ chat-sync failed`, `⚠ laptop has
sb 0.6.6`, …), checked in the background whenever the list opens. The list also reloads by itself,
keeping the search, order and selected chat, when a new copy of the index arrives.

`sb update` (where the source is) builds sb, then installs it on every machine: a copy of the binary
where the system matches (`uname -sm`), a build from a git bundle elsewhere (e.g. a Mac). Each
machine's old binary is kept first, and the new one only replaces it after it ran there.
`--dry-run` shows what would change; naming machines limits it to them. The source must be
committed, so every machine gets the same commit.

## Build

```
cargo build --release   # Rust 2024; SQLite is bundled
```

## License

MIT, see [LICENSE](LICENSE).
