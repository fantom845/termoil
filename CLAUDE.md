# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Build & Run

```bash
cargo build           # dev build
cargo run             # run termoil
cargo build --release # release binary at target/release/termoil
```

```bash
cargo test                                                             # unit tests
cargo test --release --test stress -- --ignored --test-threads=1      # stress gate (S1 throughput, S3 churn, S4 detection, S5 attach, S6 persistence, S7 pane environment, S8 hooks, setup and restore, S9 new-pane dialog, worktrees, slow client, 16-pane idle cost)
```

Stress knobs: `STRESS_SECS` (S1 duration, default 20), `STRESS_CYCLES` (S3 cycles, default 100), `STRESS_FLOOD_PANES` (S1 flooding panes, default 8), `STRESS_PROFILE=ci` (3x latency limits and 3x the S9 idle CPU limit for shared CI runners). Set `TERMOIL_METRICS=<path>` to make termoil write `frame_us`, `echo_us` and `attention` lines to that file. Every release must pass the stress gate before it is tagged.

Releases use cargo-dist. Pushing a `vX.Y.Z` tag runs `.github/workflows/release.yml`, which builds macOS and Linux (arm64, x86_64) archives, the shell installer and the Homebrew formula, and pushes the formula to `fantom845/homebrew-tap` with the `HOMEBREW_TAP_TOKEN` secret. `release.yml` is generated: change `dist-workspace.toml`, then run `dist generate`.

## Architecture

termoil is a terminal multiplexer/dashboard for monitoring multiple AI coding agents. It spawns shell subprocesses via PTY, emulates their terminal output, and alerts when agents need user input.

A background server (`termoil server`, started by the first `termoil`) owns the panes. `termoil` is a thin client: it puts the terminal in raw mode and relays bytes over a Unix socket. Panes keep running when the client leaves or dies.

**Data flow:**
```
Client:    stdin raw bytes → Input frames → server;  Output frames → stdout
Grid:      PTY read thread → mpsc channel → vt100 parser → ratatui frame buffer → Output frames
Attached:  PTY read thread → mpsc channel → raw bytes in Output frames (and the vt100 parser)
           Input bytes → PTY master fd (Ctrl+Space detaches)
Hooks:     agent hook → termoil notify → Notify frame → agent::apply() → pane state → attention flag
Detection: byte scanner (BEL, OSC 9/99/777) + output streak (finished turns) + watchdog regex near cursor → attention flag
```

### src/main.rs
Entry point and `App`: panes, selection, attention flags, confirmations, rename buffer, the new-pane dialog, a queue of yes/no questions (run a worktree setup script, remove a clean worktree), the waiting filter, help, tick counter. `main()` runs the client (no subcommand), `kill`, `status`, `setup`, `doctor`, `stats`, the hidden `notify` (called by hooks) or the hidden `server`. `pump()` reaps each pane by PID, unhooks a pane when its shell is back in the foreground, and skips the watchdog on hooked Claude Code panes. `g` attaches to the first pane in the attention queue. `n` opens the dialog; `submit()` creates a worktree on a worker thread and `finish_launches()` starts the pane when it is ready. `launch()` starts a shell and types the agent command into it, so the pane falls back to a shell when the agent exits. The watchdog result is cached per pane by output generation and size. After the pane set or the terminal size changes, panes are resized once the layout has been stable for 300 ms, and never while a pane is attached. `pump()` drains PTY output and computes attention, `notify()` writes an OSC 9 notification for newly flagged panes, `handle_key()`/`handle_mouse()` return an `Action`. `q` leaves, `Q`, `x` and `r` need a second press while panes run. Max 16 panes. A client or `termoil kill` started inside a pane (`TERMOIL_PANE` set) refuses to run.

### src/server.rs
One loop per tick: `pump()`, then draw the grid only when input, output, a hook event or the visible pane set changed, or every 15 ticks for clocks and the pulse; draw with ratatui into an in-memory `Output` (`Viewport::Fixed` at the client's size, never a tty query) or mirror the attached pane, then send the bytes as Output frames. It polls the listener and the client socket with 4 ms (attached), 16 ms (grid) or 50 ms (no client) timeouts. Grid input goes through `InputParser`; attached input goes through `attach::split_input()`. One client at a time: a new client replaces the old one. New panes start in the latest client's working directory; restart keeps a pane's own directory. New connections wait in a pending list and are read without blocking; `Notify` and `Status` are one-shot frames. A failed socket option on one connection drops only that connection (macOS returns EINVAL once the peer has closed). With no client connected, alerts go to `osascript` (text only as `on run argv` arguments). Every 30 ticks it saves the panes for restore. It checks the peer uid on every connection, removes a stale socket, refuses a second server, and exits when no client is connected and no pane runs. Alerts for other panes wait until the attached pane's output is outside an escape sequence and a UTF-8 character. Output to the client goes through a queue with a 10 ms write timeout and a 20 ms budget per tick, so a slow client never stalls the panes. When the queue passes 8 MiB, it drops whole frames and later sends a full repaint (grid) or a fresh `replay()` (attached).

### src/client.rs
`run()` offers to restore a saved session when no server runs, connects (or starts the server with `setsid`, stderr to `<socket>.log`), sends Hello, enables raw mode, and relays: one thread reads stdin and sends Input and Resize frames, the main thread writes Output frames to stdout until Exit or EOF. Two threads, so a client that sends a large paste never deadlocks with a server that sends output. `kill()` sends Kill. `status_json()` sends Status.

### src/proto.rs
Frames `[tag u8][len u32 BE][payload]`, at most 4 MiB. Hello starts with the protocol number (u16), so any server version can read it, then the size and the client's working directory. Socket path from `TERMOIL_SOCKET`, else `/tmp/termoil-<uid>/default.sock` (not `$TMPDIR`, which SSH sessions do not set); the directory must be owned by the user, not a symlink, mode 700. `peer_uid()` uses `getpeereid` (macOS) or `SO_PEERCRED` (Linux).

### src/input.rs
Parses raw client bytes into keys, SGR mouse events and bracketed pastes for the grid. Keeps partial sequences across reads; a lone Esc is emitted when no more input arrives.

### src/attach.rs
Attach sequences. `ENTER` clears the screen and scrollback before the pane's `replay()` inside synchronized output; `RESET` turns off input modes on detach and on client exit. `split_input()` finds the detach sequence (`\x00` or its kitty/xterm encodings, with any lock-key bits) outside bracketed paste and keeps the bytes after it for the grid.

### src/pty.rs
`Pane` wraps a shell started with `Command` and `pre_exec(setsid, TIOCSCTTY)`, so it gets default signal dispositions. The master and slave are close-on-exec, so no pane inherits another pane's PTY. The master is non-blocking: `write_bytes()` queues input (at most 8 MiB) and each tick writes what the pane accepts, so a pane that does not read cannot block the server. A reader thread owns a dup of the master fd, waits with `select()` (50 ms timeout, checks a stop flag set in `Drop`) and sends chunks through a bounded `sync_channel` (16 chunks). When the queue is full, the reader keeps reading and joins data into one pending chunk of up to 64 KB before it blocks. `read_available()` processes at most 64 KB per pane per tick, feeds the scanner and the parser, answers DSR (`\x1b[6n`) when not attached, and tracks the output streak: 2 s of output followed by 1.5 s of quiet sets the `finished` signal. `replay()` rebuilds screen, scrollback and input modes (kitty keyboard, modifyOtherKeys, focus reporting, cursor style) for attach. `refresh_branch()` reads the git branch of the foreground process's working directory. Pane sizes are clamped to at least 2x2. `type_when_ready()` holds typed startup input (restore commands) until the shell has turned ICANON off, is quiet and is in the foreground, or 10 s pass, because zsh drops input typed during its startup. A panic in the parser resets only that pane's screen. Each pane gets `TERMOIL_PANE=<id>` and `TERMOIL_SOCKET`.

### src/scan.rs
Byte-level escape sequence scanner. Emits bell, notification (OSC 9/99/777, not OSC 9;4 progress), DSR, focus reporting, kitty keyboard and modifyOtherKeys events. Works across chunk boundaries and bounds OSC/CSI length. `at_boundary()` is true outside escape sequences and multi-byte UTF-8 characters.

### src/agent.rs
Agent kinds (Claude Code, Codex), hook events and the state machine. A pane binds to the first session that starts in it and ignores events from other sessions (a nested `claude -p`) and events older than the last one (monotonic clock). Only `SessionStart` with source resume, clear or compact rebinds the pane to a new session; compaction keeps the state. `UserPromptSubmit` → working, `PermissionRequest` → needs you (permission), `PreToolUse` on AskUserQuestion/ExitPlanMode and `Notification` elicitation_dialog → needs you (question), `Stop` → done, `StopFailure` → error. Input sent to a pane that needs you moves it to working, but focus and mouse reports from the terminal do not count as an answer. Seeing a done pane makes it idle. Watching a pane that needs you does not clear it, so it alerts again after detach until it is answered or dismissed with `a`.

### src/hooks.rs
`notify()` runs inside the hook: it exits at once without `TERMOIL_PANE`, reads stdin only when it is not a tty (64 KB, 100 ms), and writes one Notify frame with a 200 ms timeout. It always exits 0. `setup()` adds or removes the hooks in `~/.claude/settings.json` (or `CLAUDE_CONFIG_DIR`) and `~/.codex/hooks.json` (or `CODEX_HOME`): it refuses malformed JSON, follows symlinks, writes a backup, replaces the file atomically and is idempotent.

### src/launch.rs
The new-pane dialog (`Dialog::key()` returns `Open`, `Cancel` or `Submit(Request)`), its validation (directory, git repository, `git check-ref-format --branch`), agent commands with shell-quoted prompts, worktree create and remove (`<repo>-<branch>`), and the `.termoil/setup` trust store (`trusted-setup.json`: repository → approved script content).

### src/config.rs, src/session.rs, src/events.rs, src/doctor.rs
`config.toml` (`notify`, `sound`, `detach_key`, `scrollback`, `[[preset]]`) under `XDG_CONFIG_HOME`. The saved session (`<socket>.session.json`; a restored pane keeps its session until its agent reports or the resume gives up, and a declined restore deletes the file) and the event log (`events.jsonl`, rotated at 2 MB) under `XDG_STATE_HOME`. `termoil stats` reads the log. `termoil doctor` checks PATH, config, hooks, server version, notifications and the macOS Ctrl+Space input-source shortcut.

### src/metrics.rs
Optional timing output for the stress harness, enabled by `TERMOIL_METRICS`.

### src/ui.rs
Rendering layer. Header bar (version, counts by state, pane count, filter), pane grid, footer (rename, confirm, question, message or key hints), the new-pane dialog and the help overlay. Grid layout comes from `grid_dimensions()`: columns = ceil(sqrt(n)), rows = ceil(n / columns). Tile titles show number, name, agent or foreground program, and git branch on the left, and a state chip (`NEEDS YOU`, `WORKING`, `DONE`, `IDLE`, `ERROR`, `EXITED`, with reason and age) on the right; the chip drops the reason first when space is short. The alert pulse has 6 steps per 150 ticks. Pane content is copied cell by cell from vt100 to the ratatui buffer.

### src/watchdog.rs
Regex patterns for prompts (`[y/n]`, `(yes/no`, `password:`, `Allow?`, `do you want to`, `would you like to`) and for selection menus (`Enter to select/confirm/continue`, `Esc to cancel/exit/go back/close`, `❯ 1.`), plus shell prompts. `needs_attention()` checks the 15 screen rows above the cursor and the 3 rows below it (Claude Code parks a hidden cursor inside its menus, above the hint line), joining wrapped rows, and is suppressed when the cursor's line is a shell prompt. `pump()` runs it only after the pane has been quiet for 500 ms; a matched prompt stays flagged through redraws until a quiet screen no longer shows it, and `a` dismisses it until then.

## Key Design Decisions

- **PTY via nix/libc, not portable-pty** - portable-pty conflicted with crossterm's raw mode. `openpty()` plus `std::process::Command` gives full control. A hand-written `fork()` leaked PTY fds into other panes, kept SIGPIPE ignored and ran unsafe code between fork and exec.
- **vt100 crate for terminal emulation** - handles cursor positioning, colors, scrollback. Raw string appending produced garbled output.
- **Server and thin client** - panes must outlive the UI, like tmux sessions. The server renders the grid itself, so the client is a byte relay and the protocol stays small. Hello carries a protocol number, not the package version, so an upgraded client still opens an older server.
- **Native attach instead of an emulated zoom** - the attached pane writes straight to the real terminal, so scrollback, selection, mouse, paste and key protocols behave as in a plain terminal. The vt100 parser still follows along so the grid and `replay()` stay current.
- **Default termios on the PTY slave (ECHO on)** - like every terminal emulator. Turning ECHO off hid typed input in bash/readline and in canonical-mode prompts (`read`, Python `input()`). Apps that query the cursor do so in raw mode, so DSR replies are not echoed.
- **Reader thread owns a dup of the master fd and never blocks in `read()` during `close()`** - on macOS, `close()` of a PTY master blocks while another thread is in `read()` on it, which hung termoil on quit in an unkillable state.
- **Bounded queue + per-tick byte budget + read coalescing** - an unbounded drain livelocked the UI under `yes`-style floods; the bounded queue applies normal PTY backpressure to the child. Without coalescing, small reads filled the 16-chunk queue and throughput fell to about 40 KB/s.
- **macOS PTY throughput is newline-bound** - the kernel tty layer moves `yes` output at about 0.2 MB/s even to a bare reader, 100-character lines at about 5 MB/s, and output without newlines at about 17 MB/s. Throughput tests use long lines.
- **Finished-turn detection from output streaks** - agents animate a spinner while they work, so a long streak followed by quiet means the turn ended. A resize resets the streak, because redraws after a resize are not work.
- **Hooks before screen reading** - screen reading guessed: it missed finished turns and raised false alerts. Agent hooks report the exact event. The screen is still read for programs without hooks, and for Codex questions, which have no hook.
- **One-shot hook client** - hooks run on every agent event, so `termoil notify` must cost a few milliseconds, never block the agent and never fail it, even with no server, a busy server or a terminal on stdin.
- **Watchdog only on quiet panes** - streaming text that contains prompt words is not a prompt.
- **Menu hints as prompts** - Kimi, Codex and Cursor Agent show trust and approval menus with hint lines (`Enter select`, `Press enter to confirm`) far above a cursor parked at the bottom-right corner, so the watchdog reads 15 lines above the cursor.
- **Minimum pane size 2x2** - vt100 0.15.2 panics on 1-row grids (u16 underflow in `col_wrap`), and a parser that was ever 1 row stays broken. Its `visible_rows()` also panics when the scrollback offset exceeds the row count, so `replay()` grows the parser while it reads scrollback. The parser height is a u16, so `scrollback` is capped at 50000 lines.
- **Agent commands typed into a shell** - a pane started from the dialog is a shell that runs the agent, like a pane where you typed the command, so restart, restore and the exit of the agent all behave the same way.
- **Worktree setup scripts need consent** - `.termoil/setup` comes from the repository, so termoil runs it only after you approve that exact content.
- **vt100 stays at 0.15.2** - 0.18 moves rows between screen and scrollback in `set_size()`, which breaks `replay()`, and removes the title API. The upgrade waits for a replay rewrite.
- **Tiles resize their PTY** - agents reflow to the tile width. A crop mode that keeps the full size cut lines in Claude Code and Codex, so only the 300 ms resize wait was kept.

## Keybindings

Grid view: `n` new-pane dialog, `Enter`/`1-9`/double-click attach, `g` attach next waiting, arrows/hjkl/Tab select, `,` rename, `]`/`[` cycle attention queue, `f` show only waiting panes, `a` dismiss, `xx` close, `rr` restart, `?` help, `q` leave (panes keep running), `QQ` stop everything. `termoil kill` also stops everything.
Dialog: `Tab`/`Shift+Tab` move between fields, `←`/`→` change the agent, `Ctrl+U` clears a field, `Enter` starts, `Esc` cancels. Questions in the footer: `y` yes, `Esc` no.
Attached: `Ctrl+Space` (or `detach_key`) detach. All other input passes through to the pane.
