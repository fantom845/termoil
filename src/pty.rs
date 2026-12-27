use crate::scan::{Event, Scanner};
use anyhow::Result;
use nix::errno::Errno;
use nix::fcntl::{fcntl, FcntlArg, FdFlag, OFlag};
use nix::pty::{openpty, Winsize};
use nix::sys::select::{select, FdSet};
use nix::sys::time::{TimeVal, TimeValLike};
use nix::unistd::{read, write as nix_write, Pid};
use std::io;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const STARTUP_WAIT: Duration = Duration::from_secs(10);
const RESUME_GRACE: Duration = Duration::from_secs(5);
const PTY_READ_BUF_SIZE: usize = 16384;
const PTY_QUEUE_CHUNKS: usize = 16;
const PTY_TICK_BUDGET_BYTES: usize = 64 * 1024;
const INPUT_QUEUE_MAX: usize = 8 << 20;
const READER_WAKE_MS: i64 = 50;
const READER_BACKLOG_WAKE_MS: i64 = 2;
const MIN_PANE_SIZE: u16 = 2;
const KITTY_STACK_MAX: usize = 32;
const PROMPT_LINES_ABOVE_CURSOR: u16 = 15;
const PROMPT_LINES_BELOW_CURSOR: u16 = 3;
const WORKING_WINDOW: Duration = Duration::from_millis(1500);
const TURN_MIN: Duration = Duration::from_secs(2);
const PROMPT_SETTLE: Duration = Duration::from_millis(500);
pub const FINISHED: &str = "finished";
pub const PANE_ENV: &str = "TERMOIL_PANE";

pub type Mirror<'a> = &'a mut dyn FnMut(&[u8]);

#[derive(Default)]
struct InputModes {
    focus_reporting: bool,
    kitty_flags: Vec<u32>,
    modify_other_keys: u32,
    cursor_style: u32,
}

impl InputModes {
    fn apply(&mut self, event: &Event) {
        match *event {
            Event::FocusReporting(on) => self.focus_reporting = on,
            Event::KittyPush(flags) => {
                if self.kitty_flags.len() == KITTY_STACK_MAX {
                    self.kitty_flags.remove(0);
                }
                self.kitty_flags.push(flags);
            }
            Event::KittyPop(count) => {
                let keep = self.kitty_flags.len().saturating_sub(count as usize);
                self.kitty_flags.truncate(keep);
            }
            Event::KittySet(flags, mode) => {
                let current = self.kitty_flags.last().copied().unwrap_or(0);
                let updated = match mode {
                    2 => current | flags,
                    3 => current & !flags,
                    _ => flags,
                };
                match self.kitty_flags.last_mut() {
                    Some(top) => *top = updated,
                    None => self.kitty_flags.push(updated),
                }
            }
            Event::ModifyOtherKeys(level) => self.modify_other_keys = level,
            Event::CursorStyle(style) => self.cursor_style = style,
            Event::Bell | Event::Notify(_) | Event::CursorReport => {}
        }
    }

    fn formatted(&self) -> Vec<u8> {
        let mut out = String::new();
        for flags in &self.kitty_flags {
            out.push_str(&format!("\x1b[>{flags}u"));
        }
        if self.modify_other_keys > 0 {
            out.push_str(&format!("\x1b[>4;{}m", self.modify_other_keys));
        }
        if self.focus_reporting {
            out.push_str("\x1b[?1004h");
        }
        if self.cursor_style > 0 {
            out.push_str(&format!("\x1b[{} q", self.cursor_style));
        }
        out.into_bytes()
    }
}

pub enum Activity {
    Working,
    Idle,
    Exited(i32),
}

pub struct Pane {
    parser: vt100::Parser,
    master: OwnedFd,
    rx: Receiver<Vec<u8>>,
    reader_stop: Arc<AtomicBool>,
    pub child_pid: Pid,
    scanner: Scanner,
    modes: InputModes,
    signal: Option<String>,
    exit_code: Option<i32>,
    last_output: Option<Instant>,
    busy_since: Option<Instant>,
    output_generation: u64,
    input: Vec<u8>,
    dropped_input: bool,
    screen_reset: bool,
    startup: Option<(Vec<u8>, Instant)>,
    typed_at: Option<Instant>,
    pub resumed: Option<(crate::agent::Agent, String)>,
    pub id: u64,
    pub hooked: Option<crate::agent::Hooked>,
    pub worktree: Option<crate::launch::Worktree>,
    pub watched: Option<(u64, (u16, u16), bool)>,
    scrollback: usize,
    branch: Option<String>,
    pub name: Option<String>,
    pub cwd: PathBuf,
}

impl Drop for Pane {
    fn drop(&mut self) {
        self.reader_stop.store(true, Ordering::Relaxed);
    }
}

fn clamp_size(rows: u16, cols: u16) -> (u16, u16) {
    (rows.max(MIN_PANE_SIZE), cols.max(MIN_PANE_SIZE))
}

fn read_loop(fd: OwnedFd, tx: SyncSender<Vec<u8>>, stop: Arc<AtomicBool>) {
    let mut buf = [0u8; PTY_READ_BUF_SIZE];
    let mut pending = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        if !pending.is_empty() {
            pending = match tx.try_send(std::mem::take(&mut pending)) {
                Ok(()) => Vec::new(),
                Err(TrySendError::Full(data)) if data.len() < PTY_TICK_BUDGET_BYTES => data,
                Err(TrySendError::Full(data)) => {
                    if tx.send(data).is_err() {
                        return;
                    }
                    Vec::new()
                }
                Err(TrySendError::Disconnected(_)) => return,
            };
        }
        let mut readable = FdSet::new();
        readable.insert(fd.as_fd());
        let wake = if pending.is_empty() {
            READER_WAKE_MS
        } else {
            READER_BACKLOG_WAKE_MS
        };
        let mut timeout = TimeVal::milliseconds(wake);
        match select(None, &mut readable, None, None, &mut timeout) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Ok(_) => {}
            Err(_) => break,
        }
        match read(fd.as_raw_fd(), &mut buf) {
            Ok(0) => break,
            Ok(n) => pending.extend_from_slice(&buf[..n]),
            Err(Errno::EINTR | Errno::EAGAIN) => {}
            Err(_) => break,
        }
    }
    if !pending.is_empty() {
        let _ = tx.send(pending);
    }
}

pub fn sanitize(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

#[cfg(target_os = "macos")]
fn process_name(pid: libc::pid_t) -> Option<String> {
    let mut buf = [0u8; 256];
    let len = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    (len > 0).then(|| String::from_utf8_lossy(&buf[..len as usize]).into_owned())
}

#[cfg(not(target_os = "macos"))]
fn process_name(pid: libc::pid_t) -> Option<String> {
    let name = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    Some(name.trim_end().to_string())
}

#[cfg(target_os = "macos")]
fn process_argv0(pid: libc::pid_t) -> Option<String> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut size: libc::size_t = 0;
    let ok = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            std::ptr::null_mut(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok != 0 {
        return None;
    }
    let mut buf = vec![0u8; size];
    let ok = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if ok != 0 {
        return None;
    }
    let args = buf.get(4..size)?;
    let path_end = args.iter().position(|&b| b == 0)?;
    let args = &args[path_end..];
    let start = args.iter().position(|&b| b != 0)?;
    argv0_name(&args[start..])
}

#[cfg(not(target_os = "macos"))]
fn process_argv0(pid: libc::pid_t) -> Option<String> {
    argv0_name(&std::fs::read(format!("/proc/{pid}/cmdline")).ok()?)
}

fn argv0_name(args: &[u8]) -> Option<String> {
    let arg0 = args.split(|&b| b == 0).next()?;
    let name = arg0.rsplit(|&b| b == b'/').next()?;
    (!name.is_empty()).then(|| String::from_utf8_lossy(name).into_owned())
}

#[cfg(target_os = "macos")]
fn process_cwd(pid: libc::pid_t) -> Option<PathBuf> {
    let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    let written = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut info as *mut libc::proc_vnodepathinfo).cast(),
            size,
        )
    };
    if written != size {
        return None;
    }
    let path = unsafe { std::ffi::CStr::from_ptr(info.pvi_cdir.vip_path.as_ptr().cast()) };
    Some(PathBuf::from(
        <std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(path.to_bytes()),
    ))
}

#[cfg(not(target_os = "macos"))]
fn process_cwd(pid: libc::pid_t) -> Option<PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

fn git_branch(dir: &Path) -> Option<String> {
    let dot_git = dir
        .ancestors()
        .map(|d| d.join(".git"))
        .find(|g| g.exists())?;
    let git_dir = if dot_git.is_dir() {
        dot_git
    } else {
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let target = text.strip_prefix("gitdir:")?.trim();
        dot_git.parent()?.join(target)
    };
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    let head = head.trim();
    Some(match head.strip_prefix("ref: refs/heads/") {
        Some(name) => name.to_string(),
        None => head.chars().take(7).collect(),
    })
}

impl Pane {
    pub fn spawn_shell(
        rows: u16,
        cols: u16,
        cwd: &Path,
        id: u64,
        scrollback: usize,
    ) -> Result<Self> {
        let (rows, cols) = clamp_size(rows, cols);
        let size = Winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        let pty = openpty(&size, None)?;
        for fd in [&pty.master, &pty.slave] {
            fcntl(fd.as_raw_fd(), FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
        }
        fcntl(pty.master.as_raw_fd(), FcntlArg::F_SETFL(OFlag::O_NONBLOCK))?;

        let cwd = if cwd.is_dir() {
            cwd.to_path_buf()
        } else {
            std::env::var_os("HOME").map_or_else(|| PathBuf::from("/"), PathBuf::from)
        };
        let shell = std::env::var_os("SHELL").unwrap_or_else(|| "/bin/sh".into());
        let mut command = Command::new(shell);
        command
            .current_dir(&cwd)
            .env("TERM", "xterm-256color")
            .env(PANE_ENV, id.to_string())
            .stdin(Stdio::from(pty.slave.try_clone()?))
            .stdout(Stdio::from(pty.slave.try_clone()?))
            .stderr(Stdio::from(pty.slave));
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = Pid::from_raw(command.spawn()?.id() as i32);

        let (tx, rx) = mpsc::sync_channel(PTY_QUEUE_CHUNKS);
        let reader_fd = pty.master.try_clone()?;
        let reader_stop = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&reader_stop);
        thread::spawn(move || read_loop(reader_fd, tx, stop));

        Ok(Self {
            parser: vt100::Parser::new(rows, cols, scrollback),
            master: pty.master,
            rx,
            reader_stop,
            child_pid: child,
            scanner: Scanner::new(),
            modes: InputModes::default(),
            signal: None,
            exit_code: None,
            last_output: None,
            busy_since: None,
            output_generation: 0,
            input: Vec::new(),
            dropped_input: false,
            screen_reset: false,
            startup: None,
            typed_at: None,
            resumed: None,
            hooked: None,
            worktree: None,
            watched: None,
            scrollback,
            id,
            branch: None,
            name: None,
            cwd,
        })
    }

    pub fn type_when_ready(&mut self, bytes: Vec<u8>) {
        self.startup = Some((bytes, Instant::now()));
    }

    fn release_startup(&mut self) {
        let Some((_, since)) = &self.startup else {
            return;
        };
        let editing = nix::sys::termios::tcgetattr(&self.master).is_ok_and(|t| {
            !t.local_flags
                .contains(nix::sys::termios::LocalFlags::ICANON)
        });
        let ready =
            editing && self.last_output.is_some() && self.quiet() && self.shell_in_foreground();
        if ready || since.elapsed() >= STARTUP_WAIT {
            if let Some((bytes, _)) = self.startup.take() {
                self.write_bytes(&bytes);
                self.typed_at = Some(Instant::now());
            }
        }
    }

    pub fn resume_gave_up(&self) -> bool {
        self.startup.is_none()
            && self.typed_at.is_none_or(|at| at.elapsed() >= RESUME_GRACE)
            && self.shell_in_foreground()
    }

    pub fn read_available(&mut self, mut mirror: Option<Mirror>) {
        self.release_startup();
        self.flush_input();
        let attached = mirror.is_some();
        let mut events = Vec::new();
        let mut processed = 0;
        while processed < PTY_TICK_BUDGET_BYTES {
            let Ok(data) = self.rx.try_recv() else {
                break;
            };
            processed += data.len();
            self.output_generation = self.output_generation.wrapping_add(1);
            self.last_output = Some(Instant::now());
            if let Some(mirror) = mirror.as_mut() {
                mirror(&data);
            }
            self.scanner.feed(&data, &mut events);
            if panic::catch_unwind(AssertUnwindSafe(|| self.parser.process(&data))).is_err() {
                self.reset_screen();
            }
        }
        if attached {
            self.busy_since = None;
        } else {
            if processed > 0 && self.busy_since.is_none() {
                self.busy_since = self.last_output;
            }
            self.track_turn();
        }
        let mut replies = Vec::new();
        for event in &events {
            self.modes.apply(event);
            match event {
                Event::CursorReport if !attached => {
                    let (row, col) = self.parser.screen().cursor_position();
                    replies.extend(format!("\x1b[{};{}R", row + 1, col + 1).into_bytes());
                }
                Event::FocusReporting(true) if !attached => replies.extend(b"\x1b[O"),
                Event::Bell if !attached => self.signal = Some("bell".to_string()),
                Event::Notify(text) if !attached => self.signal = Some(sanitize(text)),
                _ => {}
            }
        }
        if !replies.is_empty() {
            self.write_bytes(&replies);
        }
    }

    fn track_turn(&mut self) {
        let (Some(start), Some(last)) = (self.busy_since, self.last_output) else {
            return;
        };
        let streak = last.duration_since(start);
        if last.elapsed() >= WORKING_WINDOW {
            self.busy_since = None;
            if streak >= TURN_MIN && self.signal.is_none() {
                self.signal = Some(FINISHED.to_string());
            }
        } else if streak >= TURN_MIN && self.signal.as_deref() == Some(FINISHED) {
            self.signal = None;
        }
    }

    pub fn quiet(&self) -> bool {
        self.last_output
            .is_none_or(|at| at.elapsed() >= PROMPT_SETTLE)
    }

    fn reset_screen(&mut self) {
        let (rows, cols) = self.parser.screen().size();
        self.parser = vt100::Parser::new(rows, cols, self.scrollback);
        self.screen_reset = true;
    }

    pub fn take_screen_reset(&mut self) -> bool {
        std::mem::take(&mut self.screen_reset)
    }

    pub fn replay(&mut self) -> Vec<u8> {
        match panic::catch_unwind(AssertUnwindSafe(|| self.replay_unguarded())) {
            Ok(out) => out,
            Err(_) => {
                self.reset_screen();
                Vec::new()
            }
        }
    }

    fn replay_unguarded(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        let (rows, cols) = self.parser.screen().size();
        if self.parser.screen().alternate_screen() {
            out.extend_from_slice(b"\x1b[?1049h");
        } else {
            self.parser.set_scrollback(usize::MAX);
            let lines = self.parser.screen().scrollback();
            self.parser.set_scrollback(0);
            if lines > 0 {
                let tall = u16::try_from(lines).unwrap_or(u16::MAX).max(rows);
                self.parser.set_size(tall, cols);
                for offset in (1..=lines).rev() {
                    self.parser.set_scrollback(offset);
                    out.extend_from_slice(b"\x1b[m");
                    if let Some(row) = self.parser.screen().rows_formatted(0, cols).next() {
                        out.extend(row);
                    }
                    out.extend_from_slice(b"\x1b[m\r\n");
                }
                self.parser.set_scrollback(0);
                self.parser.set_size(rows, cols);
                out.extend(b"\r\n".repeat(usize::from(rows)));
            }
        }
        out.extend(self.parser.screen().state_formatted());
        out.extend(self.modes.formatted());
        out
    }

    pub fn set_focus(&mut self, focused: bool) {
        if self.modes.focus_reporting {
            self.write_bytes(if focused { b"\x1b[I" } else { b"\x1b[O" });
        }
    }

    pub fn signal(&self) -> Option<&str> {
        self.signal.as_deref()
    }

    pub fn clear_signal(&mut self) {
        self.signal = None;
    }

    pub fn mark_exited(&mut self, code: i32) {
        self.exit_code = Some(code);
    }

    pub fn is_exited(&self) -> bool {
        self.exit_code.is_some()
    }

    pub fn activity(&self) -> Activity {
        match (self.exit_code, self.last_output) {
            (Some(code), _) => Activity::Exited(code),
            (None, Some(at)) if at.elapsed() < WORKING_WINDOW => Activity::Working,
            (None, _) => Activity::Idle,
        }
    }

    pub fn label(&self) -> String {
        let title = sanitize(self.parser.screen().title());
        let title = title.trim();
        if !title.is_empty() {
            return title.to_string();
        }
        process_name(self.foreground_pid())
            .map(|name| sanitize(&name))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| "shell".to_string())
    }

    pub fn program(&self) -> Option<String> {
        if self.shell_in_foreground() {
            return None;
        }
        let pid = self.foreground_pid();
        process_argv0(pid)
            .or_else(|| process_name(pid))
            .map(|name| sanitize(&name))
            .filter(|name| !name.is_empty())
    }

    pub fn display_name(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.label())
    }

    pub fn branch(&self) -> Option<&str> {
        self.branch.as_deref()
    }

    pub fn refresh_branch(&mut self) {
        self.branch = process_cwd(self.foreground_pid())
            .and_then(|dir| git_branch(&dir))
            .map(|branch| sanitize(&branch))
            .filter(|branch| !branch.is_empty());
    }

    pub fn shell_in_foreground(&self) -> bool {
        let pgrp = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        pgrp == self.child_pid.as_raw()
    }

    pub fn current_dir(&self) -> PathBuf {
        process_cwd(self.child_pid.as_raw()).unwrap_or_else(|| self.cwd.clone())
    }

    fn foreground_pid(&self) -> libc::pid_t {
        let pgrp = unsafe { libc::tcgetpgrp(self.master.as_raw_fd()) };
        if pgrp > 0 {
            pgrp
        } else {
            self.child_pid.as_raw()
        }
    }

    pub fn size(&self) -> (u16, u16) {
        self.parser.screen().size()
    }

    pub fn cell(&self, row: u16, col: u16) -> Option<&vt100::Cell> {
        self.parser.screen().cell(row, col)
    }

    pub fn cursor_line(&self) -> String {
        let screen = self.parser.screen();
        let (_, cols) = screen.size();
        let cursor = screen.cursor_position().0;
        let mut start = cursor;
        while start > 0 && screen.row_wrapped(start - 1) {
            start -= 1;
        }
        screen
            .rows(0, cols)
            .skip(usize::from(start))
            .take(usize::from(cursor - start) + 1)
            .collect()
    }

    pub fn lines_near_cursor(&self) -> String {
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let cursor = screen.cursor_position().0;
        let start = cursor.saturating_sub(PROMPT_LINES_ABOVE_CURSOR);
        let end = cursor
            .saturating_add(PROMPT_LINES_BELOW_CURSOR + 1)
            .min(rows);
        let mut text = String::new();
        for (row, line) in (start..end).zip(screen.rows(0, cols).skip(usize::from(start))) {
            text.push_str(&line);
            if !screen.row_wrapped(row) {
                text.push('\n');
            }
        }
        text
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = clamp_size(rows, cols);
        let screen = self.parser.screen();
        let (old_rows, old_cols) = screen.size();
        if (rows, cols) == (old_rows, old_cols) {
            return;
        }
        self.busy_since = None;
        let (cursor_row, cursor_col) = screen.cursor_position();
        if rows < old_rows && cursor_row >= rows && !screen.alternate_screen() {
            let lift = cursor_row - rows + 1;
            let keep_cursor_visible = format!(
                "\x1b[{old_rows};1H{}\x1b[{};{}H",
                "\n".repeat(usize::from(lift)),
                cursor_row - lift + 1,
                cursor_col + 1
            );
            self.parser.process(keep_cursor_visible.as_bytes());
        }
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
        self.parser.set_size(rows, cols);
    }

    pub fn write_bytes(&mut self, data: &[u8]) {
        if self.input.len() + data.len() > INPUT_QUEUE_MAX {
            self.dropped_input = true;
            return;
        }
        self.input.extend_from_slice(data);
        self.flush_input();
    }

    fn flush_input(&mut self) {
        while !self.input.is_empty() {
            match nix_write(&self.master, &self.input) {
                Ok(0) | Err(Errno::EAGAIN) => break,
                Ok(n) => {
                    self.input.drain(..n);
                }
                Err(Errno::EINTR) => {}
                Err(_) => self.input.clear(),
            }
        }
    }

    pub fn take_dropped_input(&mut self) -> bool {
        std::mem::take(&mut self.dropped_input)
    }

    pub fn at_boundary(&self) -> bool {
        self.scanner.at_boundary()
    }

    pub fn output_generation(&self) -> u64 {
        self.output_generation
    }

    pub fn terminate(&self) {
        if self.exit_code.is_some() {
            return;
        }
        unsafe {
            libc::kill(self.child_pid.as_raw(), libc::SIGHUP);
        }
    }
}

pub fn reap(pid: Pid) -> Option<i32> {
    use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
    match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
        Ok(WaitStatus::Exited(_, code)) => Some(code),
        Ok(WaitStatus::Signaled(_, signal, _)) => Some(128 + signal as i32),
        Ok(_) => None,
        Err(_) => Some(-1),
    }
}

#[cfg(test)]
impl Pane {
    fn with_parser(parser: vt100::Parser) -> Self {
        let pty = openpty(None, None).expect("openpty");
        let (_tx, rx) = mpsc::sync_channel(1);
        Self {
            parser,
            master: pty.master,
            rx,
            reader_stop: Arc::new(AtomicBool::new(true)),
            child_pid: Pid::from_raw(0),
            scanner: Scanner::new(),
            modes: InputModes::default(),
            signal: None,
            exit_code: None,
            last_output: None,
            busy_since: None,
            output_generation: 0,
            input: Vec::new(),
            dropped_input: false,
            screen_reset: false,
            startup: None,
            typed_at: None,
            resumed: None,
            hooked: None,
            worktree: None,
            watched: None,
            scrollback: 0,
            id: 0,
            branch: None,
            name: None,
            cwd: PathBuf::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{argv0_name, git_branch, process_argv0, Event, InputModes, Pane, FINISHED};
    const SCROLLBACK_LINES: usize = 1000;
    use std::time::{Duration, Instant};

    #[test]
    fn program_name_comes_from_argv0() {
        assert_eq!(
            argv0_name(b"/Users/me/.local/bin/claude\0--model\0haiku\0").as_deref(),
            Some("claude")
        );
        assert_eq!(argv0_name(b"codex\0").as_deref(), Some("codex"));
        assert_eq!(argv0_name(b"\0"), None);
        let own = std::env::args().next().unwrap();
        let own = own.rsplit('/').next().unwrap();
        assert_eq!(
            process_argv0(std::process::id() as i32).as_deref(),
            Some(own)
        );
    }

    #[test]
    fn git_branch_reads_head_in_repo_worktree_and_detached() {
        let root = std::env::temp_dir().join(format!("termoil-branch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let repo = root.join("repo");
        std::fs::create_dir_all(repo.join(".git/worktrees/wt")).unwrap();
        std::fs::create_dir_all(repo.join("src/deep")).unwrap();
        std::fs::write(repo.join(".git/HEAD"), "ref: refs/heads/feature/x\n").unwrap();
        assert_eq!(
            git_branch(&repo.join("src/deep")).as_deref(),
            Some("feature/x")
        );

        let worktree = root.join("wt");
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(worktree.join(".git"), "gitdir: ../repo/.git/worktrees/wt\n").unwrap();
        std::fs::write(
            repo.join(".git/worktrees/wt/HEAD"),
            "ref: refs/heads/release\n",
        )
        .unwrap();
        assert_eq!(git_branch(&worktree).as_deref(), Some("release"));

        std::fs::write(repo.join(".git/HEAD"), "0123456789abcdef\n").unwrap();
        assert_eq!(git_branch(&repo).as_deref(), Some("0123456"));
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn pane_with_streak(started_ago: u64, last_ago: u64) -> Pane {
        let mut pane = Pane::with_parser(vt100::Parser::new(5, 20, 0));
        let now = Instant::now();
        pane.busy_since = Some(now - Duration::from_millis(started_ago));
        pane.last_output = Some(now - Duration::from_millis(last_ago));
        pane
    }

    #[test]
    fn long_streak_then_quiet_is_a_finished_turn() {
        let mut pane = pane_with_streak(6000, 2000);
        pane.track_turn();
        assert_eq!(pane.signal(), Some(FINISHED));
        assert!(pane.busy_since.is_none());
    }

    #[test]
    fn short_burst_or_ongoing_work_is_not_finished() {
        let mut short = pane_with_streak(3000, 2000);
        short.track_turn();
        assert_eq!(short.signal(), None);

        let mut working = pane_with_streak(6000, 100);
        working.track_turn();
        assert_eq!(working.signal(), None);
    }

    #[test]
    fn resize_redraws_do_not_count_as_a_turn() {
        let mut pane = pane_with_streak(6000, 2000);
        pane.resize(4, 30);
        pane.track_turn();
        assert_eq!(pane.signal(), None);
    }

    #[test]
    fn finished_clears_when_work_resumes_but_notifications_stay() {
        let mut resumed = pane_with_streak(3000, 0);
        resumed.signal = Some(FINISHED.to_string());
        resumed.track_turn();
        assert_eq!(resumed.signal(), None);

        let mut notified = pane_with_streak(3000, 0);
        notified.signal = Some("Claude needs your permission".to_string());
        notified.track_turn();
        assert_eq!(notified.signal(), Some("Claude needs your permission"));
    }

    fn modes_after(events: &[Event]) -> InputModes {
        let mut modes = InputModes::default();
        for event in events {
            modes.apply(event);
        }
        modes
    }

    #[test]
    fn kitty_stack_push_pop_set() {
        let modes = modes_after(&[
            Event::KittyPush(1),
            Event::KittyPush(3),
            Event::KittySet(8, 2),
            Event::KittyPush(31),
            Event::KittyPop(1),
        ]);
        assert_eq!(modes.kitty_flags, vec![1, 11]);
        assert_eq!(modes.formatted(), b"\x1b[>1u\x1b[>11u");
        let modes = modes_after(&[Event::KittyPush(1), Event::KittyPop(99)]);
        assert!(modes.kitty_flags.is_empty());
        let modes = modes_after(&[Event::KittySet(5, 1), Event::KittySet(4, 3)]);
        assert_eq!(modes.kitty_flags, vec![1]);
    }

    #[test]
    fn kitty_stack_is_bounded() {
        let events: Vec<Event> = (0..100).map(Event::KittyPush).collect();
        let modes = modes_after(&events);
        assert_eq!(modes.kitty_flags.len(), 32);
        assert_eq!(modes.kitty_flags.last(), Some(&99));
    }

    #[test]
    fn other_modes_replay() {
        let modes = modes_after(&[
            Event::ModifyOtherKeys(2),
            Event::FocusReporting(true),
            Event::CursorStyle(5),
        ]);
        assert_eq!(modes.formatted(), b"\x1b[>4;2m\x1b[?1004h\x1b[5 q");
        let modes = modes_after(&[
            Event::ModifyOtherKeys(2),
            Event::ModifyOtherKeys(0),
            Event::FocusReporting(true),
            Event::FocusReporting(false),
            Event::CursorStyle(5),
            Event::CursorStyle(0),
        ]);
        assert!(modes.formatted().is_empty());
    }

    #[test]
    fn replay_reproduces_screen_and_scrollback() {
        let mut source = vt100::Parser::new(5, 20, SCROLLBACK_LINES);
        let text: String = (1..=12)
            .map(|i| format!("\x1b[3{}mline {i}\x1b[m\r\n", i % 8))
            .collect();
        source.process(text.as_bytes());
        source.process(b"\x1b[1mprompt$ \x1b[?2004h");
        let mut pane = Pane::with_parser(source);
        let replay = pane.replay();

        let mut outer = vt100::Parser::new(5, 20, 100);
        outer.process(&replay);
        assert_eq!(outer.screen().contents(), pane.parser.screen().contents());
        assert_eq!(
            outer.screen().cursor_position(),
            pane.parser.screen().cursor_position()
        );
        assert!(outer.screen().bracketed_paste());
        assert!(outer.screen().cell(4, 0).unwrap().bold());
        outer.set_size(20, 20);
        outer.set_scrollback(usize::MAX);
        let history = outer.screen().contents();
        assert!(history.starts_with("line 1\n"), "history: {history:?}");
        assert_eq!(
            outer.screen().cell(0, 0).unwrap().fgcolor(),
            vt100::Color::Idx(1)
        );
    }

    #[test]
    fn replay_of_alternate_screen_enters_it() {
        let mut source = vt100::Parser::new(5, 20, SCROLLBACK_LINES);
        source.process(b"shell output\r\n\x1b[?1049h\x1b[Hvim buffer");
        let mut pane = Pane::with_parser(source);
        let mut outer = vt100::Parser::new(5, 20, 100);
        outer.process(&pane.replay());
        assert!(outer.screen().alternate_screen());
        assert_eq!(outer.screen().contents(), "vim buffer");
    }

    #[test]
    fn prompt_text_follows_screen_rows_around_the_cursor() {
        let mut source = vt100::Parser::new(16, 20, SCROLLBACK_LINES);
        source.process(b"$ claude --model haiku --settings x.json\r\n\r\n");
        source.process(b" Trust this repo?\r\n\r\n > No, exit\r\n   Yes, trust it\r\n\r\n");
        source.process(b" enter to confirm\x1b[7;2H");
        let pane = Pane::with_parser(source);
        assert_eq!(pane.cursor_line(), "   Yes, trust it");
        assert!(pane.lines_near_cursor().contains("enter to confirm"));
        assert!(pane.lines_near_cursor().contains("Trust this repo?"));

        let mut source = vt100::Parser::new(6, 20, SCROLLBACK_LINES);
        source.process(b"Do you want to go?\r\n\xe2\x9e\x9c  repo git log --oneline --graph");
        let pane = Pane::with_parser(source);
        assert!(pane.cursor_line().starts_with("\u{279c}  repo git log"));
        assert!(pane.cursor_line().ends_with("--graph"));
    }

    #[test]
    fn shrinking_keeps_the_cursor_line_visible() {
        let mut source = vt100::Parser::new(10, 20, SCROLLBACK_LINES);
        source.process(b"a\r\nb\r\nc\r\nd\r\ne\r\nf\r\ng\r\nh\r\n$ ");
        let mut pane = Pane::with_parser(source);
        pane.resize(4, 20);
        let screen = pane.parser.screen();
        assert_eq!(screen.contents(), "f\ng\nh\n$ ");
        assert_eq!(screen.cursor_position(), (3, 2));
    }
}
