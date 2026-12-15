use super::*;
use indexmap::IndexMap;
pub fn recovery_checkpoint<'a>(
    state: &'a Value,
    base: Option<&str>,
) -> Result<(Option<&'a Value>, HashSet<String>)> {
    let receipts = list(state, "continuityReceipts");
    let eligible = |r: &Value| r["adoption"]["recovery"]["version"] == 1;
    let invalid = || plain("STRIGOI_UNKNOWN_RECOVERY_BASE");
    let start = match base {
        Some(id) => Some(
            receipts
                .iter()
                .position(|r| r["mutationId"] == id && eligible(r))
                .ok_or_else(invalid)?,
        ),
        None => receipts.iter().rposition(eligible),
    };
    let mut current = start;
    let mut handled = HashSet::new();
    let mut seen = HashSet::new();
    while let Some(index) = current {
        let r = &receipts[index];
        if !seen.insert(string(r, "mutationId")?) {
            return Err(invalid());
        }
        handled.extend(
            list(&r["adoption"], "handledSourceIds")
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned),
        );
        current = match r["adoption"]["recovery"]["baseMutationId"].as_str() {
            None => None,
            Some(id) => Some(
                receipts[..index]
                    .iter()
                    .position(|r| r["mutationId"] == id && eligible(r))
                    .ok_or_else(invalid)?,
            ),
        }
    }
    Ok((start.map(|i| &receipts[i]), handled))
}

impl StrigoiStore {
    pub fn archived_turn_events(&self, id: &str) -> Result<Vec<Value>> {
        let mut groups = IndexMap::<String, Vec<Value>>::new();
        for row in self.sources()? {
            if string(&row, "id")?.starts_with("thread:")
                && list(&row, "sessionIds").iter().any(|s| s == id)
            {
                let key = jsjson::stringify(&json!([row["kind"], row["id"], row["revision"]]))?;
                groups.entry(key).or_default().push(row);
            }
        }
        let mut events = IndexMap::<String, jsjson::Document>::new();
        let full = |e: &Value| {
            e["text"]
                .as_str()
                .is_some_and(|s| e["data"]["storageOriginalLength"] == jsjson::utf16_len(s))
        };
        for group in groups.values_mut() {
            let body = self.original(group)?;
            let event = jsjson::Document(wire::parse("thread", &*jsjson::document(&body)?)?);
            let event_id = string(&event, "id")?.to_owned();
            if event["sessionId"] != id || group[0]["id"] != format!("thread:{event_id}") {
                return Err(plain("STRIGOI_TURN_EVIDENCE_IDENTITY_MISMATCH"));
            }
            if let Some(previous) = events.get(&event_id)
                && jsjson::stringify(previous)? != jsjson::stringify(&event)?
            {
                let without_text = |event: &Value| -> Result<String> {
                    let mut e = jsjson::Document(jsjson::clone_value(event));
                    if let Some(o) = e.as_object_mut() {
                        o.shift_remove("text");
                    }
                    Ok(jsjson::stringify(&e)?)
                };
                if without_text(previous)? != without_text(&event)?
                    || !event["data"]["storageOriginalLength"].is_number()
                    || (full(previous) && full(&event))
                {
                    return Err(plain("STRIGOI_TURN_EVIDENCE_CONFLICT"));
                }
                if full(previous) {
                    continue;
                }
            }
            events.insert(event_id, event);
        }
        let mut rows: Vec<_> = events.into_values().collect();
        if rows
            .iter()
            .any(|e| e["data"]["storageOriginalLength"].is_number() && !full(e))
        {
            return Err(plain("STRIGOI_TURN_EVIDENCE_INCOMPLETE"));
        }
        self.confirm_archive()?;
        rows.sort_by_key(|r| number(r, "cursor"));
        Ok(rows.into_iter().map(jsjson::Document::into_value).collect())
    }
    pub fn resolve_recovery_source_map(&self, r: &Value) -> Result<Value> {
        Ok(jsjson::parse(&self.get(r)?)?)
    }
}
