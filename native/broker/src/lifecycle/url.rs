//! z.url() accepts absolute URLs, including opaque schemes. It trims the
//! original string and strips tabs/newlines, without returning a normalized URL.
use std::net::Ipv6Addr;

pub(super) fn parse(input: &str) -> Option<String> {
    let output = input
        .trim_matches(|c: char| (c.is_whitespace() && c != '\u{85}') || c == '\u{feff}')
        .replace(['\t', '\r', '\n'], "");
    let url = output.trim_matches(|c| c <= ' ');
    let (scheme, rest) = url.split_once(':')?;
    if !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        || !scheme
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let scheme = scheme.to_ascii_lowercase();
    let special = matches!(scheme.as_str(), "http" | "https" | "ftp" | "ws" | "wss");
    let file = scheme == "file";
    let rest = if special {
        rest.trim_start_matches(['/', '\\'])
    } else if file
        && rest
            .as_bytes()
            .get(..2)
            .is_some_and(|p| p.iter().all(|b| matches!(b, b'/' | b'\\')))
    {
        &rest[2..]
    } else if let Some(after) = rest.strip_prefix("//") {
        after
    } else {
        return Some(output);
    };
    let authority = rest
        .split(|c| matches!(c, '/' | '?' | '#') || ((special || file) && c == '\\'))
        .next()?;
    if file && (authority.contains('@') || authority.ends_with(':') && !drive_letter(authority)) {
        return None;
    }
    if (!special && authority.is_empty()) || (file && drive_letter(authority)) {
        return Some(output);
    }
    let host_port = authority.rsplit('@').next()?;
    let (host, suffix) = if let Some(v6) = host_port.strip_prefix('[') {
        let (address, suffix) = v6.split_once(']')?;
        address.parse::<Ipv6Addr>().ok()?;
        (None, suffix)
    } else {
        let end = host_port.find(':').unwrap_or(host_port.len());
        (Some(&host_port[..end]), &host_port[end..])
    };
    if !suffix.is_empty() {
        let port = suffix.strip_prefix(':')?;
        if file
            || (!port.is_empty()
                && (!port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().is_err()))
        {
            return None;
        }
    }
    if let Some(host) = host {
        if host.is_empty() || host.contains(forbidden) {
            return None;
        }
        if special || file {
            domain(host)?;
        }
    }
    Some(output)
}

fn drive_letter(value: &str) -> bool {
    value.len() == 2 && value.as_bytes()[0].is_ascii_alphabetic() && value.ends_with([':', '|'])
}

fn forbidden(c: char) -> bool {
    matches!(
        c,
        '\0' | '\t'
            | '\n'
            | '\r'
            | ' '
            | '#'
            | '/'
            | ':'
            | '<'
            | '>'
            | '?'
            | '@'
            | '['
            | '\\'
            | ']'
            | '^'
            | '|'
    )
}

fn domain(host: &str) -> Option<()> {
    let mut decoded = Vec::with_capacity(host.len());
    let mut bytes = host.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            let hi = (bytes.next()? as char).to_digit(16)?;
            let lo = (bytes.next()? as char).to_digit(16)?;
            decoded.push((hi * 16 + lo) as u8);
        } else {
            decoded.push(b);
        }
    }
    let mut name = String::new();
    for c in String::from_utf8(decoded).ok()?.chars() {
        let c = match c {
            '。' | '｡' => '.',
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0)?,
            '\u{ad}' | '\u{200b}' | '\u{2060}' | '\u{feff}' | '\u{fe00}'..='\u{fe0f}' => continue,
            other => other,
        };
        if !allowed(c) {
            return None;
        }
        name.push(c);
    }
    if name.is_empty() {
        return None;
    }
    for label in name.split('.') {
        if label
            .get(..4)
            .is_some_and(|p| p.eq_ignore_ascii_case("xn--"))
        {
            validate_punycode(&label[4..])?;
        } else if label.starts_with(combining_mark) {
            return None;
        }
    }

    // WHATWG hosts ending in a number use IPv4 parsing, including abbreviated,
    // octal and hexadecimal forms. The final part fills the remaining bytes.
    let name = name.strip_suffix('.').unwrap_or(&name);
    let last = name.rsplit('.').next()?;
    let hex = last
        .strip_prefix("0x")
        .or_else(|| last.strip_prefix("0X"))
        .is_some_and(|digits| digits.bytes().all(|b| b.is_ascii_hexdigit()));
    if last.is_empty() || (!last.bytes().all(|b| b.is_ascii_digit()) && !hex) {
        return Some(());
    }
    let mut parts = name.split('.').peekable();
    let mut remaining = 4;
    while let Some(part) = parts.next() {
        let n = ipv4_number(part)?;
        if remaining == 0 || (parts.peek().is_some() && n > 255) || n >= (1_u64 << (8 * remaining))
        {
            return None;
        }
        remaining -= 1;
    }
    Some(())
}

fn ipv4_number(part: &str) -> Option<u64> {
    let (digits, radix) = if part.starts_with("0x") || part.starts_with("0X") {
        (&part[2..], 16)
    } else if part.len() > 1 && part.starts_with('0') {
        (&part[1..], 8)
    } else {
        if part.is_empty() {
            return None;
        }
        (part, 10)
    };
    if digits.starts_with('+') {
        None
    } else if digits.is_empty() {
        Some(0)
    } else {
        u64::from_str_radix(digits, radix).ok()
    }
}

fn allowed(c: char) -> bool {
    !(forbidden(c)
        || c.is_control()
        || c.is_whitespace()
        || matches!(c, '%' | '\u{fffd}' | '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' | '\u{2488}'..='\u{249b}' | '\u{2024}'..='\u{2026}'
            | '\u{e000}'..='\u{f8ff}' | '\u{f0000}'..='\u{10ffff}'))
}

fn combining_mark(c: char) -> bool {
    matches!(c, '\u{300}'..='\u{36f}' | '\u{1ab0}'..='\u{1aff}' | '\u{1dc0}'..='\u{1dff}'
        | '\u{20d0}'..='\u{20ff}' | '\u{fe20}'..='\u{fe2f}')
}

// RFC 3492 section 6.2. Validate the code points as we go. The actual
// hostname is not needed, so no quadratic insertion into the decoded label.
fn validate_punycode(label: &str) -> Option<()> {
    let (basic, digits) = label.rsplit_once('-').unwrap_or(("", label));
    if !basic.is_ascii() || digits.is_empty() {
        return None;
    }
    let mut digits = digits.bytes().peekable();
    let mut count = basic.len() as u64;
    let (mut n, mut i, mut bias) = (128_u64, 0_u64, 72_u64);
    while digits.peek().is_some() {
        let previous = i;
        let (mut k, mut weight) = (36_u64, 1_u64);
        loop {
            let digit = match digits.next()?.to_ascii_lowercase() {
                b @ b'a'..=b'z' => u64::from(b - b'a'),
                b @ b'0'..=b'9' => u64::from(b - b'0') + 26,
                _ => return None,
            };
            i = i.checked_add(digit.checked_mul(weight)?)?;
            let threshold = k.saturating_sub(bias).clamp(1, 26);
            if digit < threshold {
                break;
            }
            weight = weight.checked_mul(36 - threshold)?;
            k += 36;
        }
        count += 1;
        let mut delta = (i - previous) / if previous == 0 { 700 } else { 2 };
        delta += delta / count;
        bias = 0;
        while delta > 455 {
            delta /= 35;
            bias += 36;
        }
        bias += 36 * delta / (delta + 38);
        n = n.checked_add(i / count)?;
        i %= count;
        let c = char::from_u32(n.try_into().ok()?)?;
        if !allowed(c) || (i == 0 && combining_mark(c)) || matches!(c, '\u{ff01}'..='\u{ff5e}') {
            return None;
        }
        i += 1;
    }
    Some(())
}
