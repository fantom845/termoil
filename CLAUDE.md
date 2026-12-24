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
cargo test --release --test stress -- --ignored --test-threads=1      # stress gate (S1 throughput, S3 churn, S4 detection)
```

Stress knobs: `STRESS_SECS` (S1 duration, default 20), `STRESS_CYCLES` (S3 cycles, default 100), `STRESS_FLOOD_PANES` (S1 flooding panes, default 8), `STRESS_PROFILE=ci` (3x latency limits for shared CI runners). Set `TERMOIL_METRICS=<path>` to make termoil write `frame_us`, `echo_us` and `attention` lines to that file. Every release must pass the stress gate before it is tagged.

Releases use cargo-dist. Pushing a `vX.Y.Z` tag runs `.github/workflows/release.yml`, which builds macOS and Linux (arm64, x86_64) archives, the shell installer and the Homebrew formula, and pushes the formula to `fantom845/homebrew-tap` with the `HOMEBREW_TAP_TOKEN` secret. `release.yml` is generated: change `dist-workspace.toml`, then run `dist generate`.

## Architecture

termoil is a terminal multiplexer/dashboard for monitoring multiple AI coding agents. It spawns shell subprocesses via PTY, emulates their terminal output, and alerts when agents need user input.

**Data flow:**
```
Input:     crossterm events → xterm escape sequences → PTY master fd
Output:    PTY read thread → mpsc channel → vt100 parser → ratatui frame buffer
Detection: vt100 screen → watchdog regex near cursor → attention flag → blinking border
```

### src/main.rs
Entry point. Owns `App` struct which holds all state: panes, selection, zoom, watchdog, attention flags, tick counter. Runs the 16ms event loop that drains PTY output, draws UI, and routes keyboard/mouse input. Handles terminal resize events by propagating new dimensions to all PTY panes.

### src/pty.rs
`Pane` struct wraps a forked child process with a PTY master fd. A background thread owns a dup of the master fd, waits with `select()` (50 ms timeout, checks a stop flag set in `Drop`) and sends chunks through a bounded `mpsc::sync_channel` (16 chunks). `read_available()` processes at most 64 KB per pane per tick, feeds chunks to the `vt100::Parser`, detects DSR cursor queries (`\x1b[6n`) across chunk boundaries using a 3-byte tail buffer, and responds with real cursor position. Pane sizes are clamped to at least 2x2. `reap_exited_children()` reaps all exited children with `waitpid(-1, WNOHANG)` once per tick.

### src/metrics.rs
Optional timing output for the stress harness, enabled by `TERMOIL_METRICS`.

### src/ui.rs
Rendering layer. `draw()` dispatches to `draw_grid()` or `draw_zoomed()`, then draws a one-line status bar with key hints and attention queue summary. Grid layout is computed by `grid_dimensions()` (1→1x1, 2→1x2, 3-4→2x2, 5-6→2x3, 7-9→3x3). Pane content is rendered cell-by-cell from vt100 to ratatui buffer preserving colors/attributes via `render_pane_cells()`. Color constants: `CYAN` (accent/titles/selection), `ALERT`/`ALERT_DIM` (blinking red), `DIM` (unselected), `BG` (background), `STATUS_BG` (status line).

### src/watchdog.rs
`Watchdog` holds compiled regex patterns for attention triggers (`[y/n]`, `password:`, `do you want to`, etc.) and shell prompt patterns (`➜`, `$`, `%`, `user@`). `needs_attention()` checks lines near the cursor but suppresses if the cursor line itself is a shell prompt (avoids false positives from old output).

## Key Design Decisions

- **PTY via nix/libc, not portable-pty** - portable-pty conflicted with crossterm's raw mode. Direct `fork()`+`openpty()` gives full control.
- **vt100 crate for terminal emulation** - handles cursor positioning, colors, scrollback. Raw string appending produced garbled output.
- **Default termios on the PTY slave (ECHO on)** - like every terminal emulator. Turning ECHO off hid typed input in bash/readline and in canonical-mode prompts (`read`, Python `input()`). Apps that query the cursor do so in raw mode, so DSR replies are not echoed.
- **Reader thread owns a dup of the master fd and never blocks in `read()` during `close()`** - on macOS, `close()` of a PTY master blocks while another thread is in `read()` on it, which hung termoil on quit in an unkillable state.
- **Bounded queue + per-tick byte budget** - an unbounded drain livelocked the UI under `yes`-style floods; the bounded queue applies normal PTY backpressure to the child.
- **Minimum pane size 2x2** - vt100 0.15.2 panics on 1-row grids (u16 underflow in `col_wrap`), and a parser that was ever 1 row stays broken.
- **Watchdog skipped while zoomed** - performance optimization; user is already looking at the pane.
- **Cell-by-cell rendering** - copies vt100 cells directly to ratatui buffer instead of using `Paragraph` widget. Required for accurate color/attribute reproduction.

## Keybindings

Grid view: `n` spawn, `x` close, `r` restart, arrows navigate, `1-9` open pane, `]`/`[` cycle attention queue, `a` acknowledge attention, `Enter` zoom, `q` quit.
Zoomed: `Ctrl+Space` exit zoom, `F2` toggle mouse capture. All other keys pass through to child PTY.
