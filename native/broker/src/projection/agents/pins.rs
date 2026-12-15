//! Read-only retention fence. Missing, torn or inconsistent evidence skips
//! the retirement projection. No marker creation, repair or hold publication.
use super::*;

impl Agents {
    pub(super) fn pins(&self) -> Result<HashSet<String>> {
        let mut pins: HashSet<_> = self
            .bindings
            .lock()
            .retention_pins()
            .map_err(store_error)?
            .into_iter()
            .collect();
        let state = self.bindings.lock().resident_state().map_err(store_error)?;
        for packet in packets::references(&state) {
            let mut cursor = None;
            loop {
                let page = self.packet_page(packet, cursor.as_deref())?;
                for source in array(&page["sources"]) {
                    add_ids(&mut pins, &source["sessionIds"])?
                }
                cursor = page["nextCursor"].as_str().map(str::to_owned);
                if cursor.is_none() {
                    break;
                }
            }
        }
        let dir = self.root().join("orchestration/strigoi");
        if let Some(body) = optional(&dir, "evidence-safety.json")? {
            let record: Value = serde_json::from_str(&body).map_err(internal)?;
            let safety = &record["state"];
            if safety["schemaVersion"] != 1
                || record["sha256"] != hash(safety)?
                || !safety["deletions"].is_array()
            {
                return Err(corrupt());
            }
            add_ids(&mut pins, &safety["retainedSessionIds"])?;
            for deletion in array(&safety["deletions"]) {
                pins.insert(text(&deletion["sessionId"]).to_owned());
            }
        } else if optional(&dir, "evidence-safety.json.initialized")?.is_some() {
            return Err(corrupt());
        }
        let mut groups = HashMap::<String, Vec<Value>>::new();
        for row in archive(&dir)? {
            add_ids(&mut pins, &row["sessionIds"])?;
            let key = hash(&json!([
                row["kind"],
                row["id"],
                row["revision"],
                row["sha256"]
            ]))?;
            groups.entry(key).or_default().push(row);
        }
        for group in groups.values_mut() {
            group.sort_by_key(|s| num(&s["part"]));
            let mut hasher = Sha256::new();
            for (part, row) in group.iter().enumerate() {
                if row["part"] != part {
                    return Err(corrupt());
                }
                let content = self.source_text(row)?;
                if content.len() > 32768 {
                    return Err(corrupt());
                }
                hasher.update(content.as_bytes());
            }
            if group[0]["sha256"] != hex::encode(hasher.finalize()) {
                return Err(corrupt());
            }
        }
        Ok(pins)
    }
}

fn corrupt() -> RpcError {
    internal("STRIGOI_CORRUPT_PINS")
}
fn optional(root: &Path, name: &str) -> Result<Option<String>> {
    match std::fs::read_to_string(root.join(name)) {
        Ok(body) => Ok(Some(body)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(internal(e)),
    }
}
fn add_ids(pins: &mut HashSet<String>, ids: &Value) -> Result<()> {
    for id in ids.as_array().ok_or_else(corrupt)? {
        if !records::uuid(text(id)) {
            return Err(corrupt());
        }
        pins.insert(text(id).to_owned());
    }
    Ok(())
}
fn hash(v: &Value) -> Result<String> {
    Ok(digest(&store::stringify(v).map_err(store_error)?))
}
fn archive(root: &Path) -> Result<Vec<Value>> {
    let marker = optional(root, "sources.json.initialized")?;
    let base = optional(root, "sources.json")?;
    let mut sources = Vec::new();
    if let Some(body) = &base {
        if !matches!(marker.as_deref(), Some("1\n" | "2\n")) {
            return Err(corrupt());
        }
        let v: Value = serde_json::from_str(body).map_err(internal)?;
        if v["schemaVersion"] != 1 || v["sha256"] != hash(&v["sources"])? {
            return Err(corrupt());
        }
        for s in v["sources"].as_array().ok_or_else(corrupt)? {
            sources.push(records::parse("source", s)?)
        }
    } else if marker.is_some() {
        return Err(corrupt());
    }
    let journal = root.join("sources.jsonl");
    let initialized = optional(root, "sources.jsonl.initialized")?;
    let Some(body) = optional(root, "sources.jsonl.head")? else {
        if marker.as_deref() == Some("2\n")
            || initialized.is_some()
            || journal.try_exists().map_err(internal)?
        {
            return Err(corrupt());
        }
        return Ok(sources);
    };
    if base.is_none()
        || initialized.as_deref() != Some("1\n")
        || !journal.try_exists().map_err(internal)?
    {
        return Err(corrupt());
    }
    let head: Value = serde_json::from_str(&body).map_err(internal)?;
    let count = head["count"].as_u64().ok_or_else(corrupt)?;
    let mut previous = digest("[]");
    let mut confirmed = count == 0 && head["sha256"] == previous;
    let mut n = 0;
    let boundary = store::complete_jsonl_lines(&journal, |line, _| {
        if line.is_empty() {
            return Ok(());
        }
        let row: Value = serde_json::from_str(line)?;
        let entries = array(&row["sources"]);
        let next = digest(&store::stringify(
            &json!({"previous":previous,"sources":entries}),
        )?);
        if entries.is_empty() || row["previous"] != previous || row["sha256"] != next {
            return Err(store::StoreError::Invalid("STRIGOI_CORRUPT_PINS"));
        }
        for s in entries {
            sources.push(
                records::parse("source", s)
                    .map_err(|_| store::StoreError::Invalid("STRIGOI_CORRUPT_PINS"))?,
            )
        }
        n += 1;
        if count == n {
            confirmed = head["sha256"] == next
        }
        previous = next;
        Ok(())
    })
    .map_err(store_error)?;
    if !confirmed || boundary.tail_bytes != 0 {
        return Err(corrupt());
    }
    Ok(sources)
}
