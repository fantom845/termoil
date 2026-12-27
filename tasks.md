# Termoil Tasks

## Completed
- [x] Fix cursor position panic in `lines_near_cursor` (out-of-range slice).
- [x] Improve PTY responsiveness (larger read buffer, lower idle sleep, faster UI poll).
- [x] Handle terminal resize events and propagate pane sizes correctly.
- [x] Fix pane-to-PTY size mismatch using actual computed pane areas.
- [x] Render pane content cell-by-cell from vt100 (preserve color + text attributes).
- [x] Clamp cursor to pane bounds and follow child cursor visibility (`hide_cursor`).
- [x] Add robust DSR handling across chunk boundaries with real cursor responses.
- [x] Forward mouse events using xterm mouse protocol (scroll/click/drag/release).
- [x] Add mouse capture toggle (`F2`) and start with mouse capture enabled.
- [x] Add numeric pane open shortcuts from grid (`1`-`9`).
- [x] Add pane lifecycle in grid mode (`x` close, `r` restart).
- [x] Add attention queue (`]`/`[` navigation, `a` acknowledge, status bar).
- [x] Keep attention detection active for non-selected panes while zoomed.
- [x] Add zoom-mode subtle alert when other panes need attention.
- [x] Replace hard blink with smooth pulse animation for attention borders.
- [x] Improve zoom key forwarding for modified keys (`Shift+Enter`, modified arrows/home/end/page keys, function keys).
- [x] Replace emulated zoom with native attach: raw passthrough, scrollback and input-mode replay (kitty keyboard, modifyOtherKeys, focus, cursor style) inside synchronized output.
- [x] Detect agent bell and OSC 9/99/777 notifications, and finished turns from output streaks.
- [x] Send desktop notifications through the real terminal when a pane needs input.
- [x] Pane rename (`,`), git branch labels, up to 16 panes.
- [x] Unit tests and stress gate for lifecycle, detection, attach fidelity and throughput.
- [x] Background server owns the panes: `q` leaves, panes keep running, `termoil` reconnects, `QQ` or `termoil kill` stops everything.
- [x] Fix review findings: PTY fd leak between panes, ignored SIGPIPE, server freeze on a large paste, alerts that split escape sequences, kitty detach with lock keys, `termoil kill` inside a pane.
- [x] Claude Code and Codex hooks (`termoil setup`), hook-based pane state, macOS notifications with no window open, restore after stop or reboot with agent resume, `status --json`, `doctor`, `stats`, `config.toml` (`notify`, `sound`, `detach_key`), `g` next waiting pane, per-pane panic containment.

## Priority Before New Features
- [ ] Add semantic prompt support (OSC 133 zones) for future jump-to-latest-prompt behavior in long sessions.
- [ ] Make alert pulse speed configurable (default slower than current).

## Backlog (After Priority)
- [ ] Spawn with command/preset support.
- [ ] Watchdog patterns in `config.toml`.
- [ ] Optional webhook notifications.
