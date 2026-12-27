use crate::config::DetachKey;

pub const LONE_ESCAPE_POLLS: u8 = 2;
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const CTRL: u32 = 4;
const SHIFT: u32 = 1;
const LOCKS: u32 = 64 | 128;

pub const ENTER: &[u8] = b"\x1b[?2026h\x1b[22;0t\x1b[?2004l\x1b[m\x1b[r\x1b[H\x1b[2J\x1b[3J";

pub const RESET: &[u8] = b"\x1b[?2026l\x1b[<99u\x1b[>4;0m\x1b[?1004l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1l\x1b>\x1b[0 q\x1b[?25h\x1b[m\x1b[r\x1b[?1049l\x1b[<99u\x1b[23;0t";

enum Detach {
    At(usize),
    Incomplete,
    No,
}

fn is_ctrl(modifiers: Option<u32>) -> bool {
    let bits = modifiers.unwrap_or(1).saturating_sub(1) & !LOCKS;
    bits == CTRL || bits == CTRL | SHIFT
}

fn number(field: Option<&[u8]>) -> Option<u32> {
    std::str::from_utf8(field?).ok()?.parse().ok()
}

fn detach_at(rest: &[u8], key: DetachKey) -> Detach {
    match rest {
        [byte, ..] if *byte == key.byte() => return Detach::At(1),
        [0x1b] | [0x1b, b'['] => return Detach::Incomplete,
        [0x1b, b'[', ..] => {}
        _ => return Detach::No,
    }
    let params_end = rest[2..]
        .iter()
        .position(|b| !(0x30..=0x3f).contains(b))
        .map(|i| i + 2);
    let Some(end) = params_end else {
        return Detach::Incomplete;
    };
    let mut fields = rest[2..end].split(|&b| b == b';');
    let detach = match rest[end] {
        b'u' => {
            let code = fields.next().and_then(|f| f.split(|&b| b == b':').next());
            let mut modifier = fields.next().map(|f| f.split(|&b| b == b':'));
            let mods = modifier.as_mut().and_then(|m| number(m.next()));
            let event = modifier.and_then(|mut m| number(m.next())).unwrap_or(1);
            number(code) == Some(key.codepoint()) && event == 1 && is_ctrl(mods)
        }
        b'~' => {
            number(fields.next()) == Some(27)
                && is_ctrl(number(fields.next()))
                && number(fields.next()) == Some(key.codepoint())
        }
        _ => false,
    };
    if detach {
        Detach::At(end + 1)
    } else {
        Detach::No
    }
}

pub fn split_input(
    carry: &mut Vec<u8>,
    in_paste: &mut bool,
    key: DetachKey,
    incoming: &[u8],
) -> (Vec<u8>, bool) {
    carry.extend_from_slice(incoming);
    let mut i = 0;
    while i < carry.len() {
        let rest = &carry[i..];
        if *in_paste {
            if rest.starts_with(PASTE_END) {
                *in_paste = false;
                i += PASTE_END.len();
            } else if rest[0] == 0x1b && PASTE_END.starts_with(rest) {
                break;
            } else {
                i += 1;
            }
            continue;
        }
        if rest.starts_with(PASTE_START) {
            *in_paste = true;
            i += PASTE_START.len();
            continue;
        }
        match detach_at(rest, key) {
            Detach::At(len) => {
                let forward = carry[..i].to_vec();
                carry.drain(..i + len);
                return (forward, true);
            }
            Detach::Incomplete => break,
            Detach::No => i += 1,
        }
    }
    let forward = carry[..i].to_vec();
    carry.drain(..i);
    (forward, false)
}

#[cfg(test)]
mod tests {
    use super::split_input;
    use crate::config::DetachKey;

    fn split_chunks(chunks: &[&[u8]]) -> (Vec<u8>, bool, Vec<u8>) {
        let mut carry = Vec::new();
        let mut in_paste = false;
        let mut forwarded = Vec::new();
        for chunk in chunks {
            let (forward, detach) =
                split_input(&mut carry, &mut in_paste, DetachKey::default(), chunk);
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
    fn ctrl_space_detaches_and_keeps_the_rest() {
        assert_eq!(
            split_chunks(&[b"ls\x00QQ"]),
            (b"ls".to_vec(), true, b"QQ".to_vec())
        );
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
        let keys = b"\x1b[32;2u\x1b[97;5u\x1b[32u\x1b[32;5:3u\x1b[27;5;97~";
        assert_eq!(split_chunks(&[keys]), (keys.to_vec(), false, vec![]));
    }

    #[test]
    fn ctrl_space_detaches_with_lock_keys_and_extra_fields() {
        for seq in [
            &b"\x1b[32;69u"[..],
            b"\x1b[32;133u",
            b"\x1b[32;197:1u",
            b"\x1b[32:32;5u",
            b"\x1b[27;69;32~",
        ] {
            let (forwarded, detach, _) = split_chunks(&[b"x", seq]);
            assert!(detach, "{seq:?}");
            assert_eq!(forwarded, b"x");
        }
    }

    #[test]
    fn nul_inside_paste_goes_to_the_pane() {
        let paste = b"\x1b[200~a\x00b\x1b[201~";
        assert_eq!(split_chunks(&[paste]), (paste.to_vec(), false, vec![]));
        let (forwarded, detach, rest) = split_chunks(&[b"\x1b[200~a\x00", b"b\x1b[20", b"1~\x00q"]);
        assert_eq!(
            (forwarded, detach, rest),
            (b"\x1b[200~a\x00b\x1b[201~".to_vec(), true, b"q".to_vec())
        );
    }

    #[test]
    fn a_configured_key_detaches_and_ctrl_space_passes() {
        let key = DetachKey::parse("ctrl-]").unwrap();
        for seq in [&b"\x1d"[..], b"\x1b[93;5u", b"\x1b[27;5;93~"] {
            let mut carry = Vec::new();
            let mut in_paste = false;
            let (forward, detach) =
                split_input(&mut carry, &mut in_paste, key, &[b"a", seq].concat());
            assert!(detach, "{seq:?}");
            assert_eq!(forward, b"a");
        }
        let mut carry = Vec::new();
        let (forward, detach) = split_input(&mut carry, &mut false, key, b"\x00\x1b[32;5u");
        assert!(!detach);
        assert_eq!(forward, b"\x00\x1b[32;5u");
    }
}
