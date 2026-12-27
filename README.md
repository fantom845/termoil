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

Press `n` to start a pane: a shell, Claude Code, Codex or one of your presets. Press `Enter` (or the pane number, or double-click) to attach to a pane. Press `Ctrl+Space` to come back to the grid. Press `?` to see every key.

An attached pane gets the whole terminal. termoil passes its output and your input through unchanged, so scrolling, mouse selection, copy and paste, and key combinations work as they do in a plain terminal. When you attach, termoil clears the terminal's scrollback and replays the pane's scrollback (5000 lines by default).

Press `q` to leave termoil. Your panes keep running in the background. Run `termoil` again, in this or any other terminal (an SSH session too), to return to them. New panes start in the directory where you ran `termoil`. If you open termoil in a second terminal, the first one closes. To stop termoil and every pane, press `Q` `Q` or run this outside termoil:

```bash
termoil kill
```

When termoil stops (`termoil kill`, a reboot, a crash), it saves its panes. The next `termoil` asks to restore them. Each pane comes back in its directory with its name, and each Claude Code or Codex agent resumes its conversation (`claude -r <session>`, `codex resume <session>`).

### New panes

`n` opens a dialog with five fields. `Tab` and `Shift+Tab` move between them, `Enter` starts the pane and `Esc` cancels.

| Field | Meaning |
|-------|---------|
| Agent | `shell`, `claude`, `codex` or a preset. `←`/`→` changes it |
| Directory | Where the pane starts. `~` works |
| New worktree | A branch name. termoil makes a git worktree for it next to the repository, at `<repo>-<branch>` (`/` becomes `-`), and starts the pane there. An existing branch is checked out; a new branch starts from the directory's current commit. Leave it empty to work in the directory itself |
| Prompt | The first prompt for the agent. For a shell, a command to run |
| Name | The pane name. It defaults to the branch |

A Claude Code pane starts with its own `--session-id`, so restore can resume it. If the worktree has an executable `.termoil/setup` script (for example to copy `.env` files and install dependencies), termoil asks once before it runs it, and again only when the script changes. When you close a worktree pane, termoil offers to remove the worktree if it has no changes. The branch stays.

### Agent hooks

Run this once:

```bash
termoil setup
```

It adds hooks to `~/.claude/settings.json` and `~/.codex/hooks.json` that tell termoil when an agent needs permission, asks a question, finishes or fails. It shows the change and asks before it writes, keeps a backup next to each file, follows symlinked dotfiles, and leaves your other hooks alone. The hooks do nothing outside termoil. Codex runs new hooks only after you trust them: run `/hooks` in Codex once. `termoil setup --uninstall` removes them.

### Commands

| Command | Action |
|---------|--------|
| `termoil status` | Show each pane, its agent and state (`--json` for scripts) |
| `termoil doctor` | Check the hooks, the server, notifications and the detach key |
| `termoil stats` | Show how long agents waited for you, and alerts you dismissed at once |
| `termoil kill` | Stop termoil and every pane |

### Configuration

`~/.config/termoil/config.toml` (all keys are optional):

```toml
notify = "auto"          # auto, terminal, system, both or off
sound = false            # play a sound with system notifications
detach_key = "ctrl-space" # ctrl-space, ctrl-], ctrl-\ or ctrl-<letter>
scrollback = 5000        # lines kept per pane, at most 50000

[[preset]]               # shows in the n dialog; the prompt is added as the last argument
name = "opus"
command = "claude --model opus"
```

With `auto`, termoil sends alerts through your terminal while a termoil window is open, and as macOS notifications when none is open. macOS uses Ctrl+Space to switch input sources; if that clashes, `termoil doctor` says so, and you can set another `detach_key`. termoil refuses `ctrl-c`, `ctrl-d`, `ctrl-h`, `ctrl-i`, `ctrl-j`, `ctrl-m`, `ctrl-q`, `ctrl-s` and `ctrl-z`, because programs in the pane need them. Each scrollback line costs memory: 16 panes with a full 5000-line scrollback use about 160 MB.

## Keybindings

### Grid view

| Key | Action |
|-----|--------|
| `n` | Start a new pane (max 16) |
| `Enter`, double-click | Attach to the selected pane |
| `1`-`9` | Attach to pane 1-9 |
| Arrow keys, `h` `j` `k` `l`, `Tab` | Select a pane |
| `,` | Name the selected pane (an empty name clears it) |
| `g` | Attach to the next waiting pane (needs you, done or error) |
| `]` / `[` | Select the next/previous waiting pane |
| `f` | Show only waiting panes, or every pane again |
| `a` | Dismiss the alert on the selected pane |
| `x` `x` | Close the selected pane |
| `r` `r` | Restart the selected pane |
| `q`, `Ctrl+C` | Leave termoil. Panes keep running |
| `Q` `Q` | Stop termoil and every pane (one `Q` is enough when no pane runs) |
| `?` | Show every key |

### Attached

| Key | Action |
|-----|--------|
| `Ctrl+Space` (or `detach_key`) | Detach, return to the grid |
| Everything else | Goes to the pane |

## How it works

termoil marks a pane red when it needs you, and sends a notification. It never alerts you about the pane you are looking at. An alert stays until you answer the agent: if you detach from a pane that still waits for you, it alerts again. `a` dismisses it.

For Claude Code and Codex agents, the hooks from `termoil setup` report each event directly, so the state is exact: `needs you` (a permission prompt or a question), `working`, `done`, `idle` or `error`. A hooked Claude Code pane uses only its hooks. A hooked Codex pane also uses the prompt check below, because Codex has no hook for questions.

For other programs, and for agents without hooks, termoil reads the screen. It uses three signals:

1. **Agent notifications.** A terminal bell or an OSC 9, 99 or 777 notification from the pane. termoil shows the notification text in the pane title.
2. **Finished turns.** A pane that printed output for 2 s or more and then stops for 1.5 s is marked `finished`. Agents draw a spinner while they work, so this catches the end of a turn even when the agent runs without permission prompts.
3. **Prompts and menus.** `[y/n]`, `Allow?`, `Do you want to`, `password:`, menu hints such as `Enter to select` or `Esc to cancel`, and numbered choices such as `❯ 1. Yes` near the cursor. termoil checks only after the pane has been quiet for 0.5 s, so streaming text does not trigger it. A shell prompt on the cursor line cancels the match.

To get notification text from your agents:

- Claude Code sends notifications by default when termoil runs in iTerm2, Ghostty or Kitty. In other terminals, set `"preferredNotifChannel": "terminal_bell"` in `~/.claude/settings.json`.
- Codex: in `~/.codex/config.toml`, under `[tui]`, set `notifications = true` and `notification_method = "osc9"`. termoil reports panes you are not attached to as unfocused, so Codex sends their alerts.

Each pane title shows its number, its name, the agent or program, and the git branch of the program's working directory. On the right, a chip shows the state and how long the pane has been in it, for example `NEEDS YOU · permission · 2m`. The states are `NEEDS YOU` (red, pulsing), `WORKING`, `DONE` (green), `IDLE`, `ERROR` (amber) and `EXITED`. The header counts the panes in each state.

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
