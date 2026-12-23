use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const MAX_PENDING: usize = 1 << 20;

#[derive(Debug, PartialEq)]
pub enum Input {
    Key(KeyCode, KeyModifiers),
    Mouse(MouseEvent),
    Paste(String),
}

#[derive(Default)]
pub struct InputParser {
    pending: Vec<u8>,
}

enum Step {
    Done(usize, Option<Input>),
    NeedMore,
}

fn modifiers_from_param(param: u16) -> KeyModifiers {
    let bits = param.saturating_sub(1);
    let mut modifiers = KeyModifiers::NONE;
    if bits & 1 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if bits & 2 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if bits & 4 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    modifiers
}

fn control_key(byte: u8) -> Input {
    match byte {
        b'\r' | b'\n' => Input::Key(KeyCode::Enter, KeyModifiers::NONE),
        b'\t' => Input::Key(KeyCode::Tab, KeyModifiers::NONE),
        0x7f | 0x08 => Input::Key(KeyCode::Backspace, KeyModifiers::NONE),
        0x00 => Input::Key(KeyCode::Char(' '), KeyModifiers::CONTROL),
        _ => Input::Key(
            KeyCode::Char(char::from(byte + b'a' - 1)),
            KeyModifiers::CONTROL,
        ),
    }
}

fn csi_key(params: &[u16], final_byte: u8) -> Option<Input> {
    let modifiers = modifiers_from_param(params.get(1).copied().unwrap_or(1));
    let code = match final_byte {
        b'A' => KeyCode::Up,
        b'B' => KeyCode::Down,
        b'C' => KeyCode::Right,
        b'D' => KeyCode::Left,
        b'H' => KeyCode::Home,
        b'F' => KeyCode::End,
        b'Z' => return Some(Input::Key(KeyCode::BackTab, KeyModifiers::SHIFT)),
        b'~' => match params.first().copied().unwrap_or(0) {
            1 | 7 => KeyCode::Home,
            2 => KeyCode::Insert,
            3 => KeyCode::Delete,
            4 | 8 => KeyCode::End,
            5 => KeyCode::PageUp,
            6 => KeyCode::PageDown,
            _ => return None,
        },
        _ => return None,
    };
    Some(Input::Key(code, modifiers))
}

fn sgr_mouse(params: &[u16], final_byte: u8) -> Option<Input> {
    let [button, column, row] = params else {
        return None;
    };
    let mut modifiers = KeyModifiers::NONE;
    if button & 4 != 0 {
        modifiers |= KeyModifiers::SHIFT;
    }
    if button & 8 != 0 {
        modifiers |= KeyModifiers::ALT;
    }
    if button & 16 != 0 {
        modifiers |= KeyModifiers::CONTROL;
    }
    let pressed = final_byte == b'M';
    let kind = match (button & !(4 | 8 | 16), pressed) {
        (0, true) => MouseEventKind::Down(MouseButton::Left),
        (1, true) => MouseEventKind::Down(MouseButton::Middle),
        (2, true) => MouseEventKind::Down(MouseButton::Right),
        (0, false) => MouseEventKind::Up(MouseButton::Left),
        (1, false) => MouseEventKind::Up(MouseButton::Middle),
        (2, false) => MouseEventKind::Up(MouseButton::Right),
        (32, _) => MouseEventKind::Drag(MouseButton::Left),
        (35, _) => MouseEventKind::Moved,
        (64, _) => MouseEventKind::ScrollUp,
        (65, _) => MouseEventKind::ScrollDown,
        _ => return None,
    };
    Some(Input::Mouse(MouseEvent {
        kind,
        column: column.saturating_sub(1),
        row: row.saturating_sub(1),
        modifiers,
    }))
}

fn parse_params(bytes: &[u8]) -> Vec<u16> {
    bytes
        .split(|&b| b == b';')
        .map(|part| {
            part.iter()
                .take_while(|b| b.is_ascii_digit())
                .fold(0u16, |n, b| {
                    n.saturating_mul(10).saturating_add(u16::from(b - b'0'))
                })
        })
        .collect()
}

fn step(bytes: &[u8]) -> Step {
    let first = bytes[0];
    if first != 0x1b {
        if first < 0x20 || first == 0x7f {
            return Step::Done(1, Some(control_key(first)));
        }
        let width = match first {
            0x00..=0x7f => 1,
            0xc0..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf7 => 4,
            _ => return Step::Done(1, None),
        };
        if bytes.len() < width {
            return Step::NeedMore;
        }
        let key = std::str::from_utf8(&bytes[..width])
            .ok()
            .and_then(|s| s.chars().next())
            .map(|c| Input::Key(KeyCode::Char(c), KeyModifiers::NONE));
        return Step::Done(width, key);
    }
    let Some(&second) = bytes.get(1) else {
        return Step::NeedMore;
    };
    match second {
        b'[' => {
            if bytes.starts_with(PASTE_START) {
                let body = &bytes[PASTE_START.len()..];
                return match body.windows(PASTE_END.len()).position(|w| w == PASTE_END) {
                    Some(end) => Step::Done(
                        PASTE_START.len() + end + PASTE_END.len(),
                        Some(Input::Paste(
                            String::from_utf8_lossy(&body[..end]).into_owned(),
                        )),
                    ),
                    None => Step::NeedMore,
                };
            }
            if PASTE_START.starts_with(bytes) {
                return Step::NeedMore;
            }
            let body = &bytes[2..];
            let Some(end) = body.iter().position(|b| (0x40..=0x7e).contains(b)) else {
                return Step::NeedMore;
            };
            let final_byte = body[end];
            let consumed = 2 + end + 1;
            let input = match body.first() {
                Some(b'<') => sgr_mouse(&parse_params(&body[1..end]), final_byte),
                _ => csi_key(&parse_params(&body[..end]), final_byte),
            };
            Step::Done(consumed, input)
        }
        b'O' => {
            let Some(&third) = bytes.get(2) else {
                return Step::NeedMore;
            };
            let code = match third {
                b'A' => KeyCode::Up,
                b'B' => KeyCode::Down,
                b'C' => KeyCode::Right,
                b'D' => KeyCode::Left,
                b'H' => KeyCode::Home,
                b'F' => KeyCode::End,
                b'P' => KeyCode::F(1),
                b'Q' => KeyCode::F(2),
                b'R' => KeyCode::F(3),
                b'S' => KeyCode::F(4),
                _ => return Step::Done(3, None),
            };
            Step::Done(3, Some(Input::Key(code, KeyModifiers::NONE)))
        }
        0x1b => Step::Done(1, Some(Input::Key(KeyCode::Esc, KeyModifiers::NONE))),
        _ => match step(&bytes[1..]) {
            Step::Done(n, Some(Input::Key(code, modifiers))) => {
                Step::Done(1 + n, Some(Input::Key(code, modifiers | KeyModifiers::ALT)))
            }
            Step::Done(n, _) => Step::Done(1 + n, None),
            Step::NeedMore => Step::NeedMore,
        },
    }
}

impl InputParser {
    pub fn feed(&mut self, bytes: &[u8], out: &mut Vec<Input>) {
        self.pending.extend_from_slice(bytes);
        let mut start = 0;
        while start < self.pending.len() {
            match step(&self.pending[start..]) {
                Step::Done(n, input) => {
                    out.extend(input);
                    start += n;
                }
                Step::NeedMore => break,
            }
        }
        self.pending.drain(..start);
        if self.pending.len() > MAX_PENDING {
            self.pending.clear();
        }
    }

    pub fn flush(&mut self, out: &mut Vec<Input>) {
        if self.pending == b"\x1b" {
            out.push(Input::Key(KeyCode::Esc, KeyModifiers::NONE));
            self.pending.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Input, InputParser};
    use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEventKind};

    fn parse_all(chunks: &[&[u8]]) -> Vec<Input> {
        let mut parser = InputParser::default();
        let mut out = Vec::new();
        for chunk in chunks {
            parser.feed(chunk, &mut out);
        }
        parser.flush(&mut out);
        out
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Input {
        Input::Key(code, modifiers)
    }

    #[test]
    fn plain_keys_and_controls() {
        assert_eq!(
            parse_all(&[b"n,\r\t\x7f\x03\x00"]),
            vec![
                key(KeyCode::Char('n'), KeyModifiers::NONE),
                key(KeyCode::Char(','), KeyModifiers::NONE),
                key(KeyCode::Enter, KeyModifiers::NONE),
                key(KeyCode::Tab, KeyModifiers::NONE),
                key(KeyCode::Backspace, KeyModifiers::NONE),
                key(KeyCode::Char('c'), KeyModifiers::CONTROL),
                key(KeyCode::Char(' '), KeyModifiers::CONTROL),
            ]
        );
    }

    #[test]
    fn cursor_keys_backtab_and_alt() {
        assert_eq!(
            parse_all(&[b"\x1b[A\x1bOB\x1b[1;5C\x1b[Z\x1bx\x1b[5~"]),
            vec![
                key(KeyCode::Up, KeyModifiers::NONE),
                key(KeyCode::Down, KeyModifiers::NONE),
                key(KeyCode::Right, KeyModifiers::CONTROL),
                key(KeyCode::BackTab, KeyModifiers::SHIFT),
                key(KeyCode::Char('x'), KeyModifiers::ALT),
                key(KeyCode::PageUp, KeyModifiers::NONE),
            ]
        );
    }

    #[test]
    fn utf8_split_across_chunks() {
        let bytes = "é".as_bytes();
        assert_eq!(
            parse_all(&[&bytes[..1], &bytes[1..]]),
            vec![key(KeyCode::Char('é'), KeyModifiers::NONE)]
        );
    }

    #[test]
    fn lone_escape_needs_flush() {
        let mut parser = InputParser::default();
        let mut out = Vec::new();
        parser.feed(b"\x1b", &mut out);
        assert!(out.is_empty());
        parser.flush(&mut out);
        assert_eq!(out, vec![key(KeyCode::Esc, KeyModifiers::NONE)]);
    }

    #[test]
    fn sgr_mouse_click_and_motion() {
        let out = parse_all(&[b"\x1b[<0;10;5M\x1b[<35;11;5M\x1b[<0;10;5m"]);
        let kinds: Vec<_> = out
            .iter()
            .map(|i| match i {
                Input::Mouse(m) => (m.kind, m.column, m.row),
                other => panic!("not a mouse event: {other:?}"),
            })
            .collect();
        assert_eq!(
            kinds,
            vec![
                (MouseEventKind::Down(MouseButton::Left), 9, 4),
                (MouseEventKind::Moved, 10, 4),
                (MouseEventKind::Up(MouseButton::Left), 9, 4),
            ]
        );
    }

    #[test]
    fn bracketed_paste_is_one_event_even_when_split() {
        assert_eq!(
            parse_all(&[b"\x1b[20", b"0~xx\x1bqq", b"\x1b[201~n"]),
            vec![
                Input::Paste("xx\x1bqq".to_string()),
                key(KeyCode::Char('n'), KeyModifiers::NONE),
            ]
        );
    }
}
