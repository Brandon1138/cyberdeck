//! smol-toml layout for the managed configuration. toml's default map sorts
//! keys; recover declaration order from parser spans before editing tables.
use super::{ProviderError, Result};
use crate::jsjson;
use indexmap::IndexMap;
use toml::de::{DeTable, DeValue};

pub(super) type Table = IndexMap<String, Node>;
pub(super) enum Node {
    Atom(String),
    Array(Vec<Node>),
    Table(Table),
}
impl Node {
    fn table(&self) -> Option<&Table> {
        if let Self::Table(t) = self {
            Some(t)
        } else {
            None
        }
    }
    fn table_mut(&mut self) -> Option<&mut Table> {
        if let Self::Table(t) = self {
            Some(t)
        } else {
            None
        }
    }
    fn inline(&self) -> Result<String> {
        Ok(match self {
            Self::Atom(raw) => raw.clone(),
            Self::Array(a) if a.is_empty() => "[]".into(),
            Self::Array(a) => format!(
                "[ {} ]",
                a.iter()
                    .map(Node::inline)
                    .collect::<Result<Vec<_>>>()?
                    .join(", ")
            ),
            Self::Table(t) if t.is_empty() => "{}".into(),
            Self::Table(t) => {
                let mut pairs = Vec::new();
                for (k, v) in t {
                    pairs.push(format!("{} = {}", key(k)?, v.inline()?));
                }
                format!("{{ {} }}", pairs.join(", "))
            }
        })
    }
}

fn quote(s: &str) -> Result<String> {
    Ok(jsjson::stringify(&jsjson::from_utf16(s.encode_utf16()).into())?.replace('\x7f', "\\u007f"))
}
fn key(s: &str) -> Result<String> {
    if !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        Ok(s.into())
    } else {
        quote(s)
    }
}
fn number(f: f64) -> String {
    if f.is_nan() {
        "nan".into()
    } else if f.is_infinite() {
        if f < 0.0 { "-inf" } else { "inf" }.into()
    } else if f.abs() > jsjson::MAX_SAFE_INTEGER as f64 && f.abs() < 1e21 {
        format!("{f:.1}")
    } else {
        ryu_js::Buffer::new().format(f).into()
    }
}
fn decode(value: DeValue<'_>) -> Option<Node> {
    let atom = match value {
        DeValue::String(s) => quote(&s).ok()?,
        DeValue::Boolean(b) => b.to_string(),
        DeValue::Integer(i) => {
            let n = i128::from_str_radix(i.as_str(), i.radix()).ok()?;
            if n.unsigned_abs() > u128::from(jsjson::MAX_SAFE_INTEGER) {
                return None;
            }
            n.to_string()
        }
        DeValue::Float(f) => number(f.as_str().parse().ok()?),
        DeValue::Datetime(dt) => {
            let mut s = dt.date.map(|d| d.to_string()).unwrap_or_default();
            if let Some(t) = dt.time {
                if !s.is_empty() {
                    s.push('T');
                }
                s.push_str(&format!(
                    "{:02}:{:02}:{:02}.{:03}",
                    t.hour,
                    t.minute,
                    t.second,
                    t.nanosecond / 1_000_000
                ));
            }
            if let Some(zone) = dt.offset {
                s.push_str(&zone.to_string());
            }
            s
        }
        DeValue::Array(a) => {
            return Some(Node::Array(
                a.into_iter()
                    .map(|n| decode(n.into_inner()))
                    .collect::<Option<_>>()?,
            ));
        }
        DeValue::Table(t) => return Some(Node::Table(ordered(t)?)),
    };
    Some(Node::Atom(atom))
}
fn ordered(table: DeTable<'_>) -> Option<Table> {
    let mut entries: Vec<_> = table.into_iter().collect();
    entries.sort_by_key(|(k, _)| k.span().start);
    entries
        .into_iter()
        .map(|(k, v)| Some((k.into_inner().into_owned(), decode(v.into_inner())?)))
        .collect()
}
pub(super) fn parse(text: &str) -> Option<Table> {
    ordered(DeTable::parse(text).ok()?.into_inner())
}
fn nested<'a>(table: &'a mut Table, name: &str) -> Result<&'a mut Table> {
    table
        .entry(name.into())
        .or_insert_with(|| Node::Table(Table::new()))
        .table_mut()
        .ok_or_else(|| ProviderError::new(format!("Invalid Codex {name} table")))
}
pub(super) fn configure(mut source: Table, saved: Option<Table>) -> Result<String> {
    source.insert("model_provider".into(), Node::Atom(quote("openai")?));
    nested(&mut source, "features")?.insert("hooks".into(), Node::Atom("false".into()));
    source.shift_remove("openai_base_url");
    if let Some(providers) = source.get_mut("model_providers").and_then(Node::table_mut) {
        providers.shift_remove("openai");
    }
    if let Some(plugins) = source.get_mut("plugins").and_then(Node::table_mut) {
        for (id, plugin) in plugins {
            if id.split('@').next() == Some("headroom") {
                plugin
                    .table_mut()
                    .ok_or_else(|| ProviderError::new("Invalid Codex plugin table"))?
                    .insert("enabled".into(), Node::Atom("false".into()));
            }
        }
    }
    if let Some(mut old) = saved {
        let projects = nested(&mut source, "projects")?;
        if let Some(Node::Table(saved)) = old.shift_remove("projects") {
            projects.extend(saved);
        }
        if let Some(Node::Table(mut hooks)) = old.shift_remove("hooks")
            && let Some(Node::Table(saved)) = hooks.shift_remove("state")
        {
            nested(nested(&mut source, "hooks")?, "state")?.extend(saved);
        }
    }
    let mut text = emit(&source, "", false)?;
    if !text.ends_with('\n') {
        text.push('\n');
    }
    Ok(text)
}

fn emit(table: &Table, prefix: &str, header: bool) -> Result<String> {
    let mut preamble = String::new();
    let mut sections = Vec::new();
    let mut entries: Vec<_> = table.iter().collect();
    entries.sort_by_key(|(k, _)| {
        k.parse::<u32>()
            .ok()
            .filter(|n| n.to_string() == **k)
            .unwrap_or(u32::MAX)
    });
    for (name, node) in entries {
        let k = key(name)?;
        let path = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match node {
            Node::Table(t) => sections.push(emit(t, &path, true)?),
            Node::Array(a) if !a.is_empty() && a.iter().all(|item| item.table().is_some()) => {
                for t in a.iter().filter_map(Node::table) {
                    sections.push(format!("[[{path}]]\n{}", emit(t, &path, false)?));
                }
            }
            _ => preamble.push_str(&format!("{k} = {}\n", node.inline()?)),
        }
    }
    if header {
        if !preamble.is_empty() {
            preamble.insert_str(0, &format!("[{prefix}]\n"));
        } else if sections.is_empty() {
            return Ok(format!("[{prefix}]"));
        }
    }
    if !preamble.is_empty() {
        sections.insert(0, preamble);
    }
    Ok(sections.join("\n"))
}
