use super::*;
use nix::{
    fcntl::{OFlag, openat},
    sys::stat::Mode,
};
use std::fs::File;
use std::os::unix::fs::FileExt;

impl Agents {
    pub(crate) fn thread(&self, p: &Value) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        let id = text(&p["sessionId"]);
        self.readable(actor, id)?;
        let after = num(&p["afterCursor"]);
        let limit = num(&p["limit"]) as usize;
        let key = (actor.to_owned(), id.to_owned(), String::new());
        let mut cursors = self.cursors.lock();
        if let Some(previous) = cursors.get(&key)
            && after < *previous
        {
            return Err(RpcError::new(
                "STALE_THREAD_CURSOR",
                format!(
                    "Thread {id} was already read through cursor {previous}; continue from that cursor instead of rereading history"
                ),
            ));
        }
        let mut store = self.shared.transcript.lock();
        let result = if let Some(max) = p["maxBytes"].as_u64() {
            budgeted(
                &mut store,
                id,
                after,
                limit,
                max as usize,
                p.get("continuation"),
            )?
        } else {
            store.read(id, after, limit).map_err(store_error)?
        };
        // Even a final fragment can be lost. Only the next afterCursor
        // acknowledges it. Non-fragment pages advance immediately.
        cursors.insert(
            key,
            if result.get("fragment").is_some() {
                after
            } else {
                num(&result["nextCursor"])
            },
        );
        Ok(result)
    }

    pub(crate) fn scout(&self, p: &Value) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        let id = text(&p["sessionId"]);
        let row = self.readable(actor, id)?;
        let artifact = text(&p["artifact"]);
        let after = num(&p["afterByte"]);
        let key = (actor.to_owned(), id.to_owned(), artifact.to_owned());
        let mut cursors = self.cursors.lock();
        if let Some(previous) = cursors.get(&key)
            && after < *previous
        {
            return Err(RpcError::new(
                "STALE_SCOUT_ARTIFACT_CURSOR",
                format!(
                    "Scout {id} {artifact} artifact was already read through byte {previous}; continue from that byte cursor"
                ),
            ));
        }
        let scout = &row["scout"];
        if row["profile"] != "scout" || scout.is_null() {
            return Err(RpcError::new(
                "INVALID_WORKER_PROFILE",
                format!("Session {id} is not a Scout"),
            ));
        }
        let filename = scout_file(scout, id, artifact)?;
        let file = match filename {
            Some(name) => open_copy(self.root(), &["scouts", id, name]).map_err(internal)?,
            None => None,
        };
        let (start, total, content, next) = if let Some(file) = file {
            let total = file.metadata().map_err(internal)?.len();
            let start = after.min(total);
            let mut buf = vec![0; (total - start).min(num(&p["maxBytes"])) as usize];
            file.read_exact_at(&mut buf, start).map_err(internal)?;
            let (content, n) = decode(&buf, start + buf.len() as u64 == total)?;
            (start, total, content, start + n as u64)
        } else {
            (after, 0, String::new(), after)
        };
        cursors.insert(key, next);
        let mut out = json!({"artifact":artifact,"text":jsjson::from_utf16(content.encode_utf16()),"afterByte":start,"nextByte":next,"totalBytes":total,"complete":next>=total,
            "handle":format!("scout://{id}/{artifact}"),"stable":!row["exitCode"].is_null()});
        extend(&mut out, scout, &["terminalState"]);
        Ok(out)
    }
}

// Never follow the absolute root captured on the originating machine. Verify
// canonical names there, then walk only the private copy, descriptor-relative.
pub(super) fn scout_file<'a>(s: &'a Value, id: &str, artifact: &str) -> Result<Option<&'a str>> {
    let drop = Path::new(text(&s["dropBoxPath"]));
    let report = Path::new(text(&s["reportPath"]));
    if !drop.is_absolute() || !report.is_absolute() {
        return Err(internal("Scout drop-box paths must be absolute"));
    }
    if !report.starts_with(drop) {
        return Err(internal("Scout report must stay inside its drop box"));
    }
    if !drop.ends_with(Path::new("scouts").join(id)) {
        return Err(internal(
            "Scout drop box must stay inside broker Scout state",
        ));
    }
    if report != drop.join("card.md") && report != drop.join("report.json") {
        return Err(internal("Scout has exactly one canonical result path"));
    }
    let mut name = report.file_name().and_then(|n| n.to_str());
    for (kind, key, file) in [
        ("evidence", "evidencePath", "evidence.md"),
        ("trace", "tracePath", "trace.jsonl"),
    ] {
        if let Some(path) = s[key].as_str()
            && Path::new(path) != drop.join(file)
        {
            return Err(internal(format!(
                "Scout {kind} must stay at its canonical path"
            )));
        }
        if artifact == kind {
            name = s.get(key).map(|_| file)
        }
    }
    Ok(name)
}

pub(super) fn open_copy(root: &Path, parts: &[&str]) -> std::io::Result<Option<File>> {
    let mut dir = File::open(root)?;
    for (i, &part) in parts.iter().enumerate() {
        if matches!(part, "" | "." | "..") || part.contains('/') {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        let mut flags = OFlag::O_RDONLY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK;
        if i + 1 < parts.len() {
            flags |= OFlag::O_DIRECTORY
        }
        dir = match openat(&dir, part, flags, Mode::empty()) {
            Ok(fd) => File::from(fd),
            Err(nix::errno::Errno::ENOENT) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
    }
    if !dir.metadata()?.is_file() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    Ok(Some(dir))
}
fn decode(bytes: &[u8], end: bool) -> Result<(String, usize)> {
    for trim in 0..=3.min(bytes.len()) {
        let n = bytes.len() - trim;
        if (n > 0 || end)
            && let Ok(s) = std::str::from_utf8(&bytes[..n])
        {
            return Ok((s.strip_prefix('\u{feff}').unwrap_or(s).to_owned(), n));
        }
    }
    if end {
        return Ok((String::from_utf8_lossy(bytes).into_owned(), bytes.len()));
    }
    Err(internal(
        "Scout artifact byte cursor does not point to a UTF-8 boundary",
    ))
}

fn stale() -> RpcError {
    RpcError::new(
        "STALE_THREAD_DETAIL",
        "Thread detail changed or was rotated out; continuation cannot skip unread bytes",
    )
}
fn budgeted(
    store: &mut ThreadTranscriptStore,
    id: &str,
    after: u64,
    limit: usize,
    max: usize,
    token: Option<&Value>,
) -> MethodResult {
    let mut result = jsjson::Document(json!({"events":[], "nextCursor":after}));
    let events = result["events"].as_array_mut().expect("events array");
    let mut cursor = after;
    let mut size = 0;
    for _ in 0..limit {
        let mut page = store.read(id, cursor, 1).map_err(store_error)?;
        let Some(event) = page["events"].get_mut(0).map(Value::take) else {
            if token.is_some() {
                return Err(stale());
            }
            cursor = cursor.max(num(&page["nextCursor"]));
            break;
        };
        let event = jsjson::Document(event);
        if token.is_some_and(|t| t["eventId"] != event["id"] || t["cursor"] != event["cursor"]) {
            return Err(stale());
        }
        let bytes = store::stringify(&event).map_err(store_error)?;
        let next = num(&event["cursor"]);
        size += bytes.len() + usize::from(!events.is_empty());
        let envelope = format!(r#"{{"events":[],"nextCursor":{next}}}"#);
        if token.is_none() && size + envelope.len() <= max {
            events.push(event.into_value());
            cursor = next;
        } else if events.is_empty() {
            return fragment(&event, bytes.as_bytes(), after, max, token);
        } else {
            break;
        }
    }
    result["nextCursor"] = cursor.into();
    Ok(result.into_value())
}

fn fragment(
    event: &Value,
    bytes: &[u8],
    after: u64,
    max: usize,
    token: Option<&Value>,
) -> MethodResult {
    let hash = hex::encode(Sha256::digest(bytes));
    let offset = token.map_or(0, |t| num(&t["byteOffset"]) as usize);
    let cursor = num(&event["cursor"]);
    if token.is_some_and(|t| {
        t["digest"] != hash
            || offset >= bytes.len()
            || bytes[offset] & 0xc0 == 0x80
            || cursor <= after
    }) {
        return Err(stale());
    }
    let make = |end: usize| {
        let mut out = json!({"events":[],"nextCursor":if end==bytes.len(){cursor}else{after},
            "fragment":{"eventId":event["id"],"cursor":cursor,"byteOffset":offset,"nextByteOffset":end,
            "totalBytes":bytes.len(),"json":jsjson::from_utf16(String::from_utf8_lossy(&bytes[offset..end]).encode_utf16())}});
        if end != bytes.len() {
            out["continuation"] =
                json!({"eventId":event["id"],"cursor":cursor,"byteOffset":end,"digest":hash})
        }
        out
    };
    let mut low = offset;
    let mut high = bytes.len().min(offset + max);
    while low < high {
        let mid = (low + high).div_ceil(2);
        if store::stringify(&make(mid)).map_err(store_error)?.len() <= max {
            low = mid
        } else {
            high = mid - 1
        }
    }
    while low < bytes.len() && low > offset && bytes[low] & 0xc0 == 0x80 {
        low -= 1
    }
    if low <= offset {
        return Err(internal("Thread page metadata exceeds byte budget"));
    }
    Ok(make(low))
}
