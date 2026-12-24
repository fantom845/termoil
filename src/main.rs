mod metrics;
mod pty;
mod ui;
mod watchdog;

use anyhow::Result;
use clap::Parser;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEventKind, KeyModifiers,
        MouseEvent, MouseEventKind,
    },
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
use pty::Pane;
use ratatui::prelude::*;
use std::io;
use std::time::{Duration, Instant};

const UI_POLL_MS: u64 = 16;

#[derive(Parser)]
#[command(
    name = "termoil",
    version,
    about = "Less friction for your multi-agent workflow"
)]
struct Cli {}

fn mouse_modifier_bits(modifiers: KeyModifiers) -> u8 {
    let mut bits = 0;
    if modifiers.contains(KeyModifiers::SHIFT) {
        bits |= 4;
    }
    if modifiers.contains(KeyModifiers::ALT) {
        bits |= 8;
    }
    if modifiers.contains(KeyModifiers::CONTROL) {
        bits |= 16;
    }
    bits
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

fn encode_xterm_mouse(
    encoding: vt100::MouseProtocolEncoding,
    cb: u8,
    x: u16,
    y: u16,
    release: bool,
) -> Option<Vec<u8>> {
    match encoding {
        vt100::MouseProtocolEncoding::Sgr => {
            let suffix = if release { 'm' } else { 'M' };
            Some(format!("\x1b[<{};{};{}{}", cb, x, y, suffix).into_bytes())
        }
        vt100::MouseProtocolEncoding::Default | vt100::MouseProtocolEncoding::Utf8 => {
            let cb_enc = cb.checked_add(32)?;
            let x_enc = u8::try_from(x).ok()?.checked_add(32)?;
            let y_enc = u8::try_from(y).ok()?.checked_add(32)?;
            Some(vec![0x1b, b'[', b'M', cb_enc, x_enc, y_enc])
        }
    }
}

fn zoom_inner_size(term_h: u16, term_w: u16) -> (u16, u16) {
    (
        term_h.saturating_sub(3).max(1),
        term_w.saturating_sub(2).max(1),
    )
}

pub struct App {
    pub panes: Vec<Pane>,
    pub selected: usize,
    pub zoomed: bool,
    pub mouse_capture_enabled: bool,
    pub watchdog: watchdog::Watchdog,
    pub attention: Vec<bool>,
    pub tick: u64,
    pub scroll_offset: u16,
    attention_since: Vec<Option<u64>>,
    acknowledged_generation: Vec<Option<u64>>,
    metrics: metrics::Metrics,
}

impl App {
    fn new(metrics: metrics::Metrics) -> Self {
        Self {
            panes: Vec::new(),
            selected: 0,
            zoomed: false,
            mouse_capture_enabled: true,
            watchdog: watchdog::Watchdog::new(),
            attention: Vec::new(),
            tick: 0,
            scroll_offset: 0,
            attention_since: Vec::new(),
            acknowledged_generation: Vec::new(),
            metrics,
        }
    }

    fn spawn_shell(&mut self, rows: u16, cols: u16) -> Result<()> {
        let pane = Pane::spawn_shell(rows, cols)?;
        self.panes.push(pane);
        self.attention.push(false);
        self.attention_since.push(None);
        self.acknowledged_generation.push(None);
        self.selected = self.panes.len() - 1;
        Ok(())
    }

    fn read_pty_output(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        for pane in &mut self.panes {
            pane.read_available();
        }
        pty::reap_exited_children();
        for (i, pane) in self.panes.iter().enumerate() {
            if self.zoomed && i == self.selected {
                self.attention[i] = false;
                self.attention_since[i] = None;
                continue;
            }
            if !pane.quiet() {
                continue;
            }
            let raw_attention = self
                .watchdog
                .needs_attention(&pane.cursor_line(), &pane.lines_near_cursor());
            let generation = pane.output_generation();
            let suppressed =
                self.acknowledged_generation.get(i).copied().flatten() == Some(generation);
            let effective_attention = raw_attention && !suppressed;

            self.attention[i] = effective_attention;
            if effective_attention {
                if self.attention_since[i].is_none() {
                    self.attention_since[i] = Some(self.tick);
                    self.metrics.attention(i);
                }
            } else {
                self.attention_since[i] = None;
                if !raw_attention {
                    self.acknowledged_generation[i] = None;
                }
            }
        }
    }

    fn resize_all_to_grid(&mut self, term_h: u16, term_w: u16) {
        if self.panes.is_empty() {
            return;
        }
        let main_h = term_h.saturating_sub(1);
        let areas = ui::compute_pane_areas(
            Rect::new(0, 7, term_w, main_h.saturating_sub(7)),
            self.panes.len(),
        );
        for (i, pane) in self.panes.iter_mut().enumerate() {
            if let Some(area) = areas.get(i) {
                pane.resize(area.height.saturating_sub(2), area.width.saturating_sub(2));
            }
        }
    }

    fn selected_grid_inner_size(&self, term_h: u16, term_w: u16) -> (u16, u16) {
        if self.panes.is_empty() {
            return (24, 80);
        }
        let main_h = term_h.saturating_sub(1);
        let areas = ui::compute_pane_areas(
            Rect::new(0, 7, term_w, main_h.saturating_sub(7)),
            self.panes.len(),
        );
        if let Some(area) = areas.get(self.selected) {
            (
                area.height.saturating_sub(2).max(1),
                area.width.saturating_sub(2).max(1),
            )
        } else {
            (24, 80)
        }
    }

    fn close_selected_pane(&mut self) {
        if self.panes.is_empty() {
            return;
        }

        if let Some(pane) = self.panes.get(self.selected) {
            pane.terminate();
        }

        self.panes.remove(self.selected);
        self.attention.remove(self.selected);
        self.attention_since.remove(self.selected);
        self.acknowledged_generation.remove(self.selected);

        if self.panes.is_empty() {
            self.selected = 0;
            self.zoomed = false;
            self.scroll_offset = 0;
        } else if self.selected >= self.panes.len() {
            self.selected = self.panes.len() - 1;
        }
    }

    fn restart_selected_pane(&mut self, term_h: u16, term_w: u16) {
        if self.panes.is_empty() {
            return;
        }

        let idx = self.selected;
        let (rows, cols) = self.selected_grid_inner_size(term_h, term_w);
        if let Ok(new_pane) = Pane::spawn_shell(rows, cols) {
            if let Some(old_pane) = self.panes.get(idx) {
                old_pane.terminate();
            }
            self.panes[idx] = new_pane;
            self.attention[idx] = false;
            self.attention_since[idx] = None;
            self.acknowledged_generation[idx] = None;
        }
    }

    pub fn attention_queue(&self) -> Vec<usize> {
        let mut queue: Vec<(u64, usize)> = self
            .attention
            .iter()
            .enumerate()
            .filter_map(|(idx, needs_attention)| {
                if !*needs_attention {
                    return None;
                }
                let since = self
                    .attention_since
                    .get(idx)
                    .copied()
                    .flatten()
                    .unwrap_or(self.tick);
                Some((since, idx))
            })
            .collect();
        queue.sort_by_key(|(since, idx)| (*since, *idx));
        queue.into_iter().map(|(_, idx)| idx).collect()
    }

    fn focus_next_attention(&mut self) {
        let queue = self.attention_queue();
        if queue.is_empty() {
            return;
        }
        if let Some(pos) = queue.iter().position(|&idx| idx == self.selected) {
            self.selected = queue[(pos + 1) % queue.len()];
        } else {
            self.selected = queue[0];
        }
    }

    fn focus_prev_attention(&mut self) {
        let queue = self.attention_queue();
        if queue.is_empty() {
            return;
        }
        if let Some(pos) = queue.iter().position(|&idx| idx == self.selected) {
            self.selected = queue[(pos + queue.len() - 1) % queue.len()];
        } else {
            self.selected = *queue.last().unwrap_or(&queue[0]);
        }
    }

    fn acknowledge_selected_attention(&mut self) {
        if self.panes.is_empty() || self.selected >= self.panes.len() {
            return;
        }
        let generation = self.panes[self.selected].output_generation();
        self.acknowledged_generation[self.selected] = Some(generation);
        self.attention[self.selected] = false;
        self.attention_since[self.selected] = None;
    }

    fn navigate(&mut self, direction: KeyCode) {
        if self.panes.is_empty() {
            return;
        }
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

    fn send_key(&mut self, key: KeyCode, modifiers: KeyModifiers) {
        if self.panes.is_empty() || !self.zoomed {
            return;
        }
        if let Some(bytes) = encode_key(key, modifiers) {
            let pane = &mut self.panes[self.selected];
            self.metrics
                .key_sent(self.selected, pane.output_generation());
            let _ = pane.write_bytes(&bytes);
        }
    }

    fn record_frame(&mut self, started: Instant) {
        let panes = &self.panes;
        self.metrics.frame(started.elapsed(), |idx| {
            panes.get(idx).map(Pane::output_generation)
        });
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
    Cli::parse();
    let metrics = metrics::Metrics::from_env()?;

    let original_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic_info| {
        let _ = disable_raw_mode();
        let _ = execute!(io::stdout(), LeaveAlternateScreen, DisableMouseCapture);
        original_hook(panic_info);
    }));

    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;
    terminal.clear()?;

    let mut app = App::new(metrics);
    set_mouse_capture(&mut terminal, app.mouse_capture_enabled)?;
    let result = run(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(
        terminal.backend_mut(),
        LeaveAlternateScreen,
        DisableMouseCapture
    )?;
    terminal.show_cursor()?;

    result
}

fn set_mouse_capture<B: Backend + io::Write>(
    terminal: &mut Terminal<B>,
    enabled: bool,
) -> Result<()> {
    if enabled {
        execute!(terminal.backend_mut(), EnableMouseCapture)?;
    } else {
        execute!(terminal.backend_mut(), DisableMouseCapture)?;
    }
    Ok(())
}

fn run<B: Backend + io::Write>(terminal: &mut Terminal<B>, app: &mut App) -> Result<()> {
    let ts = terminal.size()?;
    let mut last_size = Rect::new(0, 0, ts.width, ts.height);

    loop {
        let frame_started = Instant::now();
        app.read_pty_output();
        terminal.draw(|f| ui::draw(f, app))?;
        app.record_frame(frame_started);

        if event::poll(Duration::from_millis(UI_POLL_MS))? {
            match event::read()? {
                Event::Resize(w, h) => {
                    let size = Rect::new(0, 0, w, h);
                    last_size = size;
                    if app.zoomed {
                        if let Some(pane) = app.panes.get_mut(app.selected) {
                            let (rows, cols) = zoom_inner_size(h, w);
                            pane.resize(rows, cols);
                        }
                    } else {
                        app.resize_all_to_grid(h, w);
                    }
                }
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let size = last_size;
                    if key.code == KeyCode::F(2) {
                        app.mouse_capture_enabled = !app.mouse_capture_enabled;
                        set_mouse_capture(terminal, app.mouse_capture_enabled)?;
                        continue;
                    }
                    if app.zoomed {
                        if key.code == KeyCode::Char(' ')
                            && key.modifiers.contains(KeyModifiers::CONTROL)
                        {
                            app.zoomed = false;
                            app.scroll_offset = 0;
                            app.resize_all_to_grid(size.height, size.width);
                        } else {
                            app.send_key(key.code, key.modifiers);
                        }
                    } else {
                        match key.code {
                            KeyCode::Char('q') => return Ok(()),
                            KeyCode::Char('n') if app.panes.len() < 9 => {
                                let _ = app.spawn_shell(24, 80);
                                app.resize_all_to_grid(size.height, size.width);
                            }
                            KeyCode::Char('x') => {
                                app.close_selected_pane();
                            }
                            KeyCode::Char('r') => {
                                app.restart_selected_pane(size.height, size.width);
                            }
                            KeyCode::Char(']') => {
                                app.focus_next_attention();
                            }
                            KeyCode::Char('[') => {
                                app.focus_prev_attention();
                            }
                            KeyCode::Char('a') => {
                                app.acknowledge_selected_attention();
                            }
                            KeyCode::Char(c) if ('1'..='9').contains(&c) => {
                                let idx = (c as u8 - b'1') as usize;
                                if idx < app.panes.len() {
                                    app.selected = idx;
                                    app.zoomed = true;
                                    app.scroll_offset = 0;
                                    if let Some(pane) = app.panes.get_mut(app.selected) {
                                        let (rows, cols) = zoom_inner_size(size.height, size.width);
                                        pane.resize(rows, cols);
                                    }
                                }
                            }
                            KeyCode::Up | KeyCode::Down | KeyCode::Left | KeyCode::Right => {
                                app.navigate(key.code);
                            }
                            KeyCode::Enter if !app.panes.is_empty() => {
                                app.zoomed = true;
                                app.scroll_offset = 0;
                                if let Some(pane) = app.panes.get_mut(app.selected) {
                                    let (rows, cols) = zoom_inner_size(size.height, size.width);
                                    pane.resize(rows, cols);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Event::Mouse(mouse) if app.zoomed && app.mouse_capture_enabled => {
                    app.handle_mouse(mouse, last_size);
                }
                _ => {}
            }
        }
    }
}

impl App {
    fn handle_mouse(&mut self, mouse: MouseEvent, term_area: Rect) {
        if let Some(pane) = self.panes.get_mut(self.selected) {
            let mode = pane.mouse_protocol_mode();
            if mode == vt100::MouseProtocolMode::None {
                match mouse.kind {
                    MouseEventKind::ScrollUp => {
                        let _ = pane.write_bytes(&[27, 91, 65]);
                    }
                    MouseEventKind::ScrollDown => {
                        let _ = pane.write_bytes(&[27, 91, 66]);
                    }
                    _ => {}
                }
                return;
            }

            if term_area.width <= 2 || term_area.height <= 2 {
                return;
            }

            if mouse.column == 0
                || mouse.row == 0
                || mouse.column >= term_area.width.saturating_sub(1)
                || mouse.row >= term_area.height.saturating_sub(1)
            {
                return;
            }

            let x = mouse.column;
            let y = mouse.row;
            let modifier_bits = mouse_modifier_bits(mouse.modifiers);

            let event = match mouse.kind {
                MouseEventKind::Down(button) => {
                    let button_code = match button {
                        crossterm::event::MouseButton::Left => 0,
                        crossterm::event::MouseButton::Middle => 1,
                        crossterm::event::MouseButton::Right => 2,
                    };
                    Some((button_code | modifier_bits, false))
                }
                MouseEventKind::Up(_) => Some((3 | modifier_bits, true)),
                MouseEventKind::Drag(button) => {
                    if matches!(
                        mode,
                        vt100::MouseProtocolMode::ButtonMotion
                            | vt100::MouseProtocolMode::AnyMotion
                    ) {
                        let button_code = match button {
                            crossterm::event::MouseButton::Left => 0,
                            crossterm::event::MouseButton::Middle => 1,
                            crossterm::event::MouseButton::Right => 2,
                        };
                        Some((button_code | 32 | modifier_bits, false))
                    } else {
                        None
                    }
                }
                MouseEventKind::Moved => {
                    if mode == vt100::MouseProtocolMode::AnyMotion {
                        Some((35 | modifier_bits, false))
                    } else {
                        None
                    }
                }
                MouseEventKind::ScrollUp => Some((64 | modifier_bits, false)),
                MouseEventKind::ScrollDown => Some((65 | modifier_bits, false)),
                MouseEventKind::ScrollLeft => Some((66 | modifier_bits, false)),
                MouseEventKind::ScrollRight => Some((67 | modifier_bits, false)),
            };

            if let Some((cb, release)) = event {
                if let Some(bytes) =
                    encode_xterm_mouse(pane.mouse_protocol_encoding(), cb, x, y, release)
                {
                    let _ = pane.write_bytes(&bytes);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{encode_key, encode_xterm_mouse};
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
    fn mouse_sgr_and_default_encodings() {
        assert_eq!(
            encode_xterm_mouse(vt100::MouseProtocolEncoding::Sgr, 0, 10, 5, false),
            Some(b"\x1b[<0;10;5M".to_vec())
        );
        assert_eq!(
            encode_xterm_mouse(vt100::MouseProtocolEncoding::Sgr, 3, 300, 2, true),
            Some(b"\x1b[<3;300;2m".to_vec())
        );
        assert_eq!(
            encode_xterm_mouse(vt100::MouseProtocolEncoding::Default, 0, 1, 1, false),
            Some(vec![0x1b, b'[', b'M', 32, 33, 33])
        );
        assert_eq!(
            encode_xterm_mouse(vt100::MouseProtocolEncoding::Default, 0, 300, 1, false),
            None
        );
    }
}
