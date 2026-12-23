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
cargo test --release --test stress -- --ignored --test-threads=1      # stress gate (S1 throughput, S3 churn, S4 detection, S5 attach)
```

Stress knobs: `STRESS_SECS` (S1 duration, default 20), `STRESS_CYCLES` (S3 cycles, default 100), `STRESS_FLOOD_PANES` (S1 flooding panes, default 8), `STRESS_PROFILE=ci` (3x latency limits for shared CI runners). Set `TERMOIL_METRICS=<path>` to make termoil write `frame_us`, `echo_us` and `attention` lines to that file. Every release must pass the stress gate before it is tagged.

Releases use cargo-dist. Pushing a `vX.Y.Z` tag runs `.github/workflows/release.yml`, which builds macOS and Linux (arm64, x86_64) archives, the shell installer and the Homebrew formula, and pushes the formula to `fantom845/homebrew-tap` with the `HOMEBREW_TAP_TOKEN` secret. `release.yml` is generated: change `dist-workspace.toml`, then run `dist generate`.

## Architecture

termoil is a terminal multiplexer/dashboard for monitoring multiple AI coding agents. It spawns shell subprocesses via PTY, emulates their terminal output, and alerts when agents need user input.

**Data flow:**
```
Grid:      PTY read thread → mpsc channel → vt100 parser → ratatui frame buffer
Attached:  PTY read thread → mpsc channel → raw bytes to the real terminal (and the vt100 parser)
           stdin raw bytes → PTY master fd (Ctrl+Space detaches)
Detection: byte scanner (BEL, OSC 9/99/777) + output streak (finished turns) + watchdog regex near cursor → attention flag
```

### src/main.rs
Entry point. Owns `App`: panes, selection, attention flags, confirmations, rename buffer, tick counter. Runs the 16ms grid loop: `pump()` drains PTY output and computes attention, `notify()` sends an OSC 9 notification to the real terminal for newly flagged panes, then it draws and routes keys and mouse. `x`, `r` and `q` need a second press while panes run. Max 16 panes.

### src/attach.rs
Native attach. Leaves the alternate screen, clears the screen and scrollback, writes the pane's `replay()` inside synchronized output, then forwards stdin bytes to the pane and pane bytes to stdout until a detach sequence (`\x00` or its kitty/xterm encodings) arrives or the pane exits. All other panes keep draining while attached. On detach it writes `RESET` (input modes off) and re-enters the grid.

### src/pty.rs
`Pane` wraps a forked child with a PTY master fd. A reader thread owns a dup of the master fd, waits with `select()` (50 ms timeout, checks a stop flag set in `Drop`) and sends chunks through a bounded `sync_channel` (16 chunks). When the queue is full, the reader keeps reading and joins data into one pending chunk of up to 64 KB before it blocks. `read_available()` processes at most 64 KB per pane per tick, feeds the scanner and the parser, answers DSR (`\x1b[6n`) when not attached, and tracks the output streak: 2 s of output followed by 1.5 s of quiet sets the `finished` signal. `replay()` rebuilds screen, scrollback and input modes (kitty keyboard, modifyOtherKeys, focus reporting, cursor style) for attach. `refresh_branch()` reads the git branch of the foreground process's working directory. Pane sizes are clamped to at least 2x2.

### src/scan.rs
Byte-level escape sequence scanner. Emits bell, notification (OSC 9/99/777, not OSC 9;4 progress), DSR, focus reporting, kitty keyboard and modifyOtherKeys events. Works across chunk boundaries and bounds OSC/CSI length.

### src/metrics.rs
Optional timing output for the stress harness, enabled by `TERMOIL_METRICS`.

### src/ui.rs
Rendering layer. Header bar (version, pane count, attention queue), pane grid, footer (confirm prompt, rename prompt, message or key hints). Grid layout comes from `grid_dimensions()`: columns = ceil(sqrt(n)), rows = ceil(n / columns). Pane titles show number, name or program label, git branch, and state (working, idle, waiting: reason, exited N). Pane content is copied cell by cell from vt100 to the ratatui buffer.

### src/watchdog.rs
Regex patterns for prompts (`[y/n]`, `(yes/no`, `password:`, `Allow?`, `do you want to`, `would you like to`) and for selection menus (`Enter to select/confirm/continue`, `Esc to cancel/exit/go back/close`, `❯ 1.`), plus shell prompts. `needs_attention()` checks the cursor line and the 15 lines above it, and is suppressed when the cursor line is a shell prompt. `pump()` runs it only after the pane has been quiet for 500 ms; a matched prompt stays flagged through redraws until a quiet screen no longer shows it, and `a` dismisses it until then.

## Key Design Decisions

- **PTY via nix/libc, not portable-pty** - portable-pty conflicted with crossterm's raw mode. Direct `fork()`+`openpty()` gives full control.
- **vt100 crate for terminal emulation** - handles cursor positioning, colors, scrollback. Raw string appending produced garbled output.
- **Native attach instead of an emulated zoom** - the attached pane writes straight to the real terminal, so scrollback, selection, mouse, paste and key protocols behave as in a plain terminal. The vt100 parser still follows along so the grid and `replay()` stay current.
- **Default termios on the PTY slave (ECHO on)** - like every terminal emulator. Turning ECHO off hid typed input in bash/readline and in canonical-mode prompts (`read`, Python `input()`). Apps that query the cursor do so in raw mode, so DSR replies are not echoed.
- **Reader thread owns a dup of the master fd and never blocks in `read()` during `close()`** - on macOS, `close()` of a PTY master blocks while another thread is in `read()` on it, which hung termoil on quit in an unkillable state.
- **Bounded queue + per-tick byte budget + read coalescing** - an unbounded drain livelocked the UI under `yes`-style floods; the bounded queue applies normal PTY backpressure to the child. Without coalescing, small reads filled the 16-chunk queue and throughput fell to about 40 KB/s.
- **macOS PTY throughput is newline-bound** - the kernel tty layer moves `yes` output at about 0.2 MB/s even to a bare reader, 100-character lines at about 5 MB/s, and output without newlines at about 17 MB/s. Throughput tests use long lines.
- **Finished-turn detection from output streaks** - agents animate a spinner while they work, so a long streak followed by quiet means the turn ended. A resize resets the streak, because redraws after a resize are not work.
- **Watchdog only on quiet panes** - streaming text that contains prompt words is not a prompt.
- **Menu hints as prompts** - Kimi, Codex and Cursor Agent show trust and approval menus with hint lines (`Enter select`, `Press enter to confirm`) far above a cursor parked at the bottom-right corner, so the watchdog reads 15 lines above the cursor.
- **Minimum pane size 2x2** - vt100 0.15.2 panics on 1-row grids (u16 underflow in `col_wrap`), and a parser that was ever 1 row stays broken. Its `visible_rows()` also panics when the scrollback offset exceeds the row count, so `replay()` grows the parser while it reads scrollback.

## Keybindings

Grid view: `n` spawn, `Enter`/`1-9`/double-click attach, arrows/hjkl/Tab select, `,` rename, `]`/`[` cycle attention queue, `a` dismiss, `xx` close, `rr` restart, `qq` quit.
Attached: `Ctrl+Space` detach. All other input passes through to the pane.
