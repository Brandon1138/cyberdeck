//! ISO forms used by Date.parse in provider observations and recovery. This
//! deliberately is not the validator for z.iso.datetime() on durable records.
use time::{Date, Month, PrimitiveDateTime};

fn two(s: &str) -> Option<u8> {
    (s.len() == 2 && s.bytes().all(|c| c.is_ascii_digit())).then(|| s.parse().ok())?
}

pub fn date_parse_ms(input: &str) -> Option<i64> {
    if !input.is_ascii() {
        return None;
    }
    let (date, time) = input.split_at_checked(10)?;
    let (year, rest) = date.split_once('-')?;
    if year.len() != 4 || !year.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (month, day) = rest.split_once('-')?;
    let day = two(day)?;
    if !(1..=31).contains(&day) {
        return None;
    }
    // V8 normalizes e.g. February 30, but rejects a day outside 01..31.
    let date = Date::from_calendar_date(year.parse().ok()?, Month::try_from(two(month)?).ok()?, 1)
        .ok()?
        .checked_add(time::Duration::days(i64::from(day - 1)))?;
    if matches!(time, "" | "Z" | "z") {
        return Some(date.midnight().assume_utc().unix_timestamp() * 1000);
    }
    let rest = time.strip_prefix(['T', 't', ' '])?;
    let (clock, offset) = if let Some(clock) = rest.strip_suffix(['Z', 'z']) {
        (clock, Some(0))
    } else if let Some(at) = rest.find(['+', '-']) {
        let (clock, zone) = rest.split_at(at);
        let (hours, minutes) = zone[1..].split_at_checked(2)?;
        let h = two(hours)?;
        let m = two(minutes.strip_prefix(':').unwrap_or(minutes))?;
        if h > 23 || m > 59 {
            return None;
        }
        let seconds = (i64::from(h) * 60 + i64::from(m)) * 60;
        (
            clock,
            Some(if zone.starts_with('-') {
                -seconds
            } else {
                seconds
            }),
        )
    } else {
        (rest, None)
    };
    let mut parts = clock.split(':');
    let hour = two(parts.next()?)?;
    let minute = two(parts.next()?)?;
    let seconds = parts.next().unwrap_or("00");
    if parts.next().is_some() {
        return None;
    }
    let (second, ms) = if let Some((s, fraction)) = seconds.split_once('.') {
        if fraction.is_empty() || !fraction.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let ms = fraction
            .bytes()
            .chain(std::iter::repeat(b'0'))
            .take(3)
            .fold(0u16, |n, b| n * 10 + u16::from(b - b'0'));
        (two(s)?, ms)
    } else {
        (two(seconds)?, 0)
    };
    let local = if hour == 24 && minute == 0 && second == 0 && ms == 0 {
        date.next_day()?.midnight()
    } else {
        date.with_hms_milli(hour, minute, second, ms).ok()?
    };
    let epoch = match offset {
        Some(seconds) => local.assume_utc().unix_timestamp() - seconds,
        None => local_seconds(local),
    };
    Some(epoch * 1000 + i64::from(ms))
}

// ISO date-times without an explicit zone are local, unlike date-only values.
fn local_seconds(date: PrimitiveDateTime) -> i64 {
    // SAFETY: tm is a plain C struct. All input fields are initialized below,
    // tm_isdst = -1 asks libc to resolve DST, and mktime only borrows our tm.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        tm.tm_year = date.year() - 1900;
        tm.tm_mon = i32::from(date.month() as u8) - 1;
        tm.tm_mday = i32::from(date.day());
        tm.tm_hour = i32::from(date.hour());
        tm.tm_min = i32::from(date.minute());
        tm.tm_sec = i32::from(date.second());
        tm.tm_isdst = -1;
        libc::mktime(&mut tm)
    }
}
