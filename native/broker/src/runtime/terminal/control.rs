//! The CSI grammar is parameter bytes, intermediate bytes, then one final byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Escape<'a> {
    Osc(&'a str),
    Csi(&'a str, &'a str, u8),
    Other(u8),
    Invalid,
}
pub(super) fn osc_end(s: &str) -> Option<usize> {
    let mut at = 0;
    while let Some(i) = memchr::memchr2(7, 27, &s.as_bytes()[at..]) {
        at += i + 1;
        if s.as_bytes()[at - 1] == 7 {
            return Some(at);
        }
        if s.as_bytes().get(at) == Some(&b'\\') {
            return Some(at + 1);
        }
    }
    None
}
pub(super) fn escape(s: &str) -> (Escape<'_>, usize) {
    let b = s.as_bytes();
    if let Some(&next) = b.get(1) {
        match next {
            b']' => {
                if let Some(end) = osc_end(s) {
                    let len = if b[end - 1] == 7 { 1 } else { 2 };
                    return (Escape::Osc(&s[2..end - len]), end);
                }
            }
            b'[' => {
                let mut p = 2;
                while matches!(b.get(p), Some(b'0'..=b'?')) {
                    p += 1;
                }
                let mut f = p;
                while matches!(b.get(f), Some(b' '..=b'/')) {
                    f += 1;
                }
                if let Some(&command @ b'@'..=b'~') = b.get(f) {
                    return (Escape::Csi(&s[2..p], &s[p..f], command), f + 1);
                }
            }
            b'(' | b')' if matches!(b.get(2), Some(b'0'..=b'9' | b'A'..=b'Z')) => {
                return (Escape::Other(next), 3);
            }
            // DECSC and DECRC: save and restore the cursor.
            b'7' | b'8' => return (Escape::Other(next), 2),
            b'@'..=b'_' => return (Escape::Other(next), 2),
            _ => {}
        }
    }
    (Escape::Invalid, 1)
}
pub(super) fn cut(s: &str) -> (usize, bool) {
    if let Some(i) = s.rfind("\x1b]")
        && osc_end(&s[i..]).is_none()
    {
        return (i, true);
    }
    if let Some(i) = s.rfind('\x1b')
        && escape(&s[i..]).0 == Escape::Invalid
        && !matches!(s.as_bytes().get(i + 1), Some(b'7' | b'8' | b'c'))
    {
        return (i, false);
    }
    (s.len() - usize::from(s.ends_with('\r')), false)
}

pub(super) fn strip(s: &str, horizontal: bool) -> String {
    let mut plain = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = memchr::memchr2(27, 15, rest.as_bytes()) {
        plain.push_str(&rest[..i]);
        rest = &rest[i..];
        if rest.starts_with('\x0f') {
            rest = &rest[1..];
            continue;
        }
        let (token, mut len) = escape(rest);
        match token {
            Escape::Csi(params, "", b'C' | b'G')
                if horizontal && params.bytes().all(|c| c.is_ascii_digit()) =>
            {
                plain.push(' ')
            }
            Escape::Invalid if matches!(rest.as_bytes().get(1), Some(b'[' | b']')) => len = 2,
            Escape::Invalid => plain.push('\x1b'),
            _ => {}
        }
        rest = &rest[len..];
    }
    plain.push_str(rest);
    plain
}
pub fn strip_terminal_control(s: &str) -> String {
    strip(s, false)
}
pub fn plain_terminal_text(s: &str) -> String {
    let mut s = strip(s, true);
    if s.contains('\r') {
        s = s.replace("\r\n", "\n").replace('\r', "\n");
    }
    s.retain(|c| matches!(c, '\t' | '\n') || c >= ' ' && c != '\x7f');
    s
}
