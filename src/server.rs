use crate::agent::HookEvent;
use crate::input::{Input, InputParser};
use crate::proto::{self, FrameReader, ToClient, ToServer};
use crate::session::{self, Saved};
use crate::{attach, config, encode_key, events, metrics, ui, Action, App};
use anyhow::{bail, Context, Result};
use crossterm::event::{DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, KeyEvent};
use crossterm::queue;
use crossterm::terminal::{EnterAlternateScreen, LeaveAlternateScreen};
use nix::errno::Errno;
use nix::poll::{poll, PollFd, PollFlags};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::{Terminal, TerminalOptions, Viewport};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::os::unix::fs::FileTypeExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::time::{Duration, Instant};

const GRID_POLL_MS: u8 = 16;
const ATTACHED_POLL_MS: u8 = 4;
const IDLE_POLL_MS: u8 = 50;
const READ_BUF_SIZE: usize = 65536;
const OUTPUT_CHUNK: usize = 1 << 20;
const HELLO_WAIT: Duration = Duration::from_secs(2);
const WRITE_WAIT: Duration = Duration::from_secs(10);
const CLIENT_WRITE_WAIT: Duration = Duration::from_millis(10);
const CLIENT_FLUSH_BUDGET: Duration = Duration::from_millis(20);
const CLIENT_GOODBYE_WAIT: Duration = Duration::from_secs(2);
const CLIENT_QUEUE_MAX: usize = 8 << 20;
const STARTUP_GRACE: Duration = Duration::from_secs(10);
const SAVE_TICKS: u64 = 30;
const IDLE_DRAW_TICKS: u64 = 15;

#[derive(Clone, Default)]
struct Output(Rc<RefCell<Vec<u8>>>);

impl Output {
    fn push(&self, bytes: &[u8]) {
        self.0.borrow_mut().extend_from_slice(bytes);
    }

    fn take(&self) -> Vec<u8> {
        std::mem::take(&mut *self.0.borrow_mut())
    }
}

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.push(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

enum View {
    Grid,
    Attached {
        pane: usize,
        was_running: bool,
        carry: Vec<u8>,
        in_paste: bool,
        idle_polls: u8,
    },
}

struct Client {
    stream: UnixStream,
    frames: FrameReader,
    keys: InputParser,
    rows: u16,
    cols: u16,
    terminal: Terminal<CrosstermBackend<Output>>,
    view: View,
    queue: VecDeque<Vec<u8>>,
    queued: usize,
    written: usize,
    resync: bool,
}

impl Client {
    fn enqueue(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.queued + bytes.len() > CLIENT_QUEUE_MAX {
            let keep = usize::from(self.written > 0);
            self.queue.truncate(keep);
            self.queued = self.queue.iter().map(Vec::len).sum();
            self.resync = true;
            return;
        }
        for chunk in bytes.chunks(OUTPUT_CHUNK) {
            let frame = ToClient::Output(chunk.to_vec()).encode();
            self.queued += frame.len();
            self.queue.push_back(frame);
        }
    }

    fn write_queue(&mut self, budget: Duration) -> io::Result<()> {
        let started = Instant::now();
        while let Some(front) = self.queue.front() {
            if started.elapsed() >= budget {
                break;
            }
            match self.stream.write(&front[self.written..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.written += n;
                    if self.written == front.len() {
                        self.queued -= front.len();
                        self.queue.pop_front();
                        self.written = 0;
                    }
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    break
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }
}

enum Flow {
    Continue,
    Stop,
}

struct Pending {
    stream: UnixStream,
    frames: FrameReader,
    since: Instant,
}

struct Server {
    app: App,
    output: Output,
    client: Option<Client>,
    held_alerts: Vec<usize>,
    pending: Vec<Pending>,
    socket: PathBuf,
    restore: Vec<Saved>,
    saved: Option<Vec<Saved>>,
    dirty: bool,
    drawn: Vec<u64>,
    drawn_at: u64,
}

pub fn run(socket: &Path, restore: bool) -> Result<()> {
    let Some(listener) = bind(socket)? else {
        eprintln!("termoil: a server already listens on {}", socket.display());
        return Ok(());
    };
    listener.set_nonblocking(true)?;
    let mut server = Server {
        app: App::new(
            metrics::Metrics::from_env()?,
            config::Config::load()?,
            events::Log::open(),
        ),
        output: Output::default(),
        client: None,
        held_alerts: Vec::new(),
        pending: Vec::new(),
        socket: socket.to_path_buf(),
        restore: if restore {
            session::load(socket)
        } else {
            Vec::new()
        },
        saved: None,
        dirty: true,
        drawn: Vec::new(),
        drawn_at: 0,
    };
    let result = server.serve(&listener);
    let _ = std::fs::remove_file(socket);
    result
}

fn bind(socket: &Path) -> Result<Option<UnixListener>> {
    match std::fs::symlink_metadata(socket) {
        Ok(meta) if meta.file_type().is_socket() => {
            if UnixStream::connect(socket).is_ok() {
                return Ok(None);
            }
            std::fs::remove_file(socket)
                .with_context(|| format!("remove stale socket {}", socket.display()))?;
        }
        Ok(_) => bail!("{} exists and is not a socket", socket.display()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("inspect {}", socket.display())),
    }
    let listener =
        UnixListener::bind(socket).with_context(|| format!("listen on {}", socket.display()))?;
    Ok(Some(listener))
}

fn leave_message(live: usize) -> String {
    match live {
        0 => String::new(),
        1 => "termoil keeps 1 pane running. Run termoil to return, or termoil kill to stop it."
            .to_string(),
        n => format!(
            "termoil keeps {n} panes running. Run termoil to return, or termoil kill to stop them."
        ),
    }
}

fn system_notify(body: &str, sound: bool) {
    if !cfg!(target_os = "macos") {
        return;
    }
    let show = if sound {
        "display notification (item 2 of argv) with title (item 1 of argv) sound name \"Glass\""
    } else {
        "display notification (item 2 of argv) with title (item 1 of argv)"
    };
    let child = Command::new("osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            show,
            "-e",
            "end run",
            "termoil",
            body,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child {
        std::thread::spawn(move || child.wait());
    }
}

fn drain(stream: &mut UnixStream, frames: &mut FrameReader) -> bool {
    let mut buf = [0u8; 4096];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return false,
            Ok(n) => frames.push(&buf[..n]),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return true,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return false,
        }
    }
}

impl Server {
    fn serve(&mut self, listener: &UnixListener) -> Result<()> {
        let started = Instant::now();
        loop {
            self.tick()?;
            if self.client.is_none()
                && self.app.live_pane_count() == 0
                && started.elapsed() > STARTUP_GRACE
            {
                self.save_session();
                return Ok(());
            }
            let timeout = match self.client.as_ref().map(|client| &client.view) {
                None => IDLE_POLL_MS,
                Some(View::Grid) => GRID_POLL_MS,
                Some(View::Attached { .. }) => ATTACHED_POLL_MS,
            };
            let (listener_ready, client_ready, pending_ready) = {
                let mut fds = vec![PollFd::new(listener.as_fd(), PollFlags::POLLIN)];
                if let Some(client) = &self.client {
                    fds.push(PollFd::new(client.stream.as_fd(), PollFlags::POLLIN));
                }
                let first_pending = fds.len();
                for pending in &self.pending {
                    fds.push(PollFd::new(pending.stream.as_fd(), PollFlags::POLLIN));
                }
                match poll(&mut fds, timeout) {
                    Ok(_) | Err(Errno::EINTR) => {}
                    Err(err) => return Err(err.into()),
                }
                let ready = |fd: &PollFd| {
                    fd.revents().is_some_and(|r| {
                        r.intersects(PollFlags::POLLIN | PollFlags::POLLHUP | PollFlags::POLLERR)
                    })
                };
                (
                    ready(&fds[0]),
                    first_pending == 2 && ready(&fds[1]),
                    fds[first_pending..].iter().map(ready).collect::<Vec<_>>(),
                )
            };
            let flow = if client_ready {
                self.read_client()?
            } else {
                self.idle_input()?
            };
            if let Flow::Stop = flow {
                return Ok(());
            }
            if let Flow::Stop = self.read_pending(&pending_ready)? {
                return Ok(());
            }
            if listener_ready {
                self.accept(listener);
            }
        }
    }

    fn save_session(&mut self) {
        if !self.restore.is_empty() {
            return;
        }
        let snapshot = self.app.snapshot();
        if self.saved.as_ref() != Some(&snapshot)
            && (self.saved.is_some() || !snapshot.is_empty())
            && session::save(&self.socket, &snapshot).is_ok()
        {
            self.saved = Some(snapshot);
        }
    }

    fn attached(&self) -> Option<(usize, bool)> {
        match self.client.as_ref()?.view {
            View::Attached {
                pane, was_running, ..
            } => Some((pane, was_running)),
            View::Grid => None,
        }
    }

    fn tick(&mut self) -> Result<()> {
        let frame_started = Instant::now();
        let attached = self.attached();
        let output = self.output.clone();
        let newly = self.app.pump(attached.map(|(pane, _)| pane), &mut |bytes| {
            output.push(bytes)
        });
        if !newly.is_empty() && self.app.config.notify.system(self.client.is_some()) {
            let body: Vec<String> = newly.iter().map(|&i| self.app.alert_text(i)).collect();
            system_notify(&body.join("\n"), self.app.config.sound);
        }
        self.held_alerts.extend(newly);
        if self.app.tick.is_multiple_of(SAVE_TICKS) {
            self.save_session();
        }
        match attached {
            Some((pane, was_running)) => {
                if self.app.panes[pane].at_boundary() {
                    let alerts = std::mem::take(&mut self.held_alerts);
                    self.app.notify(&alerts, true, &mut self.output.clone());
                }
                self.app.poll_echo();
                if was_running && self.app.panes[pane].is_exited() {
                    self.detach()?;
                }
            }
            None => {
                let key = self.app.frame_key();
                let due = self.dirty
                    || key != self.drawn
                    || self.app.tick.wrapping_sub(self.drawn_at) >= IDLE_DRAW_TICKS;
                match &mut self.client {
                    Some(client) if due => {
                        client.terminal.draw(|f| ui::draw(f, &self.app))?;
                        self.app.record_frame(frame_started);
                        self.dirty = false;
                        self.drawn = key;
                        self.drawn_at = self.app.tick;
                    }
                    _ => self.app.poll_echo(),
                }
                let alerts = std::mem::take(&mut self.held_alerts);
                self.app.notify(&alerts, false, &mut self.output.clone());
            }
        }
        self.flush();
        Ok(())
    }

    fn flush(&mut self) {
        let bytes = self.output.take();
        let Some(client) = &mut self.client else {
            return;
        };
        if !client.resync {
            client.enqueue(&bytes);
        } else if client.queue.is_empty() {
            client.resync = false;
            let out = self.output.clone();
            out.push(b"\x18");
            match client.view {
                View::Grid => {
                    if client.terminal.clear().is_err() {
                        self.drop_client();
                        return;
                    }
                }
                View::Attached { pane, .. } => {
                    out.push(attach::ENTER);
                    out.push(&self.app.panes[pane].replay());
                    out.push(b"\x1b[?2026l");
                }
            }
            client.enqueue(&self.output.take());
        }
        if client.write_queue(CLIENT_FLUSH_BUDGET).is_err() {
            self.drop_client();
        }
    }

    fn drop_client(&mut self) {
        let Some(client) = self.client.take() else {
            return;
        };
        if let View::Attached { pane, .. } = client.view {
            if let Some(pane) = self.app.panes.get_mut(pane) {
                pane.set_focus(false);
            }
        }
    }

    fn dismiss(&mut self, reason: &str) {
        self.flush();
        if let Some(client) = &mut self.client {
            let goodbye = client
                .stream
                .set_write_timeout(Some(CLIENT_GOODBYE_WAIT))
                .and_then(|()| client.write_queue(CLIENT_GOODBYE_WAIT))
                .is_ok()
                && client.queue.is_empty();
            if goodbye {
                let _ = proto::send(
                    &mut client.stream,
                    &ToClient::Exit(reason.to_string()).encode(),
                );
            }
        }
        self.drop_client();
    }

    fn stop(&mut self, reason: &str) {
        for pane in &self.app.panes {
            pane.terminate();
        }
        self.dismiss(reason);
    }

    fn accept(&mut self, listener: &UnixListener) {
        while let Ok((stream, _)) = listener.accept() {
            match proto::peer_uid(&stream) {
                Ok(uid) if uid == proto::current_uid() => {}
                _ => {
                    eprintln!("termoil: refused a connection from another user");
                    continue;
                }
            }
            if stream.set_nonblocking(true).is_ok() {
                self.pending.push(Pending {
                    stream,
                    frames: FrameReader::default(),
                    since: Instant::now(),
                });
            }
        }
    }

    fn read_pending(&mut self, ready: &[bool]) -> Result<Flow> {
        let waiting = std::mem::take(&mut self.pending);
        for (i, mut pending) in waiting.into_iter().enumerate() {
            let open = !ready.get(i).copied().unwrap_or(false)
                || drain(&mut pending.stream, &mut pending.frames);
            match pending.frames.next_to_server() {
                Ok(Some(message)) => {
                    if let Flow::Stop = self.first_message(pending, message)? {
                        return Ok(Flow::Stop);
                    }
                }
                Ok(None) if open && pending.since.elapsed() < HELLO_WAIT => {
                    self.pending.push(pending)
                }
                _ => {}
            }
        }
        Ok(Flow::Continue)
    }

    fn first_message(&mut self, pending: Pending, message: ToServer) -> Result<Flow> {
        let Pending {
            mut stream, frames, ..
        } = pending;
        if let ToServer::Notify(payload) = &message {
            if let Ok(event) = serde_json::from_slice::<HookEvent>(payload) {
                self.app.apply_hook(&event);
                self.dirty = true;
            }
            return Ok(Flow::Continue);
        }
        if stream
            .set_nonblocking(false)
            .and_then(|()| stream.set_write_timeout(Some(WRITE_WAIT)))
            .is_err()
        {
            return Ok(Flow::Continue);
        }
        match message {
            ToServer::Kill => {
                let live = self.app.live_pane_count();
                self.stop("termoil was stopped by termoil kill.");
                let reason = match live {
                    1 => "Stopped termoil and 1 running pane.".to_string(),
                    n => format!("Stopped termoil and {n} running panes."),
                };
                let _ = proto::send(&mut stream, &ToClient::Exit(reason).encode());
                Ok(Flow::Stop)
            }
            ToServer::Hello {
                protocol,
                rows,
                cols,
                cwd,
            } if protocol == proto::PROTOCOL => {
                self.app.cwd = cwd;
                self.connect(stream, frames, rows, cols)?;
                let saved = std::mem::take(&mut self.restore);
                if !saved.is_empty() {
                    self.app.restore(&saved, rows, cols);
                }
                self.handle_messages()
            }
            ToServer::Hello { .. } => {
                let reason = "A termoil server from another version is running. Run termoil kill to stop it and its panes, then start termoil again.";
                let _ = proto::send(&mut stream, &ToClient::Exit(reason.to_string()).encode());
                Ok(Flow::Continue)
            }
            ToServer::Status => {
                let mut status = self.app.status_json();
                status["client"] = serde_json::json!(self.client.is_some());
                let _ = proto::send(&mut stream, &ToClient::Exit(status.to_string()).encode());
                Ok(Flow::Continue)
            }
            ToServer::Input(_) | ToServer::Resize { .. } | ToServer::Notify(_) => {
                Ok(Flow::Continue)
            }
        }
    }

    fn connect(
        &mut self,
        stream: UnixStream,
        frames: FrameReader,
        rows: u16,
        cols: u16,
    ) -> Result<()> {
        self.dismiss("termoil was opened in another terminal.");
        stream.set_write_timeout(Some(CLIENT_WRITE_WAIT))?;
        let mut terminal = Terminal::with_options(
            CrosstermBackend::new(self.output.clone()),
            TerminalOptions {
                viewport: Viewport::Fixed(Rect::new(0, 0, cols, rows)),
            },
        )?;
        let mut out = self.output.clone();
        queue!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        terminal.clear()?;
        self.app.resize_all_to_grid(rows, cols);
        self.client = Some(Client {
            stream,
            frames,
            keys: InputParser::default(),
            rows,
            cols,
            terminal,
            view: View::Grid,
            queue: VecDeque::new(),
            queued: 0,
            written: 0,
            resync: false,
        });
        Ok(())
    }

    fn read_client(&mut self) -> Result<Flow> {
        let Some(client) = &mut self.client else {
            return Ok(Flow::Continue);
        };
        let mut buf = [0u8; READ_BUF_SIZE];
        match client.stream.read(&mut buf) {
            Ok(0) => {
                self.drop_client();
                Ok(Flow::Continue)
            }
            Ok(n) => {
                client.frames.push(&buf[..n]);
                self.handle_messages()
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => Ok(Flow::Continue),
            Err(_) => {
                self.drop_client();
                Ok(Flow::Continue)
            }
        }
    }

    fn handle_messages(&mut self) -> Result<Flow> {
        self.dirty = true;
        while let Some(client) = &mut self.client {
            let message = match client.frames.next_to_server() {
                Ok(Some(message)) => message,
                Ok(None) => break,
                Err(_) => {
                    self.drop_client();
                    break;
                }
            };
            match message {
                ToServer::Input(bytes) => {
                    if let Flow::Stop = self.input(&bytes)? {
                        return Ok(Flow::Stop);
                    }
                }
                ToServer::Resize { rows, cols } => self.resize(rows, cols)?,
                ToServer::Hello { .. }
                | ToServer::Kill
                | ToServer::Notify(_)
                | ToServer::Status => self.drop_client(),
            }
        }
        Ok(Flow::Continue)
    }

    fn resize(&mut self, rows: u16, cols: u16) -> Result<()> {
        let Some(client) = &mut self.client else {
            return Ok(());
        };
        client.rows = rows;
        client.cols = cols;
        match client.view {
            View::Attached { pane, .. } => self.app.panes[pane].resize(rows, cols),
            View::Grid => {
                client.terminal.resize(Rect::new(0, 0, cols, rows))?;
                self.app.resize_later(rows, cols);
            }
        }
        Ok(())
    }

    fn input(&mut self, bytes: &[u8]) -> Result<Flow> {
        let Some(client) = &mut self.client else {
            return Ok(Flow::Continue);
        };
        match &mut client.view {
            View::Attached {
                pane,
                carry,
                in_paste,
                idle_polls,
                ..
            } => {
                *idle_polls = 0;
                let pane = *pane;
                let (forward, detach) =
                    attach::split_input(carry, in_paste, self.app.config.detach, bytes);
                let rest = if detach {
                    std::mem::take(carry)
                } else {
                    Vec::new()
                };
                if !forward.is_empty() {
                    self.app.forward(pane, &forward);
                }
                if !detach {
                    return Ok(Flow::Continue);
                }
                self.detach()?;
                self.input(&rest)
            }
            View::Grid => {
                let mut events = Vec::new();
                client.keys.feed(bytes, &mut events);
                self.grid_events(events)
            }
        }
    }

    fn idle_input(&mut self) -> Result<Flow> {
        let Some(client) = &mut self.client else {
            return Ok(Flow::Continue);
        };
        match &mut client.view {
            View::Attached {
                pane,
                carry,
                idle_polls,
                ..
            } => {
                if !carry.is_empty() {
                    *idle_polls += 1;
                    if *idle_polls >= attach::LONE_ESCAPE_POLLS {
                        self.app.panes[*pane].write_bytes(carry);
                        carry.clear();
                        *idle_polls = 0;
                    }
                }
                Ok(Flow::Continue)
            }
            View::Grid => {
                let mut events = Vec::new();
                client.keys.flush(&mut events);
                self.dirty |= !events.is_empty();
                self.grid_events(events)
            }
        }
    }

    fn grid_events(&mut self, events: Vec<Input>) -> Result<Flow> {
        let mut events = events.into_iter();
        while let Some(event) = events.next() {
            let Some(client) = &self.client else {
                break;
            };
            let (rows, cols) = (client.rows, client.cols);
            let action = match event {
                Input::Key(code, modifiers) => {
                    self.app
                        .handle_key(KeyEvent::new(code, modifiers), rows, cols)
                }
                Input::Mouse(mouse) => self.app.handle_mouse(mouse, rows, cols),
                Input::Paste(text) => {
                    self.app.paste(&text);
                    Action::None
                }
            };
            match action {
                Action::None => {}
                Action::Leave => {
                    self.dismiss(&leave_message(self.app.live_pane_count()));
                    break;
                }
                Action::Stop => {
                    self.stop("Stopped termoil and its panes.");
                    return Ok(Flow::Stop);
                }
                Action::Attach(pane) => {
                    self.attach(pane)?;
                    for event in events.by_ref() {
                        if let Input::Key(code, modifiers) = event {
                            if let Some(bytes) = encode_key(code, modifiers) {
                                self.app.forward(pane, &bytes);
                            }
                        }
                    }
                }
            }
        }
        Ok(Flow::Continue)
    }

    fn attach(&mut self, idx: usize) -> Result<()> {
        let Some(client) = &mut self.client else {
            return Ok(());
        };
        let pane = &mut self.app.panes[idx];
        pane.resize(client.rows, client.cols);
        pane.clear_signal();
        let mut out = self.output.clone();
        queue!(out, DisableMouseCapture, LeaveAlternateScreen)?;
        out.push(attach::ENTER);
        out.push(&pane.replay());
        out.push(b"\x1b[?2026l");
        pane.set_focus(true);
        client.view = View::Attached {
            pane: idx,
            was_running: !pane.is_exited(),
            carry: Vec::new(),
            in_paste: false,
            idle_polls: 0,
        };
        Ok(())
    }

    fn detach(&mut self) -> Result<()> {
        let Some(client) = &mut self.client else {
            return Ok(());
        };
        let View::Attached { pane, .. } = client.view else {
            return Ok(());
        };
        client.view = View::Grid;
        client.keys = InputParser::default();
        let mut out = self.output.clone();
        out.push(attach::RESET);
        let alerts = std::mem::take(&mut self.held_alerts);
        self.app.notify(&alerts, false, &mut out);
        if let Some(pane) = self.app.panes.get_mut(pane) {
            pane.set_focus(false);
        }
        queue!(
            out,
            EnterAlternateScreen,
            EnableMouseCapture,
            EnableBracketedPaste
        )?;
        client
            .terminal
            .resize(Rect::new(0, 0, client.cols, client.rows))?;
        self.app.resize_all_to_grid(client.rows, client.cols);
        Ok(())
    }
}
