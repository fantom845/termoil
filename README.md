<h1 align="center">termoil</h1>

<p align="center">
<code>brew install fantom845/tap/termoil</code> &middot; <code>cargo install termoil</code>
</p>

<https://github.com/user-attachments/assets/35a23dc0-cec3-49a9-9f87-920a13c4017f>

<h3 align="center">the lubricant for multi-agent workflows.<br/>end the turmoil.</h3>

<p align="center">
works with <b>Claude Code</b> &middot; <b>Codex</b> &middot; <b>Aider</b> &middot; or any TUI-based tool
</p>

<p align="center">
  <a href="https://github.com/fantom845/termoil/releases">Releases</a> &middot;
  <a href="#install">Install</a> &middot;
  <a href="#keybindings">Keybindings</a>
</p>

---

Rant time: You're running Claude Code in 6 different worktrees. Aider in two more. Maybe a Codex session for good measure. You're in the zone, mass-parallelizing your entire sprint. Life is good.

Then you check back 45 minutes later and realize half your agents have been sitting there, patiently waiting for you to type `y` on a file-write permission. For forty-five minutes. The work you thought was happening? Wasn't. The agent didn't crash. It didn't error. It just... waited. In a tab you forgot existed.

You scramble through your terminals. Cmd+Tab. Cmd+Tab. Cmd+Tab. Which tab was the auth service? Was Aider on tab 4 or 7? You find one stuck agent, approve it, switch to the next tab -- wrong one. Switch again. There it is. Approve. Switch. Where's the third one? Was it in iTerm or the VS Code terminal?

If you're tired of playing whack-a-mole with your AI agents, termoil is for you.

One dashboard. All your agents. It blinks red when one needs you. That's it.

## Install

**Shell installer (macOS, Linux)**
```bash
curl --proto '=https' --tlsv1.2 -LsSf https://github.com/fantom845/termoil/releases/latest/download/termoil-installer.sh | sh
```

**Homebrew (macOS, Linux)**
```bash
brew install fantom845/tap/termoil
```

**Cargo (macOS, Linux)**
```bash
cargo install termoil
```

**From source**
```bash
git clone https://github.com/fantom845/termoil
cd termoil
cargo build --release
# binary at target/release/termoil
```

## Usage

```bash
termoil
```

Press `n` to spawn a shell and run an agent in it. Press `Enter` (or the pane number, or double-click) to attach to a pane. Press `Ctrl+Space` to come back to the grid.

An attached pane gets the whole terminal. termoil passes its output and your input through unchanged, so scrolling, mouse selection, copy and paste, and key combinations work as they do in a plain terminal. When you attach, termoil clears the terminal's scrollback and replays the pane's last 1000 lines.

Press `q` to leave termoil. Your panes keep running in the background. Run `termoil` again, in this or any other terminal (an SSH session too), to return to them. New panes start in the directory where you ran `termoil`. If you open termoil in a second terminal, the first one closes. To stop termoil and every pane, press `Q` `Q` or run this outside termoil:

```bash
termoil kill
```

## Keybindings

### Grid view

| Key | Action |
|-----|--------|
| `n` | Spawn a new shell (max 16) |
| `Enter`, double-click | Attach to the selected pane |
| `1`-`9` | Attach to pane 1-9 |
| Arrow keys, `h` `j` `k` `l`, `Tab` | Select a pane |
| `,` | Name the selected pane (an empty name clears it) |
| `]` / `[` | Select the next/previous pane that needs you |
| `a` | Dismiss the alert on the selected pane |
| `x` `x` | Close the selected pane |
| `r` `r` | Restart the selected pane |
| `q`, `Ctrl+C` | Leave termoil. Panes keep running |
| `Q` `Q` | Stop termoil and every pane (one `Q` is enough when no pane runs) |

### Attached

| Key | Action |
|-----|--------|
| `Ctrl+Space` | Detach, return to the grid |
| Everything else | Goes to the pane |

## How it works

termoil marks a pane red when it needs you, and sends a desktop notification through your terminal. It uses three signals:

1. **Agent notifications.** A terminal bell or an OSC 9, 99 or 777 notification from the pane. termoil shows the notification text in the pane title.
2. **Finished turns.** A pane that printed output for 2 s or more and then stops for 1.5 s is marked `finished`. Agents draw a spinner while they work, so this catches the end of a turn even when the agent runs without permission prompts.
3. **Prompts and menus.** `[y/n]`, `Allow?`, `Do you want to`, `password:`, menu hints such as `Enter to select` or `Esc to cancel`, and numbered choices such as `❯ 1. Yes` near the cursor. termoil checks only after the pane has been quiet for 0.5 s, so streaming text does not trigger it. A shell prompt on the cursor line cancels the match.

To get notification text from your agents:

- Claude Code sends notifications by default when termoil runs in iTerm2, Ghostty or Kitty. In other terminals, set `"preferredNotifChannel": "terminal_bell"` in `~/.claude/settings.json`.
- Codex: in `~/.codex/config.toml`, under `[tui]`, set `notifications = true` and `notification_method = "osc9"`. termoil reports panes you are not attached to as unfocused, so Codex sends their alerts.

Each pane title shows its number, its name (or the running program or terminal title), the git branch of the program's working directory, and its state: `working`, `idle`, `waiting`, or `exited`.

termoil spawns real PTY shells with full terminal emulation (colors, cursor positioning, alternate screen). Claude Code, Codex, Aider, vim and other TUI apps work inside panes.

A background termoil server owns the panes. The `termoil` command opens a view on it through a Unix socket in a private directory (`/tmp/termoil-<uid>/`). The server stops when you stop it, or when you leave and no pane runs. Set `TERMOIL_SOCKET` to run a separate server.

## Layout

Panes arrange automatically based on count:

```
1: full        2: side-by-side     3-4: 2x2      5-6: 2x3
7-9: 3x3       10-12: 3x4          13-16: 4x4
```

## Requirements

- macOS or Linux
- Rust toolchain (only for `cargo install` or building from source)

## License

MIT
