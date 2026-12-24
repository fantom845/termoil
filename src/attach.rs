use crate::App;
use anyhow::Result;
use crossterm::{
    event::{
        self, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyEventKind,
    },
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen},
};
use nix::poll::{poll, PollFd, PollFlags};
use ratatui::{backend::Backend, Terminal};
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::time::Duration;

const POLL_MS: u8 = 4;
const INPUT_BUF_SIZE: usize = 4096;
const LONE_ESCAPE_POLLS: u8 = 2;
const DETACH_SEQUENCES: &[&[u8]] = &[
    b"\x00",
    b"\x1b[32;5u",
    b"\x1b[32;5:1u",
    b"\x1b[32;6u",
    b"\x1b[27;5;32~",
    b"\x1b[27;6;32~",
];

const ENTER: &[u8] = b"\x1b[?2026h\x1b[22;0t\x1b[?2004l\x1b[m\x1b[r\x1b[H\x1b[2J\x1b[3J";

pub const RESET: &[u8] = b"\x1b[?2026l\x1b[<99u\x1b[>4;0m\x1b[?1004l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1l\x1b>\x1b[0 q\x1b[?25h\x1b[m\x1b[r\x1b[?1049l\x1b[<99u\x1b[23;0t";

pub enum End {
    Detached,
    InputClosed,
}

pub fn write_stdout(bytes: &[u8]) {
    let mut out = io::stdout().lock();
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

pub fn split_input(carry: &mut Vec<u8>, incoming: &[u8]) -> (Vec<u8>, bool) {
    carry.extend_from_slice(incoming);
    let mut i = 0;
    while i < carry.len() {
        let rest = &carry[i..];
        if DETACH_SEQUENCES.iter().any(|seq| rest.starts_with(seq)) {
            let forward = carry[..i].to_vec();
            carry.clear();
            return (forward, true);
        }
        if rest[0] == 0x1b
            && DETACH_SEQUENCES
                .iter()
                .any(|seq| seq.len() > rest.len() && seq.starts_with(rest))
        {
            break;
        }
        i += 1;
    }
    let forward = carry[..i].to_vec();
    carry.drain(..i);
    (forward, false)
}

pub fn run<B: Backend + Write>(
    terminal: &mut Terminal<B>,
    app: &mut App,
    idx: usize,
) -> Result<End> {
    while event::poll(Duration::ZERO)? {
        if let Event::Key(key) = event::read()? {
            if key.kind == KeyEventKind::Press {
                if let Some(bytes) = crate::encode_key(key.code, key.modifiers) {
                    app.panes[idx].write_bytes(&bytes);
                }
            }
        }
    }
    execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        LeaveAlternateScreen
    )?;

    let mut size = crossterm::terminal::size()?;
    let pane = &mut app.panes[idx];
    pane.resize(size.1, size.0);
    pane.clear_signal();
    let was_running = !pane.is_exited();
    let mut screen = ENTER.to_vec();
    screen.extend(pane.replay());
    screen.extend_from_slice(b"\x1b[?2026l");
    write_stdout(&screen);
    pane.set_focus(true);

    let end = forward_until_detach(app, idx, was_running, &mut size);

    write_stdout(RESET);
    if let Some(pane) = app.panes.get_mut(idx) {
        pane.set_focus(false);
    }
    execute!(
        terminal.backend_mut(),
        EnterAlternateScreen,
        EnableMouseCapture,
        EnableBracketedPaste
    )?;
    terminal.clear()?;
    let area = terminal.size()?;
    app.resize_all_to_grid(area.height, area.width);
    end
}

fn forward_until_detach(
    app: &mut App,
    idx: usize,
    was_running: bool,
    size: &mut (u16, u16),
) -> Result<End> {
    let stdin = io::stdin();
    let mut buf = [0u8; INPUT_BUF_SIZE];
    let mut carry = Vec::new();
    let mut carry_polls = 0u8;
    loop {
        let newly = app.pump(Some(idx), &mut write_stdout);
        app.notify(&newly, true);
        app.poll_echo();
        if was_running && app.panes[idx].is_exited() {
            return Ok(End::Detached);
        }

        if let Ok(current) = crossterm::terminal::size() {
            if current != *size {
                *size = current;
                app.panes[idx].resize(current.1, current.0);
            }
        }

        let mut fds = [PollFd::new(stdin.as_fd(), PollFlags::POLLIN)];
        let ready = poll(&mut fds, POLL_MS)?;
        if ready == 0 {
            if !carry.is_empty() {
                carry_polls += 1;
                if carry_polls >= LONE_ESCAPE_POLLS {
                    app.panes[idx].write_bytes(&carry);
                    carry.clear();
                    carry_polls = 0;
                }
            }
            continue;
        }
        let n = match nix::unistd::read(libc::STDIN_FILENO, &mut buf) {
            Ok(0) => return Ok(End::InputClosed),
            Ok(n) => n,
            Err(nix::errno::Errno::EINTR | nix::errno::Errno::EAGAIN) => continue,
            Err(err) => return Err(err.into()),
        };
        carry_polls = 0;
        let (forward, detach) = split_input(&mut carry, &buf[..n]);
        if !forward.is_empty() {
            app.key_sent(idx);
            app.panes[idx].write_bytes(&forward);
        }
        if detach {
            return Ok(End::Detached);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::split_input;

    fn split_chunks(chunks: &[&[u8]]) -> (Vec<u8>, bool, Vec<u8>) {
        let mut carry = Vec::new();
        let mut forwarded = Vec::new();
        for chunk in chunks {
            let (forward, detach) = split_input(&mut carry, chunk);
            forwarded.extend(forward);
            if detach {
                return (forwarded, true, carry);
            }
        }
        (forwarded, false, carry)
    }

    #[test]
    fn plain_input_passes_through() {
        let paste = b"\x1b[200~line one\nline two\x1b[201~\x1b[13;2u\x1b[A";
        assert_eq!(split_chunks(&[paste]), (paste.to_vec(), false, vec![]));
    }

    #[test]
    fn ctrl_space_detaches_and_drops_the_rest() {
        assert_eq!(split_chunks(&[b"ls\x00q"]), (b"ls".to_vec(), true, vec![]));
    }

    #[test]
    fn encoded_ctrl_space_detaches_even_when_split() {
        for seq in [&b"\x1b[32;5u"[..], b"\x1b[27;5;32~", b"\x1b[32;6u"] {
            for split in 1..seq.len() {
                let (a, b) = seq.split_at(split);
                let (forwarded, detach, _) = split_chunks(&[b"x", a, b]);
                assert!(detach, "{seq:?} split at {split}");
                assert_eq!(forwarded, b"x");
            }
        }
    }

    #[test]
    fn possible_prefix_waits_for_more_input() {
        let (forwarded, detach, carry) = split_chunks(&[b"ab\x1b[3"]);
        assert_eq!(
            (forwarded, detach, carry),
            (b"ab".to_vec(), false, b"\x1b[3".to_vec())
        );
        let (forwarded, detach, carry) = split_chunks(&[b"ab\x1b[3", b"~"]);
        assert_eq!(
            (forwarded, detach, carry),
            (b"ab\x1b[3~".to_vec(), false, vec![])
        );
    }

    #[test]
    fn other_kitty_keys_are_not_detach() {
        let keys = b"\x1b[32;2u\x1b[97;5u\x1b[32u";
        assert_eq!(split_chunks(&[keys]), (keys.to_vec(), false, vec![]));
    }
}
