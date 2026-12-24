use anyhow::Result;
use nix::errno::Errno;
use nix::pty::openpty;
use nix::sys::select::{select, FdSet};
use nix::sys::time::{TimeVal, TimeValLike};
use nix::unistd::{close, dup2, execvp, fork, read, setsid, write as nix_write, ForkResult, Pid};
use std::ffi::CString;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const PTY_READ_BUF_SIZE: usize = 16384;
const PTY_QUEUE_CHUNKS: usize = 16;
const PTY_TICK_BUDGET_BYTES: usize = 64 * 1024;
const READER_WAKE_MS: i64 = 50;
const READER_BACKLOG_WAKE_MS: i64 = 2;
const MIN_PANE_SIZE: u16 = 2;
const PROMPT_SETTLE: Duration = Duration::from_millis(500);

pub struct Pane {
    parser: vt100::Parser,
    master: OwnedFd,
    rx: Receiver<Vec<u8>>,
    reader_stop: Arc<AtomicBool>,
    pub child_pid: Pid,
    dsr_tail: Vec<u8>,
    output_generation: u64,
    last_output: Option<Instant>,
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

impl Pane {
    pub fn spawn_shell(rows: u16, cols: u16) -> Result<Self> {
        let (rows, cols) = clamp_size(rows, cols);
        let pty = openpty(None, None)?;
        let slave_raw = pty.slave.as_raw_fd();

        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe { libc::ioctl(slave_raw, libc::TIOCSWINSZ, &ws) };

        match unsafe { fork() }? {
            ForkResult::Child => {
                drop(pty.master);
                let _ = setsid();
                unsafe { libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0) };

                let _ = dup2(slave_raw, 0);
                let _ = dup2(slave_raw, 1);
                let _ = dup2(slave_raw, 2);
                if slave_raw > 2 {
                    let _ = close(slave_raw);
                }

                let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string());
                let shell_c = CString::new(shell.as_str()).unwrap();
                let term = CString::new("TERM=xterm-256color").unwrap();
                unsafe { libc::putenv(term.into_raw()) };

                let _ = execvp(&shell_c, &[&shell_c]);
                std::process::exit(1);
            }
            ForkResult::Parent { child } => {
                drop(pty.slave);

                let (tx, rx) = mpsc::sync_channel(PTY_QUEUE_CHUNKS);
                let reader_fd = pty.master.try_clone()?;
                let reader_stop = Arc::new(AtomicBool::new(false));
                let stop = Arc::clone(&reader_stop);
                thread::spawn(move || read_loop(reader_fd, tx, stop));

                Ok(Self {
                    parser: vt100::Parser::new(rows, cols, 1000),
                    master: pty.master,
                    rx,
                    reader_stop,
                    child_pid: child,
                    dsr_tail: Vec::new(),
                    output_generation: 0,
                    last_output: None,
                })
            }
        }
    }

    pub fn read_available(&mut self) {
        let mut dsr_count = 0u32;
        let mut processed = 0;
        while processed < PTY_TICK_BUDGET_BYTES {
            let Ok(data) = self.rx.try_recv() else {
                break;
            };
            processed += data.len();
            self.output_generation = self.output_generation.wrapping_add(1);
            dsr_count += scan_dsr(&mut self.dsr_tail, &data);
            self.parser.process(&data);
        }
        if processed > 0 {
            self.last_output = Some(Instant::now());
        }
        for _ in 0..dsr_count {
            let (row, col) = self.parser.screen().cursor_position();
            let resp = format!("\x1b[{};{}R", row + 1, col + 1);
            let _ = self.write_bytes(resp.as_bytes());
        }
    }

    pub fn screen_contents(&self) -> String {
        self.parser.screen().contents()
    }

    pub fn scrollback_len(&self) -> usize {
        self.parser.screen().scrollback()
    }

    pub fn contents_with_scrollback(&self) -> String {
        self.parser.screen().contents()
    }

    pub fn cursor_position(&self) -> (u16, u16) {
        self.parser.screen().cursor_position()
    }

    pub fn hide_cursor(&self) -> bool {
        self.parser.screen().hide_cursor()
    }

    pub fn mouse_protocol_mode(&self) -> vt100::MouseProtocolMode {
        self.parser.screen().mouse_protocol_mode()
    }

    pub fn mouse_protocol_encoding(&self) -> vt100::MouseProtocolEncoding {
        self.parser.screen().mouse_protocol_encoding()
    }

    pub fn cell(&self, row: u16, col: u16) -> Option<&vt100::Cell> {
        self.parser.screen().cell(row, col)
    }

    pub fn cursor_line(&self) -> String {
        let screen = self.parser.screen();
        let cursor_row = screen.cursor_position().0 as usize;
        let contents = screen.contents();
        contents.lines().nth(cursor_row).unwrap_or("").to_string()
    }

    pub fn lines_near_cursor(&self) -> String {
        let screen = self.parser.screen();
        let cursor_row = screen.cursor_position().0 as usize;
        let contents = screen.contents();
        let lines: Vec<&str> = contents.lines().collect();
        if lines.is_empty() {
            return String::new();
        }

        let clamped_row = cursor_row.min(lines.len().saturating_sub(1));
        let start = clamped_row.saturating_sub(5);
        let end = clamped_row + 1;
        lines[start..end].join("\n")
    }

    pub fn resize(&mut self, rows: u16, cols: u16) {
        let (rows, cols) = clamp_size(rows, cols);
        let ws = libc::winsize {
            ws_row: rows,
            ws_col: cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe { libc::ioctl(self.master.as_raw_fd(), libc::TIOCSWINSZ, &ws) };
        self.parser.set_size(rows, cols);
    }

    pub fn write_bytes(&mut self, data: &[u8]) -> Result<()> {
        let _ = nix_write(&self.master, data);
        Ok(())
    }

    pub fn output_generation(&self) -> u64 {
        self.output_generation
    }

    pub fn quiet(&self) -> bool {
        self.last_output
            .is_none_or(|at| at.elapsed() >= PROMPT_SETTLE)
    }

    pub fn terminate(&self) {
        unsafe {
            libc::kill(self.child_pid.as_raw(), libc::SIGHUP);
        }
    }
}

pub fn reap_exited_children() {
    use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
    while let Ok(status) = waitpid(None, Some(WaitPidFlag::WNOHANG)) {
        if status == WaitStatus::StillAlive {
            break;
        }
    }
}

fn scan_dsr(tail: &mut Vec<u8>, data: &[u8]) -> u32 {
    let mut check = std::mem::take(tail);
    check.extend_from_slice(data);
    let count = check.windows(4).filter(|w| *w == b"\x1b[6n").count() as u32;
    let tail_start = check.len().saturating_sub(3);
    *tail = check[tail_start..].to_vec();
    count
}

#[cfg(test)]
mod tests {
    use super::scan_dsr;

    fn scan_chunks(chunks: &[&[u8]]) -> u32 {
        let mut tail = Vec::new();
        chunks.iter().map(|chunk| scan_dsr(&mut tail, chunk)).sum()
    }

    #[test]
    fn dsr_in_one_chunk() {
        assert_eq!(scan_chunks(&[b"abc\x1b[6ndef"]), 1);
    }

    #[test]
    fn dsr_split_at_every_position() {
        let seq = b"xx\x1b[6nyy";
        for split in 1..seq.len() {
            let (a, b) = seq.split_at(split);
            assert_eq!(scan_chunks(&[a, b]), 1, "split at {split}");
        }
    }

    #[test]
    fn dsr_split_across_one_byte_chunks() {
        let chunks: Vec<&[u8]> = b"\x1b[6n".chunks(1).collect();
        assert_eq!(scan_chunks(&chunks), 1);
    }

    #[test]
    fn two_dsr_requests_count_twice() {
        assert_eq!(scan_chunks(&[b"\x1b[6n\x1b[", b"6n"]), 2);
    }

    #[test]
    fn similar_sequences_do_not_count() {
        assert_eq!(scan_chunks(&[b"\x1b[5n\x1b[6m\x1b[?6n"]), 0);
    }
}
