mod agent;
mod attach;
mod client;
mod config;
mod doctor;
mod events;
mod hooks;
mod input;
mod launch;
mod metrics;
mod proto;
mod pty;
mod scan;
mod server;
mod session;
mod ui;
mod watchdog;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use nix::unistd::Pid;
use pty::Pane;
use ratatui::prelude::*;
use std::collections::VecDeque;
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MAX_PANES: usize = 16;
const NAME_MAX: usize = 40;
const BRANCH_REFRESH_TICKS: u64 = 60;
const CONFIRM_WINDOW: Duration = Duration::from_secs(2);
const MESSAGE_TTL: Duration = Duration::from_secs(3);
const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const LAYOUT_WAIT: Duration = Duration::from_millis(300);

#[derive(Parser)]
#[command(
    name = "termoil",
    version,
    about = "Less friction for your multi-agent workflow"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Stop termoil and every pane it runs
    Kill,
    /// Show each pane and its state
    Status {
        /// Print JSON
        #[arg(long)]
        json: bool,
    },
    /// Install the Claude Code and Codex hooks that tell termoil when an agent needs you
    Setup {
        /// Remove the termoil hooks
        #[arg(long)]
        uninstall: bool,
        /// Do not ask before changing files
        #[arg(long, short)]
        yes: bool,
    },
    /// Check hooks, server, notifications and keys
    Doctor,
    /// Show how long agents waited for you
    Stats,
    /// Report an agent event to termoil (called by the hooks)
    Notify { agent: agent::Agent, event: String },
    #[command(hide = true)]
    Server {
        #[arg(long)]
        restore: bool,
    },
}

fn xterm_modifier_param(modifiers: KeyModifiers) -> u8 {
    let mut param = 1;
    if modifiers.contains(KeyModifiers::SHIFT) {
        param += 1;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        param += 2;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        param += 4;
    }
    param
}

fn with_alt_prefix(mut bytes: Vec<u8>, modifiers: KeyModifiers) -> Vec<u8> {
    if modifiers.contains(KeyModifiers::ALT) {
        let mut prefixed = Vec::with_capacity(bytes.len() + 1);
        prefixed.push(0x1b);
        prefixed.append(&mut bytes);
        prefixed
    } else {
        bytes
    }
}

fn csi_cursor_key(final_byte: char, modifiers: KeyModifiers) -> Vec<u8> {
    let modifier_param = xterm_modifier_param(modifiers);
    if modifier_param == 1 {
        format!("\x1b[{}", final_byte).into_bytes()
    } else {
        format!("\x1b[1;{}{}", modifier_param, final_byte).into_bytes()
    }
}

fn csi_tilde_key(code: u8, modifiers: KeyModifiers) -> Vec<u8> {
    let modifier_param = xterm_modifier_param(modifiers);
    if modifier_param == 1 {
        format!("\x1b[{}~", code).into_bytes()
    } else {
        format!("\x1b[{};{}~", code, modifier_param).into_bytes()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    Stop,
    Close,
    Restart,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prompt {
    Absent,
    Waiting,
    Dismissed,
}

pub enum Question {
    Setup {
        pane: u64,
        repo: PathBuf,
        script: String,
        command: Option<String>,
        session: Option<String>,
    },
    Remove(launch::Worktree),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tile {
    NeedsYou,
    Working,
    Done,
    Idle,
    Error,
    Exited,
}

type Launching = (
    mpsc::Receiver<Result<launch::Worktree, String>>,
    launch::Request,
);

enum Action {
    None,
    Leave,
    Stop,
    Attach(usize),
}

pub struct App {
    pub panes: Vec<Pane>,
    pub selected: usize,
    pub watchdog: watchdog::Watchdog,
    pub attention: Vec<bool>,
    pub tick: u64,
    confirm: Option<(Confirm, Instant)>,
    message: Option<(String, Instant)>,
    attention_since: Vec<Option<u64>>,
    prompts: Vec<Prompt>,
    last_click: Option<(usize, Instant)>,
    rename: Option<String>,
    cwd: PathBuf,
    metrics: metrics::Metrics,
    pub config: config::Config,
    next_id: u64,
    closing: Vec<Pid>,
    events: events::Log,
    pub dialog: Option<launch::Dialog>,
    last_choice: usize,
    launches: Vec<Launching>,
    pub questions: VecDeque<Question>,
    pub help: bool,
    pub filter: bool,
    pub hooks_missing: bool,
    size: (u16, u16),
    laid_out: Vec<usize>,
    layout_due: Option<Instant>,
}

fn hooks_missing() -> bool {
    !hooks::targets()
        .iter()
        .any(|target| hooks::installed(target).unwrap_or(false))
}

fn start(pane: &mut Pane, line: Option<String>, session: Option<String>) {
    if let Some(line) = line {
        pane.type_when_ready(format!("{line}\r").into_bytes());
        if let Some(session) = session {
            pane.resumed = Some((agent::Agent::Claude, session));
        }
    }
}

fn with_setup(command: Option<String>) -> String {
    let setup = format!("./{}", launch::SETUP);
    match command {
        Some(command) => format!("{setup} && {command}"),
        None => setup,
    }
}

pub struct PaneStatus {
    pub agent: Option<agent::Agent>,
    pub state: &'static str,
    pub reason: Option<String>,
    pub since: Option<Instant>,
}

impl App {
    fn new(metrics: metrics::Metrics, config: config::Config, events: events::Log) -> Self {
        Self {
            panes: Vec::new(),
            selected: 0,
            watchdog: watchdog::Watchdog::new(),
            attention: Vec::new(),
            tick: 0,
            confirm: None,
            message: None,
            attention_since: Vec::new(),
            prompts: Vec::new(),
            last_click: None,
            rename: None,
            cwd: std::env::current_dir().unwrap_or_default(),
            metrics,
            config,
            next_id: 1,
            closing: Vec::new(),
            events,
            dialog: None,
            last_choice: 0,
            launches: Vec::new(),
            questions: VecDeque::new(),
            help: false,
            filter: false,
            hooks_missing: hooks_missing(),
            size: (24, 80),
            laid_out: Vec::new(),
            layout_due: None,
        }
    }

    pub fn pending_confirm(&self) -> Option<Confirm> {
        self.confirm
            .filter(|(_, at)| at.elapsed() < CONFIRM_WINDOW)
            .map(|(what, _)| what)
    }

    pub fn message(&self) -> Option<&str> {
        self.message
            .as_ref()
            .filter(|(_, at)| at.elapsed() < MESSAGE_TTL)
            .map(|(text, _)| text.as_str())
    }

    pub fn renaming(&self) -> Option<&str> {
        self.rename.as_deref()
    }

    fn say(&mut self, text: impl Into<String>) {
        self.message = Some((text.into(), Instant::now()));
    }

    pub fn live_pane_count(&self) -> usize {
        self.panes.iter().filter(|p| !p.is_exited()).count()
    }

    fn grid_inner_sizes(term_h: u16, term_w: u16, count: usize) -> Vec<(u16, u16)> {
        ui::compute_pane_areas(ui::panes_region(Rect::new(0, 0, term_w, term_h)), count)
            .iter()
            .map(|a| (a.height.saturating_sub(2), a.width.saturating_sub(2)))
            .collect()
    }

    fn new_pane(&mut self, rows: u16, cols: u16, cwd: &std::path::Path) -> Result<Pane> {
        let pane = Pane::spawn_shell(rows, cols, cwd, self.next_id, self.config.scrollback)?;
        self.next_id += 1;
        Ok(pane)
    }

    pub fn visible(&self) -> Vec<usize> {
        (0..self.panes.len())
            .filter(|&i| !self.filter || self.attention[i])
            .collect()
    }

    fn open_dialog(&mut self) {
        if self.panes.len() + self.launches.len() >= MAX_PANES {
            self.say(format!("termoil shows at most {MAX_PANES} panes"));
            return;
        }
        self.dialog = Some(launch::Dialog::new(
            launch::choices(&self.config.presets),
            self.last_choice,
            &self.cwd,
        ));
    }

    fn submit(&mut self, request: launch::Request) {
        self.last_choice = request.choice;
        match request.worktree.clone() {
            None => {
                let dir = request.dir.clone();
                self.launch(request, dir, None);
            }
            Some((repo, branch)) => {
                let (tx, rx) = mpsc::channel();
                let dir = request.dir.clone();
                self.say(format!(
                    "Creating worktree {}",
                    launch::tilde(&launch::worktree_path(&repo, &branch))
                ));
                std::thread::spawn(move || {
                    let _ = tx.send(launch::create_worktree(&dir, &repo, &branch));
                });
                self.launches.push((rx, request));
            }
        }
    }

    fn finish_launches(&mut self) {
        let mut i = 0;
        while i < self.launches.len() {
            let result = match self.launches[i].0.try_recv() {
                Err(mpsc::TryRecvError::Empty) => {
                    i += 1;
                    continue;
                }
                Ok(result) => result,
                Err(mpsc::TryRecvError::Disconnected) => Err("git did not finish".to_string()),
            };
            let (_, request) = self.launches.remove(i);
            match result {
                Ok(worktree) => {
                    let dir = worktree.path.clone();
                    self.launch(request, dir, Some(worktree));
                }
                Err(err) => self.say(format!("Could not create the worktree: {err}")),
            }
        }
    }

    fn launch(
        &mut self,
        request: launch::Request,
        dir: PathBuf,
        worktree: Option<launch::Worktree>,
    ) {
        if self.panes.len() >= MAX_PANES {
            self.say(format!("termoil shows at most {MAX_PANES} panes"));
            return;
        }
        self.filter = false;
        let (term_h, term_w) = self.size;
        let sizes = Self::grid_inner_sizes(term_h, term_w, self.panes.len() + 1);
        let (rows, cols) = sizes.last().copied().unwrap_or((24, 80));
        let mut pane = match self.new_pane(rows, cols, &dir) {
            Ok(pane) => pane,
            Err(err) => {
                self.say(format!("Could not start a shell: {err}"));
                return;
            }
        };
        pane.name = request.name;
        let session = matches!(request.kind, launch::Kind::Agent(agent::Agent::Claude))
            .then(launch::new_session_id)
            .flatten();
        let command = launch::command(&request.kind, &request.prompt, session.as_deref());
        let setup = worktree
            .as_ref()
            .and_then(|wt| launch::setup_script(&wt.path).map(|script| (wt.repo.clone(), script)));
        match setup {
            Some((repo, Ok(script))) if !launch::trusted(&repo, &script) => {
                self.questions.push_back(Question::Setup {
                    pane: pane.id,
                    repo,
                    script,
                    command,
                    session,
                });
            }
            Some((_, Ok(_))) => start(&mut pane, Some(with_setup(command)), session),
            Some((_, Err(err))) => {
                self.say(err);
                start(&mut pane, command, session);
            }
            None => start(&mut pane, command, session),
        }
        pane.worktree = worktree;
        self.push_pane(pane);
    }

    fn answer(&mut self, yes: bool) {
        let Some(question) = self.questions.pop_front() else {
            return;
        };
        match question {
            Question::Setup {
                pane,
                repo,
                script,
                command,
                session,
            } => {
                if yes {
                    if let Err(err) = launch::trust(&repo, &script) {
                        self.say(format!("Could not save the trust: {err:#}"));
                    }
                }
                let line = if yes {
                    Some(with_setup(command))
                } else {
                    command
                };
                if let Some(pane) = self
                    .panes
                    .iter_mut()
                    .find(|p| p.id == pane && !p.is_exited())
                {
                    start(pane, line, session);
                }
            }
            Question::Remove(worktree) => {
                let path = launch::tilde(&worktree.path);
                if !yes {
                    self.say(format!("Kept worktree {path}"));
                } else {
                    match launch::remove_worktree(&worktree) {
                        Ok(()) => self.say(format!("Removed worktree {path}. Its branch stays.")),
                        Err(err) => self.say(format!("Could not remove {path}: {err}")),
                    }
                }
            }
        }
    }

    fn pump(&mut self, attached: Option<usize>, mirror: &mut dyn FnMut(&[u8])) -> Vec<usize> {
        self.tick = self.tick.wrapping_add(1);
        let now = Instant::now();
        for (i, pane) in self.panes.iter_mut().enumerate() {
            if attached == Some(i) {
                pane.read_available(Some(&mut *mirror));
            } else {
                pane.read_available(None);
            }
        }
        for i in 0..self.panes.len() {
            if self.panes[i].take_dropped_input() {
                self.say(format!(
                    "Pane {} is not reading its input. termoil dropped the rest of it.",
                    i + 1
                ));
            }
            if self.panes[i].take_screen_reset() {
                self.say(format!(
                    "Pane {} sent output that termoil could not read. termoil reset its screen.",
                    i + 1
                ));
            }
        }
        if self.tick % BRANCH_REFRESH_TICKS == 1 {
            for pane in &mut self.panes {
                pane.refresh_branch();
            }
            self.hooks_missing = hooks_missing();
        }
        for pane in &mut self.panes {
            if !pane.is_exited() {
                if let Some(code) = pty::reap(pane.child_pid) {
                    pane.mark_exited(code);
                }
            }
        }
        self.closing.retain(|pid| pty::reap(*pid).is_none());
        let mut newly = Vec::new();
        for (i, pane) in self.panes.iter_mut().enumerate() {
            let watching = attached == Some(i);
            if pane.hooked.is_some() && (pane.is_exited() || pane.shell_in_foreground()) {
                pane.hooked = None;
            }
            if pane.resumed.is_some() && (pane.hooked.is_some() || pane.resume_gave_up()) {
                pane.resumed = None;
            }
            let screen_prompts = pane
                .hooked
                .as_ref()
                .is_none_or(|h| h.agent.reads_prompts_from_screen());
            if pane.hooked.is_some() {
                pane.clear_signal();
            }
            if watching || pane.is_exited() {
                pane.clear_signal();
                self.prompts[i] = Prompt::Absent;
                if let Some(hooked) = pane.hooked.as_mut().filter(|_| watching) {
                    hooked.mark_seen(now);
                }
            } else if !screen_prompts {
                self.prompts[i] = Prompt::Absent;
            } else if pane.quiet() {
                let key = (pane.output_generation(), pane.size());
                let shown = match pane.watched {
                    Some((generation, size, shown)) if (generation, size) == key => shown,
                    _ => {
                        let shown = self
                            .watchdog
                            .needs_attention(&pane.cursor_line(), &pane.lines_near_cursor());
                        pane.watched = Some((key.0, key.1, shown));
                        shown
                    }
                };
                self.prompts[i] = match (shown, self.prompts[i]) {
                    (false, _) => Prompt::Absent,
                    (true, Prompt::Absent) => Prompt::Waiting,
                    (true, kept) => kept,
                };
            }
            let hooked_alert = pane.hooked.as_ref().is_some_and(agent::Hooked::alerting);
            let needs = !watching
                && (hooked_alert || pane.signal().is_some() || self.prompts[i] == Prompt::Waiting);

            self.attention[i] = needs;
            if needs {
                if self.attention_since[i].is_none() {
                    self.attention_since[i] = Some(self.tick);
                    self.metrics.attention(i);
                    self.events.alert(pane.id, &alert_reason(pane));
                    newly.push(i);
                }
            } else if self.attention_since[i].take().is_some() {
                self.events
                    .clear(pane.id, if watching { "seen" } else { "resolved" });
            }
        }
        self.finish_launches();
        let visible = self.visible();
        if let (false, Some(&first)) = (visible.contains(&self.selected), visible.first()) {
            self.selected = first;
        }
        if visible != self.laid_out && self.layout_due.is_none() {
            self.layout_due = Some(if self.filter { now + LAYOUT_WAIT } else { now });
        }
        if attached.is_none() && self.layout_due.is_some_and(|due| now >= due) {
            let (term_h, term_w) = self.size;
            self.resize_all_to_grid(term_h, term_w);
        }
        newly
    }

    pub fn resize_later(&mut self, term_h: u16, term_w: u16) {
        self.size = (term_h, term_w);
        self.layout_due = Some(Instant::now() + LAYOUT_WAIT);
    }

    pub fn frame_key(&self) -> Vec<u64> {
        let mut key = vec![self.selected as u64, self.panes.len() as u64];
        for pane in &self.panes {
            key.push(pane.id);
            key.push(pane.output_generation());
        }
        key
    }

    pub fn tile(&self, i: usize) -> Tile {
        let status = self.pane_status(i);
        match status.state {
            "exited" => Tile::Exited,
            "done" => Tile::Done,
            "error" => Tile::Error,
            "working" => Tile::Working,
            "waiting" if status.reason.as_deref() == Some(pty::FINISHED) => Tile::Done,
            "needs_you" | "waiting" => Tile::NeedsYou,
            _ => Tile::Idle,
        }
    }

    fn alert_text(&self, i: usize) -> String {
        let pane = &self.panes[i];
        let what = match pane.hooked.as_ref().map(|h| &h.state) {
            Some(agent::State::NeedsYou(agent::Need::Permission)) => "needs permission".to_string(),
            Some(agent::State::NeedsYou(agent::Need::Question)) => "has a question".to_string(),
            Some(agent::State::Done) => "finished".to_string(),
            Some(agent::State::Error(reason)) if !reason.is_empty() => {
                format!("stopped with an error: {reason}")
            }
            Some(agent::State::Error(_)) => "stopped with an error".to_string(),
            _ => {
                let reason = pane
                    .signal()
                    .filter(|s| *s != "bell" && !s.is_empty())
                    .map(|s| format!(": {s}"))
                    .unwrap_or_default();
                format!("needs input{reason}")
            }
        };
        format!("pane {} ({}) {what}", i + 1, pane.display_name())
    }

    fn notify(&self, newly: &[usize], bell: bool, out: &mut impl Write) {
        if newly.is_empty() || !self.config.notify.terminal() {
            return;
        }
        let mut text = String::new();
        for &i in newly {
            text.push_str(&format!("\x1b]9;termoil: {}\x1b\\", self.alert_text(i)));
        }
        if bell {
            text.push('\x07');
        }
        let _ = out.write_all(text.as_bytes());
    }

    fn apply_hook(&mut self, event: &agent::HookEvent) {
        let Some(pane) = self
            .panes
            .iter_mut()
            .find(|p| p.id == event.pane && !p.is_exited())
        else {
            return;
        };
        if agent::apply(&mut pane.hooked, event, Instant::now()) {
            if let Some(hooked) = &pane.hooked {
                self.events.state(pane.id, hooked.agent, &hooked.state);
            }
        }
    }

    pub fn pane_status(&self, i: usize) -> PaneStatus {
        let pane = &self.panes[i];
        let waiting = self.prompts[i] == Prompt::Waiting;
        let activity = pane.activity();
        if let pty::Activity::Exited(code) = activity {
            return PaneStatus {
                agent: None,
                state: "exited",
                reason: Some(code.to_string()),
                since: None,
            };
        }
        match &pane.hooked {
            Some(hooked) => {
                let (state, reason) = match (&hooked.state, activity) {
                    (_, _) if waiting => ("waiting", Some("prompt".to_string())),
                    (agent::State::Working, pty::Activity::Idle) => ("idle", None),
                    (state, _) => (state.name(), state.reason()),
                };
                PaneStatus {
                    agent: Some(hooked.agent),
                    state,
                    reason,
                    since: Some(hooked.since),
                }
            }
            None if self.attention[i] => PaneStatus {
                agent: None,
                state: "waiting",
                reason: Some(
                    pane.signal()
                        .filter(|s| *s != "bell" && !s.is_empty())
                        .unwrap_or("prompt")
                        .to_string(),
                ),
                since: None,
            },
            None => PaneStatus {
                agent: None,
                state: match activity {
                    pty::Activity::Working => "working",
                    _ => "idle",
                },
                reason: None,
                since: None,
            },
        }
    }

    fn status_json(&self) -> serde_json::Value {
        let panes: Vec<serde_json::Value> = (0..self.panes.len())
            .map(|i| {
                let pane = &self.panes[i];
                let status = self.pane_status(i);
                serde_json::json!({
                    "number": i + 1,
                    "id": pane.id,
                    "name": pane.name,
                    "label": pane.label(),
                    "agent": status.agent.map(agent::Agent::name),
                    "state": status.state,
                    "reason": status.reason,
                    "seconds": status.since.map(|s| s.elapsed().as_secs()),
                    "attention": self.attention[i],
                    "branch": pane.branch(),
                    "cwd": pane.current_dir(),
                    "worktree": pane.worktree.as_ref().map(|w| &w.path),
                    "session": pane.hooked.as_ref().and_then(|h| h.session.clone()),
                })
            })
            .collect();
        serde_json::json!({ "version": env!("CARGO_PKG_VERSION"), "panes": panes })
    }

    fn snapshot(&self) -> Vec<session::Saved> {
        self.panes
            .iter()
            .filter(|p| !p.is_exited())
            .map(|pane| {
                let bound = pane
                    .hooked
                    .as_ref()
                    .and_then(|h| h.session.clone().map(|s| (h.agent, s)))
                    .or_else(|| pane.resumed.clone());
                session::Saved {
                    name: pane.name.clone(),
                    worktree: pane.worktree.clone(),
                    cwd: pane.current_dir(),
                    agent: bound.as_ref().map(|(agent, _)| *agent),
                    session: bound.map(|(_, session)| session),
                }
            })
            .collect()
    }

    fn restore(&mut self, saved: &[session::Saved], term_h: u16, term_w: u16) {
        for entry in saved
            .iter()
            .take(MAX_PANES.saturating_sub(self.panes.len()))
        {
            let mut pane = match self.new_pane(24, 80, &entry.cwd) {
                Ok(pane) => pane,
                Err(err) => {
                    self.say(format!("Could not restore a pane: {err}"));
                    continue;
                }
            };
            pane.name = entry.name.clone();
            pane.worktree = entry.worktree.clone();
            if let (Some(agent), Some(session)) = (entry.agent, entry.session.as_deref()) {
                if agent::valid_session(session) {
                    pane.type_when_ready(
                        format!("{}\r", agent.resume_command(session)).into_bytes(),
                    );
                    pane.resumed = Some((agent, session.to_string()));
                }
            }
            self.push_pane(pane);
        }
        self.resize_all_to_grid(term_h, term_w);
        self.say(format!("Restored {} panes", saved.len()));
    }

    fn push_pane(&mut self, pane: Pane) {
        self.panes.push(pane);
        self.attention.push(false);
        self.attention_since.push(None);
        self.prompts.push(Prompt::Absent);
        self.selected = self.panes.len() - 1;
    }

    fn resize_all_to_grid(&mut self, term_h: u16, term_w: u16) {
        self.size = (term_h, term_w);
        self.layout_due = None;
        let visible = self.visible();
        let sizes = Self::grid_inner_sizes(term_h, term_w, visible.len());
        for (&i, (rows, cols)) in visible.iter().zip(sizes) {
            self.panes[i].resize(rows, cols);
        }
        self.laid_out = visible;
    }

    fn close_selected_pane(&mut self, term_h: u16, term_w: u16) {
        let idx = self.selected;
        self.stop_pane(idx);
        let note = match self.panes[idx].worktree.clone() {
            Some(worktree) if launch::worktree_clean(&worktree) => {
                self.questions.push_back(Question::Remove(worktree));
                None
            }
            Some(worktree) => Some(format!(
                "Closed pane {}. Kept worktree {}: it has changes.",
                idx + 1,
                launch::tilde(&worktree.path)
            )),
            None => Some(format!("Closed pane {}", idx + 1)),
        };
        self.panes.remove(idx);
        self.attention.remove(idx);
        self.attention_since.remove(idx);
        self.prompts.remove(idx);
        if self.selected >= self.panes.len() {
            self.selected = self.panes.len().saturating_sub(1);
        }
        self.resize_all_to_grid(term_h, term_w);
        if let Some(note) = note {
            self.say(note);
        }
    }

    fn restart_selected_pane(&mut self, term_h: u16, term_w: u16) {
        let idx = self.selected;
        let sizes = Self::grid_inner_sizes(term_h, term_w, self.panes.len());
        let (rows, cols) = sizes.get(idx).copied().unwrap_or((24, 80));
        let cwd = self.panes[idx].cwd.clone();
        match self.new_pane(rows, cols, &cwd) {
            Ok(mut new_pane) => {
                new_pane.name = self.panes[idx].name.take();
                new_pane.worktree = self.panes[idx].worktree.take();
                self.stop_pane(idx);
                self.panes[idx] = new_pane;
                self.attention[idx] = false;
                self.attention_since[idx] = None;
                self.prompts[idx] = Prompt::Absent;
                self.say(format!("Restarted pane {}", idx + 1));
            }
            Err(err) => self.say(format!("Restart failed: {err}")),
        }
    }

    pub fn attention_queue(&self) -> Vec<usize> {
        let mut queue: Vec<(u64, usize)> = self
            .attention
            .iter()
            .enumerate()
            .filter(|(_, needs)| **needs)
            .map(|(idx, _)| (self.attention_since[idx].unwrap_or(self.tick), idx))
            .collect();
        queue.sort_unstable();
        queue.into_iter().map(|(_, idx)| idx).collect()
    }

    fn focus_attention(&mut self, forward: bool) {
        let queue = self.attention_queue();
        if queue.is_empty() {
            self.say("No pane is waiting for input");
            return;
        }
        let len = queue.len();
        self.selected = match queue.iter().position(|&idx| idx == self.selected) {
            Some(pos) if forward => queue[(pos + 1) % len],
            Some(pos) => queue[(pos + len - 1) % len],
            None if forward => queue[0],
            None => queue[len - 1],
        };
    }

    fn stop_pane(&mut self, idx: usize) {
        let pane = &self.panes[idx];
        if !pane.is_exited() {
            pane.terminate();
            self.closing.push(pane.child_pid);
        }
    }

    fn acknowledge_selected_attention(&mut self) {
        let idx = self.selected;
        if self.prompts[idx] == Prompt::Waiting {
            self.prompts[idx] = Prompt::Dismissed;
        }
        let pane = &mut self.panes[idx];
        pane.clear_signal();
        if let Some(hooked) = pane.hooked.as_mut() {
            hooked.dismiss(Instant::now());
        }
        if self.attention_since[idx].take().is_some() {
            self.events.clear(pane.id, "dismissed");
        }
        self.attention[idx] = false;
    }

    fn navigate(&mut self, direction: KeyCode) {
        let visible = self.visible();
        let count = visible.len();
        let Some(at) = visible.iter().position(|&i| i == self.selected) else {
            return;
        };
        let (_rows, cols) = ui::grid_dimensions(count);
        let cur_row = at / cols;
        let cur_col = at % cols;

        let (new_row, new_col) = match direction {
            KeyCode::Up => (cur_row.saturating_sub(1), cur_col),
            KeyCode::Down => (cur_row + 1, cur_col),
            KeyCode::Left => (cur_row, cur_col.saturating_sub(1)),
            KeyCode::Right => (cur_row, cur_col + 1),
            _ => return,
        };

        let mut new_idx = new_row * cols + new_col;
        if new_idx >= count && new_row * cols < count {
            new_idx = count - 1;
        }
        if new_idx < count {
            self.selected = visible[new_idx];
        }
    }

    fn cycle(&mut self, forward: bool) {
        let visible = self.visible();
        let len = visible.len();
        if len == 0 {
            return;
        }
        let at = visible
            .iter()
            .position(|&i| i == self.selected)
            .unwrap_or(0);
        self.selected = visible[if forward {
            (at + 1) % len
        } else {
            (at + len - 1) % len
        }];
    }

    fn handle_key(&mut self, key: KeyEvent, term_h: u16, term_w: u16) -> Action {
        let pending = self.confirm.take();
        let confirmed = |what: Confirm| matches!(pending, Some((p, at)) if p == what && at.elapsed() < CONFIRM_WINDOW);
        let has_panes = !self.visible().is_empty();
        if self.help {
            self.help = false;
            return Action::None;
        }
        if let Some(dialog) = self.dialog.as_mut() {
            match dialog.key(key.code, key.modifiers) {
                launch::Outcome::Open => {}
                launch::Outcome::Cancel => self.dialog = None,
                launch::Outcome::Submit(request) => {
                    self.dialog = None;
                    self.submit(request);
                }
            }
            return Action::None;
        }
        if let Some(buffer) = self.rename.as_mut() {
            match key.code {
                KeyCode::Enter => {
                    let name = buffer.trim().to_string();
                    self.rename = None;
                    if let Some(pane) = self.panes.get_mut(self.selected) {
                        pane.name = (!name.is_empty()).then_some(name);
                    }
                }
                KeyCode::Esc => self.rename = None,
                KeyCode::Backspace => {
                    buffer.pop();
                }
                KeyCode::Char(c)
                    if !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                        && buffer.chars().count() < NAME_MAX =>
                {
                    buffer.push(c);
                }
                _ => {}
            }
            return Action::None;
        }
        if !self.questions.is_empty() {
            match key.code {
                KeyCode::Char('y') => {
                    self.answer(true);
                    return Action::None;
                }
                KeyCode::Esc => {
                    self.answer(false);
                    return Action::None;
                }
                _ => {}
            }
        }
        match key.code {
            KeyCode::Char('q') => return Action::Leave,
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Action::Leave;
            }
            KeyCode::Char('Q') => {
                if self.live_pane_count() == 0 || confirmed(Confirm::Stop) {
                    return Action::Stop;
                }
                self.confirm = Some((Confirm::Stop, Instant::now()));
            }
            KeyCode::Char('n') => self.open_dialog(),
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('f') => {
                self.filter = !self.filter;
                self.layout_due = Some(Instant::now());
                if self.filter && self.visible().is_empty() {
                    self.say("No pane is waiting for you. Press f to show every pane.");
                }
            }
            KeyCode::Char('x') if has_panes => {
                if self.panes[self.selected].is_exited() || confirmed(Confirm::Close) {
                    self.close_selected_pane(term_h, term_w);
                } else {
                    self.confirm = Some((Confirm::Close, Instant::now()));
                }
            }
            KeyCode::Char('r') if has_panes => {
                if self.panes[self.selected].is_exited() || confirmed(Confirm::Restart) {
                    self.restart_selected_pane(term_h, term_w);
                } else {
                    self.confirm = Some((Confirm::Restart, Instant::now()));
                }
            }
            KeyCode::Char(',') if has_panes => {
                self.rename = Some(self.panes[self.selected].name.clone().unwrap_or_default());
            }
            KeyCode::Char(']') => self.focus_attention(true),
            KeyCode::Char('[') => self.focus_attention(false),
            KeyCode::Char('a') if has_panes => self.acknowledge_selected_attention(),
            KeyCode::Char('g') => match self.attention_queue().first() {
                Some(&idx) => {
                    self.selected = idx;
                    return Action::Attach(idx);
                }
                None => self.say("No pane is waiting for input"),
            },
            KeyCode::Char(c @ '1'..='9') => {
                let idx = (c as u8 - b'1') as usize;
                if idx < self.panes.len() {
                    self.selected = idx;
                    return Action::Attach(idx);
                }
            }
            KeyCode::Enter if has_panes => return Action::Attach(self.selected),
            KeyCode::Tab => self.cycle(true),
            KeyCode::BackTab => self.cycle(false),
            KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right if has_panes => {
                self.navigate(key.code);
            }
            KeyCode::Char('k') if has_panes => self.navigate(KeyCode::Up),
            KeyCode::Char('j') if has_panes => self.navigate(KeyCode::Down),
            KeyCode::Char('h') if has_panes => self.navigate(KeyCode::Left),
            KeyCode::Char('l') if has_panes => self.navigate(KeyCode::Right),
            _ => {}
        }
        Action::None
    }

    fn paste(&mut self, text: &str) {
        if let Some(dialog) = self.dialog.as_mut() {
            dialog.paste(text);
            return;
        }
        match self.rename.as_mut() {
            Some(buffer) => {
                let room = NAME_MAX.saturating_sub(buffer.chars().count());
                buffer.extend(text.chars().filter(|c| !c.is_control()).take(room));
            }
            None => self.say("Paste ignored. Attach to a pane first."),
        }
    }

    fn handle_mouse(&mut self, mouse: MouseEvent, term_h: u16, term_w: u16) -> Action {
        if mouse.kind != MouseEventKind::Down(MouseButton::Left) {
            return Action::None;
        }
        if self.dialog.is_some() || self.help {
            return Action::None;
        }
        let region = ui::panes_region(Rect::new(0, 0, term_w, term_h));
        let visible = self.visible();
        let clicked = ui::compute_pane_areas(region, visible.len())
            .iter()
            .position(|a| a.contains(Position::new(mouse.column, mouse.row)));
        let Some(idx) = clicked.map(|k| visible[k]) else {
            return Action::None;
        };
        self.selected = idx;
        let double = matches!(self.last_click, Some((prev, at)) if prev == idx && at.elapsed() < DOUBLE_CLICK);
        if double {
            self.last_click = None;
            return Action::Attach(idx);
        }
        self.last_click = Some((idx, Instant::now()));
        Action::None
    }

    fn forward(&mut self, idx: usize, bytes: &[u8]) {
        let pane = &mut self.panes[idx];
        self.metrics.key_sent(idx, pane.output_generation());
        if let Some(hooked) = pane
            .hooked
            .as_mut()
            .filter(|_| !only_terminal_reports(bytes))
        {
            hooked.answered(Instant::now());
        }
        pane.write_bytes(bytes);
    }

    fn poll_echo(&mut self) {
        let panes = &self.panes;
        self.metrics
            .poll_echo(|idx| panes.get(idx).map(Pane::output_generation));
    }

    fn record_frame(&mut self, started: Instant) {
        self.metrics.frame(started.elapsed());
        self.poll_echo();
    }
}

fn only_terminal_reports(mut bytes: &[u8]) -> bool {
    if bytes.is_empty() {
        return false;
    }
    while !bytes.is_empty() {
        let Some(rest) = bytes.strip_prefix(b"\x1b[") else {
            return false;
        };
        bytes = match rest {
            [b'I' | b'O', rest @ ..] => rest,
            [b'M', _, _, _, rest @ ..] => rest,
            [b'<', rest @ ..] => match rest.iter().position(|b| matches!(b, b'M' | b'm')) {
                Some(end) if rest[..end].iter().all(|b| b.is_ascii_digit() || *b == b';') => {
                    &rest[end + 1..]
                }
                _ => return false,
            },
            _ => return false,
        };
    }
    true
}

fn alert_reason(pane: &Pane) -> String {
    match &pane.hooked {
        Some(hooked) => match hooked.state.reason() {
            Some(reason) => format!("{}:{reason}", hooked.state.name()),
            None => hooked.state.name().to_string(),
        },
        None => pane.signal().unwrap_or("prompt").to_string(),
    }
}

fn encode_key(key: KeyCode, modifiers: KeyModifiers) -> Option<Vec<u8>> {
    let bytes = match key {
        KeyCode::Char(c) => {
            let bytes = if modifiers.contains(KeyModifiers::CONTROL) && c.is_ascii() {
                vec![(c as u8) & 0x1f]
            } else {
                c.to_string().into_bytes()
            };
            with_alt_prefix(bytes, modifiers)
        }
        KeyCode::Enter => {
            if modifiers.contains(KeyModifiers::SHIFT)
                && !modifiers.intersects(KeyModifiers::ALT | KeyModifiers::CONTROL)
            {
                vec![b'\n']
            } else {
                with_alt_prefix(vec![b'\r'], modifiers)
            }
        }
        KeyCode::Backspace => with_alt_prefix(vec![127], modifiers),
        KeyCode::Tab => with_alt_prefix(vec![b'\t'], modifiers),
        KeyCode::BackTab => vec![27, 91, 90],
        KeyCode::Up => csi_cursor_key('A', modifiers),
        KeyCode::Down => csi_cursor_key('B', modifiers),
        KeyCode::Right => csi_cursor_key('C', modifiers),
        KeyCode::Left => csi_cursor_key('D', modifiers),
        KeyCode::Esc => vec![27],
        KeyCode::PageUp => csi_tilde_key(5, modifiers),
        KeyCode::PageDown => csi_tilde_key(6, modifiers),
        KeyCode::Home => csi_cursor_key('H', modifiers),
        KeyCode::End => csi_cursor_key('F', modifiers),
        KeyCode::Delete => csi_tilde_key(3, modifiers),
        KeyCode::Insert => csi_tilde_key(2, modifiers),
        KeyCode::F(n) if (1..=4).contains(&n) => {
            let base = match n {
                1 => 'P',
                2 => 'Q',
                3 => 'R',
                _ => 'S',
            };
            if xterm_modifier_param(modifiers) > 1 {
                format!("\x1b[1;{}{}", xterm_modifier_param(modifiers), base).into_bytes()
            } else {
                format!("\x1bO{}", base).into_bytes()
            }
        }
        KeyCode::F(n) if (5..=12).contains(&n) => {
            let code = match n {
                5 => 15,
                6 => 17,
                7 => 18,
                8 => 19,
                9 => 20,
                10 => 21,
                11 => 23,
                _ => 24,
            };
            csi_tilde_key(code, modifiers)
        }
        _ => return None,
    };
    Some(bytes)
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let inside_pane = std::env::var_os(pty::PANE_ENV).is_some();
    let message = match cli.command {
        Some(Command::Notify { agent, event }) => {
            hooks::notify(agent, &event);
            return Ok(());
        }
        Some(Command::Server { restore }) => return server::run(&proto::socket_path()?, restore),
        Some(Command::Kill) => {
            if inside_pane {
                let detach = config::Config::load().unwrap_or_default().detach.label();
                bail!("termoil kill does not run inside a termoil pane. Press {detach}, then Q Q to stop termoil.");
            }
            client::kill(&proto::socket_path()?)?
        }
        Some(Command::Status { json }) => client::status(&proto::socket_path()?, json)?,
        Some(Command::Setup { uninstall, yes }) => hooks::setup(uninstall, yes)?,
        Some(Command::Doctor) => doctor::run(proto::socket_path()),
        Some(Command::Stats) => events::stats()?,
        None => {
            if inside_pane {
                let detach = config::Config::load().unwrap_or_default().detach.label();
                bail!("termoil already runs this pane. Press {detach} to go back to it.");
            }
            config::Config::load()?;
            let socket = proto::socket_path()?;
            let original_hook = std::panic::take_hook();
            std::panic::set_hook(Box::new(move |panic_info| {
                client::restore_terminal();
                original_hook(panic_info);
            }));
            client::run(&socket)?
        }
    };
    if !message.is_empty() {
        println!("{message}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{encode_key, only_terminal_reports};
    use crossterm::event::{KeyCode, KeyModifiers};

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Vec<u8> {
        encode_key(code, modifiers).expect("key has an encoding")
    }

    #[test]
    fn plain_and_control_chars() {
        assert_eq!(key(KeyCode::Char('a'), KeyModifiers::NONE), b"a");
        assert_eq!(key(KeyCode::Char('c'), KeyModifiers::CONTROL), [0x03]);
        assert_eq!(key(KeyCode::Char('é'), KeyModifiers::NONE), "é".as_bytes());
        assert_eq!(
            key(KeyCode::Char('é'), KeyModifiers::CONTROL),
            "é".as_bytes()
        );
    }

    #[test]
    fn alt_prefixes_escape() {
        assert_eq!(key(KeyCode::Char('x'), KeyModifiers::ALT), b"\x1bx");
        assert_eq!(key(KeyCode::Backspace, KeyModifiers::ALT), b"\x1b\x7f");
        assert_eq!(
            key(
                KeyCode::Char('c'),
                KeyModifiers::ALT | KeyModifiers::CONTROL
            ),
            b"\x1b\x03"
        );
    }

    #[test]
    fn enter_variants() {
        assert_eq!(key(KeyCode::Enter, KeyModifiers::NONE), b"\r");
        assert_eq!(key(KeyCode::Enter, KeyModifiers::SHIFT), b"\n");
        assert_eq!(key(KeyCode::Enter, KeyModifiers::ALT), b"\x1b\r");
    }

    #[test]
    fn cursor_keys_with_modifiers() {
        assert_eq!(key(KeyCode::Up, KeyModifiers::NONE), b"\x1b[A");
        assert_eq!(key(KeyCode::Up, KeyModifiers::SHIFT), b"\x1b[1;2A");
        assert_eq!(key(KeyCode::Left, KeyModifiers::CONTROL), b"\x1b[1;5D");
        assert_eq!(
            key(
                KeyCode::End,
                KeyModifiers::SHIFT | KeyModifiers::ALT | KeyModifiers::CONTROL
            ),
            b"\x1b[1;8F"
        );
        assert_eq!(key(KeyCode::BackTab, KeyModifiers::SHIFT), b"\x1b[Z");
    }

    #[test]
    fn tilde_and_function_keys() {
        assert_eq!(key(KeyCode::PageUp, KeyModifiers::NONE), b"\x1b[5~");
        assert_eq!(key(KeyCode::Delete, KeyModifiers::CONTROL), b"\x1b[3;5~");
        assert_eq!(key(KeyCode::F(1), KeyModifiers::NONE), b"\x1bOP");
        assert_eq!(key(KeyCode::F(4), KeyModifiers::SHIFT), b"\x1b[1;2S");
        assert_eq!(key(KeyCode::F(5), KeyModifiers::NONE), b"\x1b[15~");
        assert_eq!(key(KeyCode::F(12), KeyModifiers::ALT), b"\x1b[24;3~");
    }

    #[test]
    fn unsupported_keys_have_no_encoding() {
        assert_eq!(encode_key(KeyCode::F(13), KeyModifiers::NONE), None);
        assert_eq!(encode_key(KeyCode::CapsLock, KeyModifiers::NONE), None);
    }

    #[test]
    fn terminal_reports_are_not_answers() {
        assert!(only_terminal_reports(b"\x1b[O\x1b[I"));
        assert!(only_terminal_reports(b"\x1b[<35;10;5M\x1b[<0;1;1m"));
        assert!(only_terminal_reports(b"\x1b[M !!"));
        for input in [&b"y"[..], b"\r", b"\x1b[B", b"\x1b", b"\x1b[O1", b""] {
            assert!(!only_terminal_reports(input), "{input:?}");
        }
    }
}
