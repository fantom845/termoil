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

## Priority Before New Features
- [ ] Parse/track xterm `modifyOtherKeys` and `formatOtherKeys` modes.
- [ ] Add kitty keyboard protocol negotiation/reporting so modified keys match native terminal behavior.
- [ ] Add startup/replay fast-path to avoid rendering the full top-to-bottom replay in real time.
- [ ] Add frame coalescing/throttling during high-volume replay so UI jumps to useful state faster.
- [ ] Investigate synchronized updates (DECSET 2026) support to commit large repaint bursts atomically when apps emit it.
- [ ] Add semantic prompt support (OSC 133 zones) for future jump-to-latest-prompt behavior in long sessions.
- [ ] Make alert pulse speed configurable (default slower than current).
- [ ] Add optional non-intrusive zoom-mode indicator/badge placement options.

## Backlog (After Priority)
- [ ] Pane rename support.
- [ ] Spawn with command/preset support.
- [ ] `config.toml` for keybinds and watchdog patterns.
- [ ] Optional desktop/bell/webhook notifications.
- [ ] Basic tests for lifecycle, queue navigation, resize/cursor invariants.
