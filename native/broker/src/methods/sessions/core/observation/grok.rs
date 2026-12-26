use super::managed::{completion, prefix};
use super::{CaptureWorkerTurns, Path, Value, jsjson};
use sha2::{Digest, Sha256};

pub(super) fn verified(
    root: &Path,
    input: &CaptureWorkerTurns,
    p: &Value,
    peer: bool,
) -> Option<Value> {
    let id = &input.session_id;
    let binding = root.join("grok/bindings").join(format!("{id}.json"));
    let bytes = prefix(&binding, None, 16_384)?;
    let b: Value = serde_json::from_slice(&bytes).ok()?;
    let native = b["nativeSessionId"].as_str()?;
    let stopped = p["completedAt"].as_str()?;
    let text = p["text"].as_str()?;
    if b["id"] != *id
        || b["kind"] != if peer { "orchestrator" } else { "worker" }
        || peer && text.trim().is_empty()
        || b["cwd"] != input.cwd
        || p["sessionId"] != *id
        || native.len() > 256
        || !native.as_bytes().first()?.is_ascii_alphanumeric()
        || !native
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.:-".contains(&c))
        || p["nativeSessionId"] != native
        || p["turn"] != input.turn_number
        || p["stopReason"] != "end_turn"
        || p["sha256"] != hex::encode(Sha256::digest(text.as_bytes()))
        || p["bindingHash"] != hex::encode(Sha256::digest(&bytes))
        || jsjson::date_parse_ms(stopped)? < jsjson::date_parse_ms(&input.created_at)?
    {
        return None;
    }
    let key = format!("{native}:{}", input.turn_number);
    completion(input, native, key, "end_turn", stopped, text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::super::{json, managed::observe};
    use super::*;
    use std::{fs, os::unix::fs::symlink};
    use uuid::Uuid;

    #[test]
    fn exact_acp_answer_is_bound_to_an_unclaimed_worker_ordinal() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let id = Uuid::new_v4().to_string();
        let input = CaptureWorkerTurns {
            session_id: id.clone(),
            provider: "grok".into(),
            cwd: root.display().to_string(),
            created_at: "2026-12-22T00:00:00.000Z".into(),
            turn_number: 1,
            fallback_text: Some("quoted Grok>".into()),
            ..Default::default()
        };
        let dir = root.join("grok/bindings").join(format!("{id}.json.turns"));
        let path = root.join("grok/bindings").join(format!("{id}.json"));
        let read = || observe(&root, &input, 0, false, None).unwrap();
        let empty = |v: &Value| {
            assert_eq!(v["nativeFallbackAllowed"], false);
            assert_eq!(v["turns"], json!([]));
        };
        assert!(observe(&root, &input, 0, false, None).is_none());
        fs::create_dir_all(&dir).unwrap();
        empty(&read());
        let binding = json!({"id":id,"nativeSessionId":"test.1", "cwd":input.cwd,"kind":"worker"})
            .to_string();
        fs::write(&path, &binding).unwrap();
        let body = "ANSWER ⛵\n\n```text\nGrok> literal prompt text\n  indented code\n```";
        let record = json!({"sessionId":id,"nativeSessionId":"test.1","turn":1,"stopReason":"end_turn",
            "completedAt":"2026-12-22T01:00:00.000Z","text":body,"sha256":hex::encode(Sha256::digest(body.as_bytes())),
            "bindingHash":hex::encode(Sha256::digest(binding.as_bytes()))});
        let answer = dir.join("1.json");
        fs::write(&answer, record.to_string()).unwrap();
        let sample = read();
        assert_eq!(sample["turns"][0]["text"], body);
        assert_eq!(sample["turns"][0]["transport"], "provider-native");
        assert_eq!(
            sample["nativeActivityEvidence"]["providerTurnId"],
            "test.1:1"
        );
        empty(&observe(&root, &input, 0, true, None).unwrap());
        empty(&observe(&root, &input, 1, false, None).unwrap());
        for (k, v) in [
            ("nativeSessionId", json!("different")),
            ("turn", json!(2)),
            ("stopReason", json!("cancelled")),
            ("sessionId", json!("different")),
            ("text", json!("other")),
            ("sha256", json!("other")),
            ("completedAt", json!("2026-12-21T00:00:00.000Z")),
        ] {
            let mut changed = record.clone();
            changed[k] = v;
            fs::write(&answer, changed.to_string()).unwrap();
            empty(&read());
        }
        fs::write(&answer, record.to_string()).unwrap();
        fs::write(&path, format!("{binding}\n")).unwrap();
        empty(&read());
        fs::write(&path, &binding).unwrap();
        assert_eq!(read()["turns"][0]["text"], body);
        let target = root.join("moved");
        fs::rename(&answer, &target).unwrap();
        symlink(target, answer).unwrap();
        empty(&read());
    }
}
