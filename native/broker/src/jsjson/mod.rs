//! Shared JS JSON boundary. Strings obtained from parse/document are in our
//! reversible UTF-16 representation. Keep them encoded until stringify or
//! frame emission. Use document for borrowed, arbitrarily deep untrusted data.
mod date;
mod emit;
mod parse;
mod strings;
mod syntax;
pub(crate) use syntax::syntax_message;

pub use date::date_parse_ms;
pub use emit::stringify;
pub(crate) use emit::{Js, serialize, to_vec};
pub use parse::{Document, clone_value, discard, document, parse, parse_slice};
pub(crate) use parse::{Key, document_reader, for_wire, raw, string};
pub use strings::{from_utf16, node_utf8, utf16_len, utf16_slice, utf16_units};

use icu_collator::{Collator, CollatorBorrowed};
use serde_json::Value;
use std::cmp::Ordering;
use std::sync::LazyLock;

pub const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

pub fn js_number_to_index(value: &Value) -> Option<u64> {
    let n = value.as_f64()?;
    (n.fract() == 0.0 && (0.0..=MAX_SAFE_INTEGER as f64).contains(&n)).then_some(n as u64)
}

pub(crate) fn number(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() <= MAX_SAFE_INTEGER as f64 {
        Value::from(n as i64)
    } else {
        Value::from(n)
    }
}

/// Depth-first Object.values order without recursion on arbitrary JSON.
pub(crate) fn walk(value: &Value) -> impl Iterator<Item = &Value> {
    let mut pending = vec![value];
    std::iter::from_fn(move || {
        let node = pending.pop()?;
        match node {
            Value::Array(a) => pending.extend(a.iter().rev()),
            Value::Object(o) => pending.extend(o.values().rev()),
            _ => {}
        }
        Some(node)
    })
}

pub fn locale_compare(a: &str, b: &str) -> Ordering {
    static ROOT: LazyLock<CollatorBorrowed<'static>> = LazyLock::new(|| {
        Collator::try_new(Default::default(), Default::default()).expect("compiled ICU root data")
    });
    if a.contains('\u{fdd0}') || b.contains('\u{fdd0}') {
        ROOT.compare_utf16(
            &utf16_units(a).collect::<Vec<_>>(),
            &utf16_units(b).collect::<Vec<_>>(),
        )
    } else {
        ROOT.compare(a, b)
    }
}

pub(crate) const UUID_PATTERN: &str = "/^([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[1-8][0-9a-fA-F]{3}-[89abAB][0-9a-fA-F]{3}-[0-9a-fA-F]{12}|00000000-0000-0000-0000-000000000000|ffffffff-ffff-ffff-ffff-ffffffffffff)$/";
// ZodError.message formats a bounded array of issues with two-space indentation.
pub(crate) fn pretty(issues: &[Value]) -> serde_json::Result<String> {
    serde_json::to_string_pretty(issues)
}
