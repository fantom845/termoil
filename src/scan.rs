const MAX_OSC_BYTES: usize = 4096;
const MAX_CSI_BYTES: usize = 64;
const MAX_NOTIFY_CHARS: usize = 200;

#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Bell,
    Notify(String),
    CursorReport,
    FocusReporting(bool),
    KittyPush(u32),
    KittyPop(u32),
    KittySet(u32, u32),
    ModifyOtherKeys(u32),
    CursorStyle(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    Csi,
    Osc,
    OscEscape,
    String,
    StringEscape,
}

pub struct Scanner {
    state: State,
    buf: Vec<u8>,
    utf8_left: u8,
}

impl Scanner {
    pub fn new() -> Self {
        Self {
            state: State::Ground,
            buf: Vec::new(),
            utf8_left: 0,
        }
    }

    pub fn at_boundary(&self) -> bool {
        self.state == State::Ground && self.utf8_left == 0
    }

    pub fn feed(&mut self, data: &[u8], events: &mut Vec<Event>) {
        for &byte in data {
            self.step(byte, events);
        }
    }

    fn step(&mut self, byte: u8, events: &mut Vec<Event>) {
        match self.state {
            State::Ground => {
                self.utf8_left = match byte {
                    0x80..=0xbf => self.utf8_left.saturating_sub(1),
                    0xc0..=0xdf => 1,
                    0xe0..=0xef => 2,
                    0xf0..=0xf7 => 3,
                    _ => 0,
                };
                match byte {
                    0x1b => self.state = State::Escape,
                    0x07 => events.push(Event::Bell),
                    _ => {}
                }
            }
            State::Escape => {
                self.buf.clear();
                self.state = match byte {
                    b'[' => State::Csi,
                    b']' => State::Osc,
                    b'P' | b'X' | b'^' | b'_' => State::String,
                    0x1b => State::Escape,
                    _ => State::Ground,
                };
            }
            State::Csi => match byte {
                0x40..=0x7e => {
                    self.csi(byte, events);
                    self.state = State::Ground;
                }
                0x1b => self.state = State::Escape,
                _ if self.buf.len() < MAX_CSI_BYTES => self.buf.push(byte),
                _ => {}
            },
            State::Osc => match byte {
                0x07 => {
                    self.osc(events);
                    self.state = State::Ground;
                }
                0x1b => self.state = State::OscEscape,
                _ if self.buf.len() < MAX_OSC_BYTES => self.buf.push(byte),
                _ => {}
            },
            State::OscEscape => {
                if byte == b'\\' {
                    self.osc(events);
                    self.state = State::Ground;
                } else {
                    self.state = State::Escape;
                    self.step(byte, events);
                }
            }
            State::String => {
                if byte == 0x1b {
                    self.state = State::StringEscape;
                }
            }
            State::StringEscape => {
                if byte == b'\\' {
                    self.state = State::Ground;
                } else {
                    self.state = State::Escape;
                    self.step(byte, events);
                }
            }
        }
    }

    fn csi(&self, final_byte: u8, events: &mut Vec<Event>) {
        let (marker, rest) = match self.buf.first() {
            Some(&m @ (b'?' | b'>' | b'<' | b'=')) => (Some(m), &self.buf[1..]),
            _ => (None, &self.buf[..]),
        };
        let intermediate_start = rest
            .iter()
            .position(|b| (0x20..=0x2f).contains(b))
            .unwrap_or(rest.len());
        let (params, intermediates) = rest.split_at(intermediate_start);
        let params: Vec<Option<u32>> = params
            .split(|&b| b == b';')
            .map(|p| {
                let digits = p.split(|&b| b == b':').next().unwrap_or(&[]);
                std::str::from_utf8(digits).ok()?.parse().ok()
            })
            .collect();
        let param = |i: usize| params.get(i).copied().flatten();

        match (marker, intermediates, final_byte) {
            (None, b"", b'n') if param(0) == Some(6) => events.push(Event::CursorReport),
            (Some(b'?'), b"", b'h' | b'l') if params.contains(&Some(1004)) => {
                events.push(Event::FocusReporting(final_byte == b'h'));
            }
            (Some(b'>'), b"", b'u') => events.push(Event::KittyPush(param(0).unwrap_or(0))),
            (Some(b'<'), b"", b'u') => events.push(Event::KittyPop(param(0).unwrap_or(1))),
            (Some(b'='), b"", b'u') => events.push(Event::KittySet(
                param(0).unwrap_or(0),
                param(1).unwrap_or(1),
            )),
            (Some(b'>'), b"", b'm') if param(0) == Some(4) => {
                events.push(Event::ModifyOtherKeys(param(1).unwrap_or(0)));
            }
            (None, b" ", b'q') => events.push(Event::CursorStyle(param(0).unwrap_or(0))),
            _ => {}
        }
    }

    fn osc(&self, events: &mut Vec<Event>) {
        let text = String::from_utf8_lossy(&self.buf);
        let (code, rest) = text.split_once(';').unwrap_or((&text, ""));
        let message = match code {
            "9" if rest.starts_with("4;") => None,
            "9" => Some(rest.to_string()),
            "99" => Some(rest.split_once(';').map_or(rest, |(_, p)| p).to_string()),
            "777" => rest
                .strip_prefix("notify;")
                .map(|r| match r.split_once(';') {
                    Some((title, body)) if !body.is_empty() => format!("{title}: {body}"),
                    Some((title, _)) => title.to_string(),
                    None => r.to_string(),
                }),
            _ => None,
        };
        if let Some(message) = message {
            events.push(Event::Notify(
                message.trim().chars().take(MAX_NOTIFY_CHARS).collect(),
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Event, Scanner};

    #[test]
    fn boundary_only_between_sequences_and_characters() {
        let mut scanner = Scanner::new();
        let mut events = Vec::new();
        for (chunk, at_boundary) in [
            (&b"plain"[..], true),
            ("é".as_bytes()[..1].as_ref(), false),
            ("é".as_bytes()[1..].as_ref(), true),
            (b"\x1b]0;title", false),
            (b"\x07", true),
            (b"\x1b[3", false),
            (b"1m", true),
        ] {
            scanner.feed(chunk, &mut events);
            assert_eq!(scanner.at_boundary(), at_boundary, "after {chunk:?}");
        }
    }

    fn scan_chunks(chunks: &[&[u8]]) -> Vec<Event> {
        let mut scanner = Scanner::new();
        let mut events = Vec::new();
        for chunk in chunks {
            scanner.feed(chunk, &mut events);
        }
        events
    }

    fn scan(data: &[u8]) -> Vec<Event> {
        scan_chunks(&[data])
    }

    #[test]
    fn cursor_report_requests() {
        assert_eq!(scan(b"abc\x1b[6ndef"), vec![Event::CursorReport]);
        assert_eq!(
            scan(b"\x1b[6n\x1b[6n"),
            vec![Event::CursorReport, Event::CursorReport]
        );
        assert!(scan(b"\x1b[5n\x1b[6m\x1b[?6n").is_empty());
    }

    #[test]
    fn every_split_position_gives_the_same_events() {
        let data: &[u8] =
            b"x\x1b[6ny\x07z\x1b]9;Approve?\x07\x1b]0;title\x07\x1b[>1u\x1b[?1004h\x1b]777;notify;Codex;Done\x1b\\";
        let whole = scan(data);
        assert_eq!(
            whole,
            vec![
                Event::CursorReport,
                Event::Bell,
                Event::Notify("Approve?".into()),
                Event::KittyPush(1),
                Event::FocusReporting(true),
                Event::Notify("Codex: Done".into()),
            ]
        );
        for split in 1..data.len() {
            let (a, b) = data.split_at(split);
            assert_eq!(scan_chunks(&[a, b]), whole, "split at {split}");
        }
        let bytes: Vec<&[u8]> = data.chunks(1).collect();
        assert_eq!(scan_chunks(&bytes), whole);
    }

    #[test]
    fn bel_that_ends_an_osc_is_not_a_bell() {
        assert!(scan(b"\x1b]0;my title\x07\x1b]2;other\x07").is_empty());
        assert_eq!(scan(b"\x1b]0;t\x07\x07"), vec![Event::Bell]);
    }

    #[test]
    fn notifications() {
        assert_eq!(
            scan(b"\x1b]9;Claude needs your permission\x1b\\"),
            vec![Event::Notify("Claude needs your permission".into())]
        );
        assert_eq!(
            scan(b"\x1b]99;i=1:d=0;Build finished\x07"),
            vec![Event::Notify("Build finished".into())]
        );
        assert_eq!(
            scan(b"\x1b]777;notify;Codex;Approval requested\x07"),
            vec![Event::Notify("Codex: Approval requested".into())]
        );
    }

    #[test]
    fn progress_and_other_oscs_are_ignored() {
        assert!(scan(b"\x1b]9;4;1;50\x07\x1b]9;4;0;\x07").is_empty());
        assert!(scan(b"\x1b]8;;https://example.com\x07link\x1b]8;;\x07").is_empty());
        assert!(scan(b"\x1b]52;c;aGVsbG8=\x07").is_empty());
        assert!(scan(b"\x1b]777;preexec\x07").is_empty());
    }

    #[test]
    fn bells_inside_dcs_and_apc_strings_are_ignored() {
        assert!(scan(b"\x1bP1$r0m\x07still dcs\x1b\\").is_empty());
        assert!(scan(b"\x1b_Gf=100;AAAA\x07\x1b\\").is_empty());
        assert_eq!(scan(b"\x1b_Gx\x1b\\\x07"), vec![Event::Bell]);
    }

    #[test]
    fn escape_aborts_an_unfinished_osc() {
        assert_eq!(
            scan(b"\x1b]9;never closed\x1b[6n"),
            vec![Event::CursorReport]
        );
    }

    #[test]
    fn keyboard_and_cursor_modes() {
        assert_eq!(
            scan(b"\x1b[>5u\x1b[<u\x1b[<3u\x1b[=7;2u\x1b[=1u\x1b[?u"),
            vec![
                Event::KittyPush(5),
                Event::KittyPop(1),
                Event::KittyPop(3),
                Event::KittySet(7, 2),
                Event::KittySet(1, 1),
            ]
        );
        assert_eq!(
            scan(b"\x1b[>4;2m\x1b[>4m\x1b[>1;2m"),
            vec![Event::ModifyOtherKeys(2), Event::ModifyOtherKeys(0)]
        );
        assert_eq!(
            scan(b"\x1b[5 q\x1b[ q\x1b[u"),
            vec![Event::CursorStyle(5), Event::CursorStyle(0)]
        );
        assert_eq!(
            scan(b"\x1b[?1004;2004h\x1b[?1004l\x1b[?2004h"),
            vec![Event::FocusReporting(true), Event::FocusReporting(false)]
        );
    }

    #[test]
    fn long_notifications_are_truncated() {
        let mut data = b"\x1b]9;".to_vec();
        data.extend(std::iter::repeat_n(b'a', 10_000));
        data.push(0x07);
        let events = scan(&data);
        assert!(matches!(&events[..], [Event::Notify(m)] if m.len() == 200));
    }
}
