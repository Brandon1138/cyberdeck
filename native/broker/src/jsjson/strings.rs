//! Rust strings cannot contain a lone surrogate. Store each as MARK and
//! four lowercase digits. A real MARK always occupies two MARKs.
use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::{self, Write};

const MARK: char = '\u{fdd0}';

fn escape_at(bytes: &[u8]) -> Option<u16> {
    let digits = bytes.strip_prefix(br"\u")?.get(..4)?;
    if !digits.iter().all(u8::is_ascii_hexdigit) {
        return None;
    }
    u16::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok()
}

// Preserve real pairs for serde. Skip both bytes of \\ so a quoted escape
// never becomes a surrogate. Copy only if the input needs a substitution.
pub(super) fn protect(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    let mut out = String::new();
    let (mut copied, mut i) = (0, 0);
    while let Some(next) = memchr::memchr2(b'\\', 0xef, &bytes[i..]) {
        i += next;
        let (unit, width) = if bytes[i] == b'\\' {
            let Some(unit) = escape_at(&bytes[i..]) else {
                i = (i + 2).min(bytes.len());
                continue;
            };
            if (0xd800..=0xdbff).contains(&unit)
                && matches!(escape_at(&bytes[i + 6..]), Some(0xdc00..=0xdfff))
            {
                i += 12;
                continue;
            }
            if unit != MARK as u16 && !(0xd800..=0xdfff).contains(&unit) {
                i += 6;
                continue;
            }
            (unit, 6)
        } else if input[i..].starts_with(MARK) {
            (MARK as u16, MARK.len_utf8())
        } else {
            i += 1;
            continue;
        };
        out.push_str(&input[copied..i]);
        push_unit(&mut out, unit);
        i += width;
        copied = i;
    }
    if copied == 0 {
        return Cow::Borrowed(input);
    }
    out.push_str(&input[copied..]);
    Cow::Owned(out)
}

fn push_unit(out: &mut String, unit: u16) {
    out.push(MARK);
    if unit == MARK as u16 {
        out.push(MARK);
    } else {
        let _ = write!(out, "{unit:04x}");
    }
}

/// Convert raw, possibly incomplete JavaScript code units to the internal form.
pub fn from_utf16(units: impl IntoIterator<Item = u16>) -> String {
    let mut out = String::new();
    for scalar in char::decode_utf16(units) {
        match scalar {
            Ok(MARK) => push_unit(&mut out, MARK as u16),
            Ok(c) => out.push(c),
            Err(error) => push_unit(&mut out, error.unpaired_surrogate()),
        }
    }
    out
}

pub fn utf16_units(s: &str) -> impl Iterator<Item = u16> + '_ {
    let mut units = s.encode_utf16();
    std::iter::from_fn(move || {
        let next = units.next()?;
        if next != MARK as u16 {
            return Some(next);
        }
        let mut look = units.clone();
        if look.next() == Some(MARK as u16) {
            units = look;
        } else {
            let mut probe = units.clone();
            let digits = probe.by_ref().take(4).try_fold(0u16, |n, digit| {
                Some((n << 4) | char::from_u32(digit.into())?.to_digit(16)? as u16)
            });
            if let Some(unit @ 0xd800..=0xdfff) = digits {
                units = probe;
                return Some(unit);
            }
        }
        Some(next)
    })
}

/// Buffer.from(text, "utf8") and Hash.update(text) replace each unpaired
/// code unit. JSON.stringify instead preserves it as a Unicode escape.
pub fn node_utf8(s: &str) -> Cow<'_, str> {
    if !s.contains(MARK) {
        return Cow::Borrowed(s);
    }
    Cow::Owned(
        char::decode_utf16(utf16_units(s))
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect(),
    )
}

pub fn utf16_len(s: &str) -> usize {
    if s.is_ascii() {
        s.len()
    } else {
        utf16_units(s).count()
    }
}

/// JavaScript String.slice(start, end), including negative and split-pair indices.
pub fn utf16_slice(s: &str, start: isize, end: Option<isize>) -> String {
    let len = utf16_len(s);
    let at = |i: isize| {
        if i < 0 {
            len.saturating_add_signed(i)
        } else {
            len.min(i as usize)
        }
    };
    let first = at(start);
    let count = end.map_or(len, at).saturating_sub(first);
    from_utf16(utf16_units(s).skip(first).take(count))
}

// serde has already split off JSON metacharacters and control characters.
pub(super) fn fragment<W: ?Sized + Write>(writer: &mut W, s: &str) -> io::Result<()> {
    if !s.contains(MARK) {
        return writer.write_all(s.as_bytes());
    }
    let mut buffer = [0; 4];
    for scalar in char::decode_utf16(utf16_units(s)) {
        match scalar {
            Ok(c) => writer.write_all(c.encode_utf8(&mut buffer).as_bytes())?,
            Err(e) => write!(writer, "\\u{:04x}", e.unpaired_surrogate())?,
        }
    }
    Ok(())
}
