//! Synchronous top-level Codex resume selection. Read only the first 64 KiB
//! of a rollout. A partial final line never proves identity.
use super::{Result, codex_adapter::CodexProviderAdapter, error, files::read_text, required};
use crate::{
    jsjson,
    store::{files::optional, jobs::schema::uuid},
};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
};
use time::OffsetDateTime;

pub(super) fn find(adapter: &CodexProviderAdapter, session: &Value) -> Result<String> {
    let id = required(session, "id")?;
    let cwd = required(session, "cwd")?;
    if let Some(dir) = &adapter.conversations_directory
        && let Some(bound) = binding(dir, id)?
    {
        let header = header(&bound.path);
        if bound.cwd == cwd
            && header.is_some_and(|h| h.native == bound.native && h.cwd == cwd)
            && !other_claimant(dir, id, &bound.native)?
        {
            return Ok(bound.native);
        }
        return Err(error(
            "SESSION_RESUME_UNAVAILABLE",
            format!(
                "The exact Codex conversation binding for Cyberdeck thread {id} is unavailable"
            ),
        ));
    }

    let root = adapter.sessions_directory.clone().unwrap_or_else(|| {
        adapter
            .source
            .get("CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| adapter.home.join(".codex"))
            .join("sessions")
    });
    let unavailable = || {
        error(
            "SESSION_RESUME_UNAVAILABLE",
            format!(
                "Could not identify one exact provider-native Codex conversation for Cyberdeck thread {id}"
            ),
        )
    };
    let created = session["createdAt"]
        .as_str()
        .and_then(jsjson::date_parse_ms)
        .ok_or_else(unavailable)?;
    let mut candidate = None;
    let mut conflicted = HashSet::new();
    for offset in [-86400000, 0, 86400000] {
        let Ok(day) =
            OffsetDateTime::from_unix_timestamp_nanos(i128::from(created + offset) * 1000000)
        else {
            continue;
        };
        let directory = root.join(format!(
            "{}/{:02}/{:02}",
            day.year(),
            u8::from(day.month()),
            day.day()
        ));
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if !entry.file_name().as_encoded_bytes().ends_with(b".jsonl")
                || !entry.file_type().is_ok_and(|t| t.is_file())
            {
                continue;
            }
            let Some(h) = header(&entry.path()).filter(|h| h.cwd == cwd) else {
                continue;
            };
            if h.claims.iter().any(|owner| owner != id) {
                conflicted.insert(h.native);
            } else if h.claims.contains(id) && candidate.replace(h.native).is_some() {
                return Err(unavailable());
            }
        }
    }
    candidate
        .filter(|native| !conflicted.contains(native))
        .ok_or_else(unavailable)
}

struct Binding {
    native: String,
    cwd: String,
    path: PathBuf,
}
fn binding(directory: &Path, id: &str) -> Result<Option<Binding>> {
    if !uuid(id) {
        return Err(error("SESSION_RESUME_UNAVAILABLE", "Invalid UUID"));
    }
    let Some(text) = optional(read_text(&directory.join(format!("{id}.json"))))? else {
        return Ok(None);
    };
    let Ok(data) = jsjson::document(&text) else {
        return Ok(None);
    };
    let valid = data["sessionId"] == id
        && data.as_object().is_some_and(|obj| {
            obj.keys().all(|k| {
                matches!(
                    k.as_str(),
                    "sessionId" | "nativeSessionId" | "cwd" | "transcriptPath" | "launchIdentity"
                )
            })
        })
        && ["nativeSessionId", "cwd", "transcriptPath"]
            .iter()
            .all(|k| data[*k].as_str().is_some_and(|s| !s.is_empty()))
        && data.get("launchIdentity").is_none_or(|v| {
            v.as_object().is_some_and(|obj| {
                obj.keys().all(|k| matches!(k.as_str(), "id" | "textHash"))
                    && v["id"].as_str().is_some_and(|s| !s.is_empty())
                    && v.get("textHash").is_none_or(|h| {
                        h.as_str().is_some_and(|s| {
                            s.len() == 64
                                && s.bytes()
                                    .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
                        })
                    })
            })
        });
    if !valid {
        return Ok(None);
    }
    Ok(Some(Binding {
        native: required(&data, "nativeSessionId")?.into(),
        cwd: required(&data, "cwd")?.into(),
        path: required(&data, "transcriptPath")?.into(),
    }))
}
fn other_claimant(dir: &Path, id: &str, native: &str) -> Result<bool> {
    let Some(entries) = optional(fs::read_dir(dir))? else {
        return Ok(false);
    };
    for entry in entries {
        let name = entry?.file_name();
        if let Some(other) = name.to_str().and_then(|n| n.strip_suffix(".json"))
            && other != id
            && uuid(other)
            && binding(dir, other)?.is_some_and(|b| b.native == native)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

struct Header {
    native: String,
    cwd: String,
    claims: HashSet<String>,
}
fn header(path: &Path) -> Option<Header> {
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.rsplit_once('\n')?.0.split('\n');
    let frame = jsjson::document(lines.next()?).ok()?;
    let p = &frame["payload"];
    if frame["type"] != "session_meta"
        || p["originator"] != "codex-tui"
        || p["source"].get("subagent").is_some()
        || !p["timestamp"].is_string()
    {
        return None;
    }
    let mut claims = HashSet::new();
    for line in lines {
        session_claims(line, &mut claims);
    }
    Some(Header {
        native: p["id"].as_str()?.into(),
        cwd: p["cwd"].as_str()?.into(),
        claims,
    })
}

// P2-MERGE(rt-prov-b): share native-session-identity's developer-only parser.
fn session_claims(line: &str, claims: &mut HashSet<String>) {
    let Ok(frame) = jsjson::document(line) else {
        return;
    };
    let p = &frame["payload"];
    let mut scan = |text: &str| {
        const PREFIX: &str = "[cyberdeck-native-session:";
        for line in text.split(['\n', '\r', '\u{2028}', '\u{2029}']) {
            if let Some((prefix, tail)) = line.split_at_checked(PREFIX.len())
                && prefix.eq_ignore_ascii_case(PREFIX)
                && let Some(id) = tail.strip_suffix(']')
                && id.len() == 36
                && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
            {
                claims.insert(id.into());
            }
        }
    };
    if frame["type"] == "turn_context" {
        if let Some(text) = p["developer_instructions"].as_str() {
            scan(text);
        }
    } else if frame["type"] == "response_item" && p["type"] == "message" && p["role"] == "developer"
    {
        for block in p["content"].as_array().into_iter().flatten() {
            if block["type"] == "input_text"
                && let Some(text) = block["text"].as_str()
            {
                scan(text);
            }
        }
    }
}
