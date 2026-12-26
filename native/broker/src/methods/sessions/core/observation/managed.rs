use super::{CaptureWorkerTurns, Path, Value, json};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

pub(super) fn uuid(s: &str) -> bool {
    s.len() == 36 && uuid::Uuid::try_parse(s).is_ok()
}

pub(super) fn prefix(path: &Path, length: Option<u64>, max: u64) -> Option<Vec<u8>> {
    if fs::canonicalize(path).ok()? != path {
        return None;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let before = file.metadata().ok()?;
    let size = length.unwrap_or(before.len());
    if !before.is_file()
        || before.uid() != nix::unistd::getuid().as_raw()
        || size == 0
        || size > max
        || size > before.len()
    {
        return None;
    }
    let mut bytes = Vec::with_capacity(size as usize);
    file.take(size).read_to_end(&mut bytes).ok()?;
    let after = fs::symlink_metadata(path).ok()?;
    let stamp = |m: &fs::Metadata| (m.dev(), m.ino(), m.len(), m.ctime(), m.ctime_nsec());
    (stamp(&before) == stamp(&after) && bytes.len() as u64 == size).then_some(bytes)
}

pub(super) fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&prefix(path, None, 16_384)?).ok()
}

pub(super) fn completion(
    input: &CaptureWorkerTurns,
    native: &str,
    key: String,
    kind: &str,
    stopped: &str,
    result: String,
) -> Option<Value> {
    let id = &input.session_id;
    Some(json!({
        "sessionId":id, "provider":input.provider, "turnNumber":input.turn_number,
        "nativeSessionId":native, "nativeSourceAvailable":true, "nativeSourceStatus":"available",
        "nativeActivity":"idle", "nativeFallbackAllowed":false,
        "nativeActivityEvidence":{"id":key,"kind":kind,"nativeSessionId":native,
            "providerTurnId":key,"occurredAt":stopped},
        "turns":[{"providerTurnId":key,"providerOccurredAt":stopped,
            "text":result,"transport":"provider-native",
            "data":{"nativeSessionId":native,"nativeActivityId":key,"nativeTimestampKnown":true}}]
    }))
}

pub(super) struct Peer {
    pub generation: u64,
    pub brief: Option<String>,
}

pub(super) fn pending(input: &CaptureWorkerTurns) -> Value {
    json!({"sessionId":input.session_id,"provider":input.provider,"turnNumber":input.turn_number,
        "turns":[], "nativeActivity":"unknown","nativeFallbackAllowed":false})
}

pub(super) fn trim_request(s: &str) -> &str {
    s.trim_matches(|c: char| c == '\u{feff}' || c.is_whitespace() && c != '\u{85}')
}

fn verified(
    root: &Path,
    input: &CaptureWorkerTurns,
    path: &Path,
    peer: Option<&Peer>,
) -> Option<Value> {
    let p: Value = match input.provider.as_str() {
        "antigravity" => read_json(path)?,
        "grok" => serde_json::from_slice(&prefix(path, None, 2 * 1024 * 1024)?).ok()?,
        _ => return None,
    };
    let brief = peer.and_then(|peer| peer.brief.as_deref());
    if let Some(peer) = peer {
        if p["provider"] != input.provider || p["generation"] != peer.generation {
            return None;
        }
        if let Some(message) = brief {
            let request = if input.provider == "antigravity" {
                trim_request(message)
            } else {
                message
            };
            if p["instructionId"] != *input.initial_instruction_id.as_ref()?
                || p["requestSha256"] != hex::encode(Sha256::digest(request.as_bytes()))
            {
                return None;
            }
        } else if p.get("instructionId").is_some() || p.get("requestSha256").is_some() {
            return None;
        }
    } else if p.get("generation").is_some() || p.get("provider").is_some() {
        return None;
    }
    let mut observation = match input.provider.as_str() {
        "antigravity" => super::antigravity::verified(root, input, &p, brief)?,
        "grok" => super::grok::verified(root, input, &p, peer.is_some())?,
        _ => return None,
    };
    if let Some(peer) = peer {
        let data = &mut observation["turns"][0]["data"];
        data["generation"] = peer.generation.into();
        if brief.is_some() {
            data["instructionId"] = p["instructionId"].clone();
        }
    }
    Some(observation)
}

pub(super) fn observe(
    root: &Path,
    input: &CaptureWorkerTurns,
    completed: u64,
    claimed: bool,
    peer: Option<&Peer>,
) -> Option<Value> {
    let id = &input.session_id;
    if !uuid(id) {
        return peer.map(|_| pending(input));
    }
    let dir = match input.provider.as_str() {
        "antigravity" => root.join("threads/antigravity-results").join(id),
        "grok" => root.join("grok/bindings").join(format!("{id}.json.turns")),
        _ => return None,
    };
    if peer.is_none()
        && fs::symlink_metadata(&dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        return None;
    }
    let n = input.turn_number;
    if !claimed && completed.checked_add(1) == Some(n) {
        let path = dir.join(format!("{n}.json"));
        let answer = verified(root, input, &path, peer);
        if answer.is_some() {
            return answer;
        }
    }
    Some(pending(input))
}
