mod attach;
mod metrics;
mod pty;
mod scan;
mod ui;
mod watchdog;

use anyhow::Result;
use clap::Parser;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode,
        KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use pty::Pane;
use ratatui::prelude::*;
use std::io;
use std::time::{Duration, Instant};

const UI_POLL_MS: u64 = 16;
const MAX_PANES: usize = 16;
const NAME_MAX: usize = 40;
const BRANCH_REFRESH_TICKS: u64 = 60;
const CONFIRM_WINDOW: Duration = Duration::from_secs(2);
const MESSAGE_TTL: Duration = Duration::from_secs(3);
const DOUBLE_CLICK: Duration = Duration::from_millis(400);

#[derive(Parser)]
#[command(
    name = "termoil",
    version,
    about = "Less friction for your multi-agent workflow"
)]
struct Cli {}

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
    Quit,
    Close,
    Restart,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Prompt {
    Absent,
    Waiting,
    Dismissed,
}

enum Action {
    None,
    Quit,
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
    metrics: metrics::Metrics,
}

impl App {
    fn new(metrics: metrics::Metrics) -> Self {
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
            metrics,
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

    fn spawn_shell(&mut self, term_h: u16, term_w: u16) -> Result<()> {
        let sizes = Self::grid_inner_sizes(term_h, term_w, self.panes.len() + 1);
        let (rows, cols) = sizes.last().copied().unwrap_or((24, 80));
        let pane = Pane::spawn_shell(rows, cols)?;
        self.panes.push(pane);
        self.attention.push(false);
        self.attention_since.push(None);
        self.prompts.push(Prompt::Absent);
        self.selected = self.panes.len() - 1;
        self.resize_all_to_grid(term_h, term_w);
        Ok(())
    }

    fn pump(&mut self, attached: Option<usize>, mirror: &mut dyn FnMut(&[u8])) -> Vec<usize> {
        self.tick = self.tick.wrapping_add(1);
        for (i, pane) in self.panes.iter_mut().enumerate() {
            if attached == Some(i) {
                pane.read_available(Some(&mut *mirror));
            } else {
                pane.read_available(None);
            }
        }
        if self.tick % BRANCH_REFRESH_TICKS == 1 {
            for pane in &mut self.panes {
                pane.refresh_branch();
            }
        }
        for (pid, code) in pty::reap_exited_children() {
            if let Some(pane) = self.panes.iter_mut().find(|p| p.child_pid == pid) {
                pane.mark_exited(code);
            }
        }
        let mut newly = Vec::new();
        for (i, pane) in self.panes.iter_mut().enumerate() {
            let watching = attached == Some(i);
            if watching || pane.is_exited() {
                pane.clear_signal();
                self.prompts[i] = Prompt::Absent;
            } else if pane.quiet() {
                let shown = self
                    .watchdog
                    .needs_attention(&pane.cursor_line(), &pane.lines_near_cursor());
                self.prompts[i] = match (shown, self.prompts[i]) {
                    (false, _) => Prompt::Absent,
                    (true, Prompt::Absent) => Prompt::Waiting,
                    (true, kept) => kept,
                };
            }
            let needs = pane.signal().is_some() || self.prompts[i] == Prompt::Waiting;

            self.attention[i] = needs;
            if needs {
                if self.attention_since[i].is_none() {
                    self.attention_since[i] = Some(self.tick);
                    self.metrics.attention(i);
                    newly.push(i);
                }
            } else {
                self.attention_since[i] = None;
            }
        }
        newly
    }

    fn notify(&self, newly: &[usize], bell: bool) {
        if newly.is_empty() {
            return;
        }
        let mut out = String::new();
        for &i in newly {
            let pane = &self.panes[i];
            let reason = pane
                .signal()
                .filter(|s| *s != "bell" && !s.is_empty())
                .map(|s| format!(": {s}"))
                .unwrap_or_default();
            out.push_str(&format!(
                "\x1b]9;termoil: pane {} ({}) needs input{reason}\x1b\\",
                i + 1,
                pane.display_name()
            ));
        }
        if bell {
            out.push('\x07');
        }
        attach::write_stdout(out.as_bytes());
    }

    fn resize_all_to_grid(&mut self, term_h: u16, term_w: u16) {
        let sizes = Self::grid_inner_sizes(term_h, term_w, self.panes.len());
        for (pane, (rows, cols)) in self.panes.iter_mut().zip(sizes) {
            pane.resize(rows, cols);
        }
    }

    fn close_selected_pane(&mut self, term_h: u16, term_w: u16) {
        let idx = self.selected;
        self.panes[idx].terminate();
        self.panes.remove(idx);
        self.attention.remove(idx);
        self.attention_since.remove(idx);
        self.prompts.remove(idx);
        if self.selected >= self.panes.len() {
            self.selected = self.panes.len().saturating_sub(1);
        }
        self.resize_all_to_grid(term_h, term_w);
        self.say(format!("Closed pane {}", idx + 1));
    }

    fn restart_selected_pane(&mut self, term_h: u16, term_w: u16) {
        let idx = self.selected;
        let sizes = Self::grid_inner_sizes(term_h, term_w, self.panes.len());
        let (rows, cols) = sizes.get(idx).copied().unwrap_or((24, 80));
        match Pane::spawn_shell(rows, cols) {
            Ok(mut new_pane) => {
                new_pane.name = self.panes[idx].name.take();
                self.panes[idx].terminate();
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

    fn acknowledge_selected_attention(&mut self) {
        let idx = self.selected;
        if self.prompts[idx] == Prompt::Waiting {
            self.prompts[idx] = Prompt::Dismissed;
        }
        self.panes[idx].clear_signal();
        self.attention[idx] = false;
        self.attention_since[idx] = None;
    }

    fn navigate(&mut self, direction: KeyCode) {
        let count = self.panes.len();
        let (_rows, cols) = ui::grid_dimensions(count);
        let cur_row = self.selected / cols;
        let cur_col = self.selected % cols;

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
            self.selected = new_idx;
        }
    }

    fn handle_key(&mut self, key: KeyEvent, term_h: u16, term_w: u16) -> Action {
        let pending = self.confirm.take();
        let confirmed = |what: Confirm| matches!(pending, Some((p, at)) if p == what && at.elapsed() < CONFIRM_WINDOW);
        let has_panes = !self.panes.is_empty();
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
        match key.code {
            KeyCode::Char('q') => {
                if self.live_pane_count() == 0 || confirmed(Confirm::Quit) {
                    return Action::Quit;
                }
                self.confirm = Some((Confirm::Quit, Instant::now()));
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if self.live_pane_count() == 0 || confirmed(Confirm::Quit) {
                    return Action::Quit;
                }
                self.confirm = Some((Confirm::Quit, Instant::now()));
            }
            KeyCode::Char('n') => {
                if self.panes.len() >= MAX_PANES {
                    self.say(format!("termoil shows at most {MAX_PANES} panes"));
                } else if let Err(err) = self.spawn_shell(term_h, term_w) {
                    self.say(format!("Could not start a shell: {err}"));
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
            KeyCode::Char(c @ '1'..='9') => {
                let idx = (c as u8 - b'1') as usize;
                if idx < self.panes.len() {
                    self.selected = idx;
                    return Action::Attach(idx);
                }
            }
            KeyCode::Enter if has_panes => return Action::Attach(self.selected),
            KeyCode::Tab if has_panes => self.selected = (self.selected + 1) % self.panes.len(),
            KeyCode::BackTab if has_panes => {
                self.selected = (self.selected + self.panes.len() - 1) % self.panes.len();
            }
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
        let region = ui::panes_region(Rect::new(0, 0, term_w, term_h));
        let clicked = ui::compute_pane_areas(region, self.panes.len())
            .iter()
            .position(|a| a.contains(Position::new(mouse.column, mouse.row)));
        let Some(idx) = clicked else {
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

    fn key_sent(&mut self, idx: usize) {
        let generation = self.panes[idx].output_generation();
        self.metrics.key_sent(idx, generation);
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

fn restore_terminal() {
    let _ = disable_raw_mode();
    attach::write_stdout(attach::RESET);
    let _ = execute!(
        io::stdout(),
        DisableMouseCapture,
        LeaveAlternateScreen,
        crossterm::cursor::Show
    );
}

fn main() -> Result<()> {
    Cli::parse();
    let metrics = metrics::Metrics::from_env()?;

    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        restore_terminal();
        original_hook(panic_info);
    }));

    enable_raw_mode()?;
    execute!(
        io::stdout(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    let backend = CrosstermBackend::new(io::stdout());
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut app = App::new(metrics);
    let result = run(&mut terminal, &mut app);
    restore_terminal();
    result
}

fn run<B: Backend + io::Write>(terminal: &mut Terminal<B>, app: &mut App) -> Result<()> {
    loop {
        let frame_started = Instant::now();
        let newly = app.pump(None, &mut |_| {});
        terminal.draw(|f| ui::draw(f, app))?;
        app.record_frame(frame_started);
        app.notify(&newly, false);

        if !event::poll(Duration::from_millis(UI_POLL_MS))? {
            continue;
        }
        let size = terminal.size()?;
        let action = match event::read()? {
            Event::Resize(w, h) => {
                app.resize_all_to_grid(h, w);
                Action::None
            }
            Event::Key(key) if key.kind == KeyEventKind::Press => {
                app.handle_key(key, size.height, size.width)
            }
            Event::Mouse(mouse) => app.handle_mouse(mouse, size.height, size.width),
            Event::Paste(text) => {
                app.paste(&text);
                Action::None
            }
            _ => Action::None,
        };
        match action {
            Action::None => {}
            Action::Quit => return Ok(()),
            Action::Attach(idx) => {
                if let attach::End::InputClosed = attach::run(terminal, app, idx)? {
                    return Ok(());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::encode_key;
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
}
