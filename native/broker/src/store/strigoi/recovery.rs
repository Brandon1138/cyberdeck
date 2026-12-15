//! Select a recovery view without altering the immutable originals or
//! inferring that the model has handled any part of an archived source.
use super::*;
use indexmap::IndexMap;
struct Original {
    parts: Vec<Value>,
    body: String,
    value: Option<jsjson::Document>,
}
impl Original {
    fn thread(&self) -> Option<jsjson::Document> {
        if !self.parts[0]["id"].as_str()?.starts_with("thread:") {
            return None;
        }
        wire::parse("thread", self.value.as_deref()?)
            .ok()
            .map(jsjson::Document)
    }
    fn instruction_key(&self) -> Option<String> {
        let row = &self.parts[0];
        if row["kind"] != "instruction" || row["id"].as_str()?.starts_with("thread:") {
            return None;
        }
        let r = wire::parse("instruction", self.value.as_deref()?).ok()?;
        if r["id"] != row["id"] {
            return None;
        }
        jsjson::stringify(&json!([
            r["id"],
            r["message"],
            r["actorSessionId"],
            r["senderSessionId"],
            r["targetSessionId"],
            r["messageId"]
        ]))
        .ok()
    }
}
pub(super) struct View {
    pub checkpoint: Option<Value>,
    pub sources: Vec<Value>,
    pub recovery: Value,
    pub accounting: Value,
}
fn size(row: &Value) -> usize {
    row["text"]
        .as_str()
        .map_or(0, |s| jsjson::node_utf8(s).len())
}
fn internal(event: &Value) -> bool {
    event["source"] == "broker"
        && matches!(
            event["data"]["successionKind"].as_str(),
            Some("adoption" | "checkpoint")
        )
}
pub(super) fn select(rows: Vec<Value>, state: &Value) -> Result<View> {
    let (receipt, mut handled) = recovery_checkpoint(state, None)?;
    let available: HashSet<_> = rows
        .iter()
        .filter_map(|s| s["coverageSourceId"].as_str())
        .collect();
    let mut recovery = json!({"version":1});
    let checkpoint = if let Some(r) =
        receipt.filter(|_| handled.iter().all(|id| available.contains(id.as_str())))
    {
        recovery["baseMutationId"] = r["mutationId"].clone();
        Some(json!({"mutationId":r["mutationId"],"account":r["adoption"]["account"]}))
    } else {
        handled.clear();
        None
    };
    let total = rows.len();
    let bytes: usize = rows.iter().map(size).sum();
    let mut groups = IndexMap::<String, Vec<Value>>::new();
    for row in rows {
        let key = jsjson::stringify(&json!([
            row["kind"],
            row["id"],
            row["revision"],
            row["sha256"]
        ]))?;
        groups.entry(key).or_default().push(row);
    }
    let mut originals = Vec::new();
    let mut texts = HashSet::new();
    let mut turns = HashSet::new();
    let mut latest = HashMap::new();
    for mut parts in groups.into_values() {
        parts.sort_by_key(|r| number(r, "part"));
        let body = parts
            .iter()
            .filter_map(|p| p["text"].as_str())
            .map(jsjson::node_utf8)
            .collect::<String>();
        let original = Original {
            parts,
            value: jsjson::document(&body).ok(),
            body,
        };
        if let Some(event) = original.thread().filter(|e| internal(e)) {
            if let Some(s) = event["text"].as_str().filter(|s| !s.is_empty()) {
                texts.insert(s.to_owned());
            }
            if let Some(n) = event["data"]["expectedTurn"].as_u64() {
                turns.insert((string(&event, "sessionId")?.to_owned(), n));
            }
        }
        if let Some(key) = original.instruction_key() {
            latest.insert(key, originals.len());
        }
        originals.push(original);
    }
    for o in &originals {
        if let Some(event) = o.thread()
            && event["kind"] == "turn"
            && turns.contains(&(
                string(&event, "sessionId")?.to_owned(),
                number(&event["data"], "turnNumber"),
            ))
            && let Some(s) = event["text"].as_str().filter(|s| !s.is_empty())
        {
            texts.insert(s.to_owned());
        }
    }
    let mut selected = Vec::new();
    let mut deferred = json!({});
    let mut categories = json!({});
    for (i, o) in originals.into_iter().enumerate() {
        let row = &o.parts[0];
        let id = string(row, "id")?;
        let v = o.value.as_deref().unwrap_or(&Value::Null);
        let role = v["role"].as_str().unwrap_or("undefined");
        let category = if id.starts_with("native:") {
            format!("native:{role}")
        } else if id.starts_with("thread:") {
            format!("thread:{}", v["kind"].as_str().unwrap_or("undefined"))
        } else {
            string(row, "kind")?.to_owned()
        };
        let parts = o.parts.len();
        let count = &mut categories[&category];
        *count = json!({"parts":number(count,"parts")+parts as u64,"bytes":number(count,"bytes")+o.body.len() as u64});
        let mut reason = None;
        if o.parts.iter().all(|s| {
            s["coverageSourceId"]
                .as_str()
                .is_some_and(|id| handled.contains(id))
        }) {
            reason = Some("checkpoint-covered");
        } else if id.starts_with("thread:") {
            if let Some(e) = o.thread() {
                if e["kind"] == "lifecycle" && e["source"] == "broker" {
                    reason = Some("runtime-metadata");
                }
                if internal(&e)
                    || (e["kind"] == "turn"
                        && turns.contains(&(
                            string(&e, "sessionId")?.to_owned(),
                            number(&e["data"], "turnNumber"),
                        )))
                {
                    reason = Some("internal-recovery");
                }
            }
        } else if id.starts_with("native:")
            && matches!(role, "user" | "assistant")
            && v["text"].as_str().is_some_and(|s| texts.contains(s))
        {
            reason = Some("internal-recovery");
        } else if o
            .instruction_key()
            .is_some_and(|key| latest.get(&key) != Some(&i))
        {
            reason = Some("older-instruction-revision");
        }
        if let Some(reason) = reason {
            deferred[reason] = (number(&deferred, reason) + parts as u64).into();
        } else {
            selected.extend(o.parts);
        }
    }
    let accounting = json!({"categories":categories,"deferred":deferred,"totalParts":total,"selectedParts":selected.len(),
        "originalBytes":bytes,"selectedBytes":selected.iter().map(size).sum::<usize>()});
    Ok(View {
        sources: selected,
        checkpoint,
        recovery,
        accounting,
    })
}
