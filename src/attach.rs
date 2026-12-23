pub const LONE_ESCAPE_POLLS: u8 = 2;
const DETACH_SEQUENCES: &[&[u8]] = &[
    b"\x00",
    b"\x1b[32;5u",
    b"\x1b[32;5:1u",
    b"\x1b[32;6u",
    b"\x1b[27;5;32~",
    b"\x1b[27;6;32~",
];

pub const ENTER: &[u8] = b"\x1b[?2026h\x1b[22;0t\x1b[?2004l\x1b[m\x1b[r\x1b[H\x1b[2J\x1b[3J";

pub const RESET: &[u8] = b"\x1b[?2026l\x1b[<99u\x1b[>4;0m\x1b[?1004l\x1b[?2004l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1005l\x1b[?1006l\x1b[?1015l\x1b[?1l\x1b>\x1b[0 q\x1b[?25h\x1b[m\x1b[r\x1b[?1049l\x1b[<99u\x1b[23;0t";

pub fn split_input(carry: &mut Vec<u8>, incoming: &[u8]) -> (Vec<u8>, bool) {
    carry.extend_from_slice(incoming);
    let mut i = 0;
    while i < carry.len() {
        let rest = &carry[i..];
        if let Some(seq) = DETACH_SEQUENCES.iter().find(|seq| rest.starts_with(seq)) {
            let forward = carry[..i].to_vec();
            carry.drain(..i + seq.len());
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
        let keys = b"\x1b[32;2u\x1b[97;5u\x1b[32u";
        assert_eq!(split_chunks(&[keys]), (keys.to_vec(), false, vec![]));
    }
}
