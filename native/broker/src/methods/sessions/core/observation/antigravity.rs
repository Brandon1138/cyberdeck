//! Resolve a managed session's completed answer, never the transient TUI frame.
//! The actor hook persists only source coordinates. Revalidate the binding,
//! ordinal and hash before consuming the provider's own transcript.
use super::managed::{completion, prefix, read_json, trim_request, uuid};
use super::{CaptureWorkerTurns, Path, Value, jsjson};
use sha2::{Digest, Sha256};
use std::fs;

// Mirror sameQuestion in antigravity-transcript.ts. Only the complete
// USER_REQUEST can be the brief, never text quoted in provider metadata.
fn same_question(frame: &str, message: &str) -> bool {
    let message = trim_request(message);
    if trim_request(frame) == message {
        return true;
    }
    let Some((request, mut extra)) = frame
        .strip_prefix("<USER_REQUEST>\n")
        .and_then(|v| v.split_once("\n</USER_REQUEST>"))
    else {
        return false;
    };
    if trim_request(request) != message || extra.contains("<USER_REQUEST>") {
        return false;
    }
    for tag in ["ADDITIONAL_METADATA", "USER_SETTINGS_CHANGE"] {
        if let Some(content) = extra.strip_prefix(&format!("\n<{tag}>\n")) {
            let Some((_, tail)) = content.split_once(&format!("\n</{tag}>")) else {
                return false;
            };
            extra = tail;
        }
    }
    trim_request(extra).is_empty()
}

fn answer(bytes: &[u8], p: &Value, brief: Option<&str>) -> Option<String> {
    let (mut step, mut turn, mut offset) = (None, 0u64, 0u64);
    let mut text = None;
    for row in bytes.split_inclusive(|c| *c == b'\n') {
        if row.last() != Some(&b'\n') {
            return None;
        }
        let v: Value = serde_json::from_slice(row).ok()?;
        let n = v["step_index"].as_u64()?;
        if n > 9_007_199_254_740_991 || step.is_some_and(|last| n <= last) {
            return None;
        }
        step = Some(n);
        text = None;
        if v["type"] == "USER_INPUT" {
            if v["source"] != "USER_EXPLICIT"
                || v["status"] != "DONE"
                || v["content"].as_str()?.is_empty()
                || brief
                    .is_some_and(|s| !same_question(v["content"].as_str().unwrap_or_default(), s))
            {
                return None;
            }
            turn += 1;
        } else if v["type"] == "PLANNER_RESPONSE"
            && v["source"] == "MODEL"
            && v["status"] == "DONE"
            && p["offset"] == offset
            && p["step"] == n
        {
            let content = v["content"].as_str()?;
            if !content.trim().is_empty() {
                text = Some(content.to_owned());
            }
        }
        offset += row.len() as u64;
    }
    text.filter(|_| p["turn"] == turn)
}

pub(super) fn verified(
    root: &Path,
    input: &CaptureWorkerTurns,
    p: &Value,
    brief: Option<&str>,
) -> Option<Value> {
    let id = &input.session_id;
    let bindings = root.join("threads/antigravity-conversations");
    let own = bindings.join(format!("{id}.json"));
    let b = read_json(&own)?;
    let native = b["nativeSessionId"].as_str()?;
    let transcript = b["transcriptPath"].as_str()?;
    let stopped = p["stoppedAt"].as_str()?;
    if b["sessionId"] != *id
        || p["sessionId"] != *id
        || !uuid(native)
        || p["nativeSessionId"] != native
        || p["turn"] != input.turn_number
        || p["cwd"] != input.cwd
        || b["cwd"] != input.cwd
        || p["transcriptPath"] != transcript
        || !["antigravity-cli", "antigravity"].iter().any(|app| {
            ["transcript.jsonl", "transcript_full.jsonl"]
                .iter()
                .any(|file| {
                    transcript.ends_with(&format!(
                        "/.gemini/{app}/brain/{native}/.system_generated/logs/{file}"
                    ))
                })
        })
        || jsjson::date_parse_ms(stopped)? < jsjson::date_parse_ms(&input.created_at)?
    {
        return None;
    }
    for entry in fs::read_dir(&bindings).ok()? {
        let path = entry.ok()?.path();
        if path == own || path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        if let Some(other) = read_json(&path)
            && (other["nativeSessionId"] == native || other["transcriptPath"] == transcript)
        {
            return None;
        }
    }
    // A verified prefix can supply an older result. Only the exact current
    // tail can refresh readiness after trailing Stop-hook spinner frames.
    let observed = super::super::now();
    let bytes = prefix(
        Path::new(transcript),
        Some(p["length"].as_u64()?),
        64 * 1024 * 1024,
    )?;
    if hex::encode(Sha256::digest(&bytes)) != p["sha256"].as_str()? {
        return None;
    }
    let result = answer(&bytes, p, brief)?;
    if read_json(&own)? != b {
        return None;
    }
    let key = format!("{native}:{}", p["step"].as_u64()?);
    let mut observation = completion(input, native, key, "Stop", stopped, result)?;
    if fs::symlink_metadata(transcript).ok()?.len() == bytes.len() as u64 {
        observation["nativeReadiness"] =
            super::json!({"nativeSessionId":native, "observedAt":observed});
    }
    Some(observation)
}

#[cfg(test)]
mod tests {
    use super::super::{json, managed::observe};
    use super::*;
    use std::os::unix::fs::symlink;
    use uuid::Uuid;

    #[test]
    fn completion_requires_an_exclusive_unchanged_source_and_an_unclaimed_target() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let id = Uuid::new_v4().to_string();
        let native = Uuid::new_v4().to_string();
        let input = CaptureWorkerTurns {
            session_id: id.clone(),
            provider: "antigravity".into(),
            cwd: root.display().to_string(),
            created_at: "2026-12-22T00:00:00.000Z".into(),
            turn_number: 1,
            fallback_text: Some("Generating…".into()),
            ..Default::default()
        };
        let dir = root.join("threads/antigravity-results").join(&id);
        let bindings = root.join("threads/antigravity-conversations");
        let transcript = root.join(format!(
            ".gemini/antigravity-cli/brain/{native}/.system_generated/logs/transcript.jsonl"
        ));
        let read = || observe(&root, &input, 0, false, None).unwrap();
        let empty = |v: &Value| {
            assert_eq!(v["nativeFallbackAllowed"], false);
            assert_eq!(v["turns"], json!([]));
        };
        assert!(observe(&root, &input, 0, false, None).is_none());
        for path in [dir.as_path(), &bindings, transcript.parent().unwrap()] {
            fs::create_dir_all(path).unwrap();
        }
        empty(&read());
        let binding = json!({"sessionId":id,"nativeSessionId":native, "cwd":input.cwd,
            "transcriptPath":transcript, "observedAt":input.created_at});
        let file = bindings.join(format!("{id}.json"));
        fs::write(&file, binding.to_string()).unwrap();
        let first = json!({"step_index":0,"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","content":"q1"}).to_string()+"\n";
        let result = json!({"step_index":1,"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","content":"JADE-一"}).to_string()+"\n";
        let body = first.clone() + &result;
        fs::write(&transcript, &body).unwrap();
        let p = json!({"sessionId":id,"nativeSessionId":native,"cwd":input.cwd,"transcriptPath":transcript,
            "turn":1,"step":1,"offset":first.len(),"length":body.len(),"sha256":hex::encode(Sha256::digest(body.as_bytes())),
            "stoppedAt":"2026-12-22T01:00:00.000Z"});
        let receipt = dir.join("1.json");
        fs::write(&receipt, p.to_string()).unwrap();
        let sample = read();
        assert_eq!(sample["turns"][0]["text"], "JADE-一");
        assert_eq!(sample["nativeReadiness"]["nativeSessionId"], native);
        assert!(
            jsjson::date_parse_ms(sample["nativeReadiness"]["observedAt"].as_str().unwrap())
                .is_some()
        );
        assert_eq!(sample["turns"][0]["transport"], "provider-native");
        assert_eq!(
            sample["nativeActivityEvidence"]["providerTurnId"],
            format!("{native}:1")
        );
        empty(&observe(&root, &input, 0, true, None).unwrap());
        empty(&observe(&root, &input, 1, false, None).unwrap());
        for (k, v) in [
            ("nativeSessionId", json!("other")),
            ("turn", json!(2)),
            ("step", json!(0)),
            ("length", json!(0)),
            ("offset", json!(0)),
            ("sessionId", json!("other")),
            ("stoppedAt", json!("2026-12-21T00:00:00.000Z")),
            ("cwd", json!("/other")),
        ] {
            let mut changed = p.clone();
            changed[k] = v;
            fs::write(&receipt, changed.to_string()).unwrap();
            empty(&read());
        }
        fs::write(&receipt, p.to_string()).unwrap();
        let other = bindings.join("other.json");
        fs::write(&other, binding.to_string()).unwrap();
        empty(&read());
        fs::remove_file(other).unwrap();
        fs::write(&transcript, body.clone() + &first).unwrap();
        assert!(read().get("nativeReadiness").is_none());
        assert_eq!(read()["turns"][0]["text"], "JADE-一");
        fs::write(&transcript, body.replace("JADE", "FAKE")).unwrap();
        empty(&read());
        fs::write(&transcript, &first).unwrap();
        empty(&read());
        let target = root.join("moved");
        fs::write(&target, body).unwrap();
        fs::remove_file(&transcript).unwrap();
        symlink(target, transcript).unwrap();
        empty(&read());
    }

    #[test]
    fn intermediate_frames_never_settle_a_turn() {
        let q = "{\"step_index\":0,\"type\":\"USER_INPUT\",\"source\":\"USER_EXPLICIT\",\"status\":\"DONE\",\"content\":\"q\"}\n";
        let a = "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"status\":\"DONE\",\"content\":\"OK\"}\n";
        let p = json!({"turn":1,"step":1,"offset":q.len()});
        assert_eq!(
            answer(format!("{q}{a}").as_bytes(), &p, None).as_deref(),
            Some("OK")
        );
        for tail in [
            a.replace("MODEL", "TOOL"),
            a.replace("DONE", "PENDING"),
            a.trim().to_owned(),
            format!("{a}{{\"step_index\":2,\"type\":\"TOOL_CALL\"}}\n"),
            format!("{a}{a}"),
        ] {
            assert!(answer(format!("{q}{tail}").as_bytes(), &p, None).is_none());
        }
    }
}
