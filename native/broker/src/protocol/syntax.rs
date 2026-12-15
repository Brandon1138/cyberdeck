//! Translate serde_json's byte offsets and syntax categories into the JSON.parse
//! diagnostics sent by Node 24. JS positions and context lengths count UTF-16 units.
use super::RpcError;
use serde_json::Error;

pub(super) fn message(line: &str, error: &Error) -> RpcError {
    let description = error.to_string();
    let kind = description.split(" at line ").next().unwrap_or_default();
    // RawValue's scanner leaves a control byte unconsumed and reports the
    // last consumed byte for a number truncated at EOF.
    let offset = if error.is_eof()
        || (kind == "invalid number"
            && error.column() == line.len()
            && line.ends_with(['.', '-', '+', 'e', 'E']))
    {
        line.len()
    } else if kind.starts_with("control character")
        && line
            .as_bytes()
            .get(error.column())
            .is_some_and(|c| *c < 0x20)
    {
        error.column()
    } else {
        line.floor_char_boundary(error.column().saturating_sub(1).min(line.len()))
    };
    if matches!(kind, "invalid escape" | "EOF while parsing a string")
        && let Some(start) = line[..offset].rfind("\\u")
        && offset - start <= 6
    {
        let digits = line[start + 2..]
            .bytes()
            .take_while(u8::is_ascii_hexdigit)
            .count();
        if digits < 4 {
            return RpcError::invalid_frame(located(
                "Bad Unicode escape in JSON",
                &line[..start + 2 + digits],
            ));
        }
    }
    let before = &line[..offset];
    let last = before.trim_end().chars().next_back();
    let next = line[offset..].chars().next();
    let diagnostic = match kind {
        "key must be a string" | "EOF while parsing an object" | "trailing comma"
            if last == Some('{') =>
        {
            "Expected property name or '}' in JSON"
        }
        "key must be a string" | "EOF while parsing an object" | "trailing comma"
            if last == Some(',') && next != Some(']') =>
        {
            "Expected double-quoted property name in JSON"
        }
        "EOF while parsing a value" if last == Some(',') && expects_key(before) => {
            "Expected double-quoted property name in JSON"
        }
        "EOF while parsing an object" if last == Some('"') && expects_key(before) => {
            "Expected ':' after property name in JSON"
        }
        "expected `:`" => "Expected ':' after property name in JSON",
        "expected `,` or `}`" | "EOF while parsing an object" => {
            "Expected ',' or '}' after property value in JSON"
        }
        "expected `,` or `]`" | "EOF while parsing a list" if !matches!(last, Some('[' | ',')) => {
            "Expected ',' or ']' after array element in JSON"
        }
        "EOF while parsing a string" if !before.ends_with('\\') => "Unterminated string in JSON",
        "trailing characters" => "Unexpected non-whitespace character after JSON",
        "invalid escape" => "Bad escaped character in JSON",
        "invalid unicode code point" | "unexpected end of hex escape" => {
            "Bad Unicode escape in JSON"
        }
        "invalid number" | "EOF while parsing a value" if before.ends_with('.') => {
            "Unterminated fractional number in JSON"
        }
        "invalid number" | "EOF while parsing a value"
            if before.ends_with(['e', 'E', '+'])
                || before.ends_with("e-")
                || before.ends_with("E-") =>
        {
            "Exponent part is missing a number in JSON"
        }
        "invalid number" | "EOF while parsing a value" if before.ends_with('-') => {
            "No number after minus sign in JSON"
        }
        kind if kind.starts_with("control character") => {
            "Bad control character in string literal in JSON"
        }
        _ => match next {
            None => return RpcError::invalid_frame("Unexpected end of JSON input"),
            Some('-' | '0'..='9') => "Unexpected number in JSON",
            Some('"') => "Unexpected string in JSON",
            Some(_) => return unexpected(line, before),
        },
    };
    RpcError::invalid_frame(located(diagnostic, before))
}

// serde reports the same premature EOF for an object and an array ending
// in a comma, and for a complete key and a complete string value.
fn expects_key(prefix: &str) -> bool {
    let mut containers = Vec::new();
    let mut bytes = prefix.bytes();
    while let Some(byte) = bytes.next() {
        match byte {
            b'"' => {
                while let Some(c) = bytes.next() {
                    match c {
                        b'\\' => {
                            bytes.next();
                        }
                        b'"' => break,
                        _ => {}
                    }
                }
            }
            b'{' | b'[' => containers.push(byte),
            b'}' | b']' => {
                containers.pop();
            }
            b':' => {
                if let Some(top) = containers.last_mut() {
                    *top = b':';
                }
            }
            b',' if containers.last() == Some(&b':') => {
                containers.pop();
                containers.push(b'{');
            }
            _ => {}
        }
    }
    containers.last() == Some(&b'{')
}

fn located(diagnostic: &str, before: &str) -> String {
    let position = before.encode_utf16().count();
    let row = 1 + before.matches('\r').count();
    let column = 1 + before
        .rsplit('\r')
        .next()
        .unwrap_or_default()
        .encode_utf16()
        .count();
    format!("{diagnostic} at position {position} (line {row} column {column})")
}

fn unexpected(line: &str, before: &str) -> RpcError {
    if matches!(line, "undefined" | "NaN" | "Infinity" | "[object Object]") {
        return RpcError::invalid_frame(format!("\"{line}\" is not valid JSON"));
    }
    let position = before.encode_utf16().count();
    let len = line.encode_utf16().count();
    let (start, end) = if len <= 20 {
        (0, len)
    } else {
        (position.saturating_sub(10), (position + 10).min(len))
    };
    let mut units: Vec<_> = "Unexpected token '".encode_utf16().collect();
    units.extend(line[before.len()..].encode_utf16().take(1));
    units.extend("', ".encode_utf16());
    if len > 20 && position >= 10 {
        units.extend("...".encode_utf16());
    }
    units.push(b'"' as u16);
    units.extend(line.encode_utf16().skip(start).take(end - start));
    units.push(b'"' as u16);
    if end < len {
        units.extend("...".encode_utf16());
    }
    units.extend(" is not valid JSON".encode_utf16());
    if let Ok(message) = String::from_utf16(&units) {
        return RpcError::invalid_frame(message);
    }

    // JSON.stringify escapes only *unpaired* code units. Quote each intact
    // scalar with serde so user input can never inject raw JSON.
    let mut quoted = String::from("\"");
    for scalar in char::decode_utf16(units.iter().copied()) {
        match scalar {
            Ok(c) => {
                let escaped = json_char(c);
                quoted.push_str(&escaped[1..escaped.len() - 1]);
            }
            Err(error) => quoted.push_str(&format!("\\u{:04x}", error.unpaired_surrogate())),
        }
    }
    quoted.push('"');
    let mut error = RpcError::invalid_frame(String::from_utf16_lossy(&units));
    error.wire_message = Some(quoted);
    error
}

fn json_char(c: char) -> String {
    serde_json::Value::String(c.to_string()).to_string()
}
