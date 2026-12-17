//! Durable side of StrigoiTurns and StrigoiDemand. No effect is dispatched
//! from a receipt, a transcript preview or the size of an evidence packet.
use super::*;
use indexmap::IndexMap;
const MAP: &str = "STRIGOI_RECOVERY_SOURCE_IDS ";

// Different JSON objects can never be identical JS references. Keep
// undefined distinct from null and use JS Number equality for ordinals.
fn same_ordinal(a: Option<&Value>, b: Option<&Value>) -> bool {
    match (a, b) {
        (Some(Value::Array(_) | Value::Object(_)), _) => false,
        (Some(Value::Number(a)), Some(Value::Number(b))) => a.as_f64() == b.as_f64(),
        _ => a == b,
    }
}

fn visit_events(
    store: &StrigoiStore,
    id: &str,
    incomplete: &'static str,
    mut visit: impl FnMut(jsjson::Document) -> Result<()>,
) -> Result<()> {
    let mut cursor = 0;
    loop {
        let mut page = jsjson::Document(store.transcript(|t| t.read(id, cursor, 100))?);
        if page.get("fragment").is_some() || page.get("continuation").is_some() {
            return Err(plain(incomplete));
        }
        let next = number(&page, "nextCursor");
        let events = page["events"]
            .as_array_mut()
            .ok_or_else(super::super::corrupt)?;
        if events.is_empty() {
            break;
        }
        // An early return must still discard the rest of the page iteratively.
        for row in events {
            visit(jsjson::Document(row.take()))?;
        }
        if next <= cursor {
            break;
        }
        cursor = next;
    }
    Ok(())
}

fn adoption(input: &Value) -> Option<Value> {
    let a = schema::parse("adoption", input).ok()?;
    let account = a["account"].as_str()?;
    let ids = list(&a, "handledSourceIds");
    if wire::trim(account).is_empty()
        || jsjson::node_utf8(account).len() > 32768
        || ids
            .iter()
            .filter_map(Value::as_str)
            .collect::<HashSet<_>>()
            .len()
            != ids.len()
    {
        return None;
    }
    Some(a)
}
fn parse_reply(s: &str) -> Option<jsjson::Document> {
    let s = wire::trim(s);
    let s = s.strip_prefix("```").map_or(s, |s| {
        s.strip_prefix("json")
            .unwrap_or(s)
            .trim_start_matches(wire::js_space)
    });
    jsjson::document(s.strip_suffix("```").unwrap_or(s)).ok()
}
impl StrigoiStore {
    fn parse_adoption(&self, mut reply: jsjson::Document, intent: &str) -> Result<Option<Value>> {
        if let Some(full) = adoption(&reply) {
            return Ok(Some(full));
        }
        if reply.get("handledSourceIds").is_some() || reply.get("recovery").is_none() {
            return Ok(None);
        }
        let Some(indices) = reply
            .get_mut("handledSourceIndices")
            .and_then(Value::as_array_mut)
        else {
            return Ok(None);
        };
        let Some(indices) = indices
            .iter()
            .map(jsjson::js_number_to_index)
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        if indices.iter().collect::<HashSet<_>>().len() != indices.len() {
            return Ok(None);
        }
        if let Some(o) = reply.as_object_mut() {
            o.shift_remove("handledSourceIndices");
            o.insert("handledSourceIds".into(), json!([]));
        }
        let Some(mut canonical) = adoption(&reply) else {
            return Ok(None);
        };
        // The map is trusted only when it was included in the original durable
        // broker intent. A reply cannot supply an artifact path or source map.
        let mut maps = intent.split('\n').filter_map(|line| line.strip_prefix(MAP));
        let (Some(raw), None) = (maps.next(), maps.next()) else {
            return Ok(None);
        };
        let Ok(parsed) = jsjson::document(raw) else {
            return Ok(None);
        };
        let resolved;
        let ids = if parsed.as_object().is_some_and(|o| o.len() == 2)
            && parsed["artifactId"].as_str().is_some_and(valid_uuid)
            && archive::digest_string(&parsed["sha256"])
        {
            resolved = jsjson::Document(self.resolve_recovery_source_map(&parsed)?);
            resolved.as_array()
        } else {
            parsed.as_array()
        };
        let Some(ids) = ids else { return Ok(None) };
        if !ids.iter().all(archive::digest_string)
            || ids
                .iter()
                .filter_map(Value::as_str)
                .collect::<HashSet<_>>()
                .len()
                != ids.len()
            || indices.iter().any(|i| *i >= ids.len() as u64)
        {
            return Ok(None);
        }
        canonical["handledSourceIds"] = Value::Array(
            indices
                .into_iter()
                .map(|i| ids[i as usize].clone())
                .collect(),
        );
        Ok(Some(canonical))
    }
    /// A persisted attempt id fences another write even without a render receipt.
    pub fn has_turn_intent(&self, instruction: &str, who: &Value) -> Result<bool> {
        let id = string(who, "sessionId")?;
        if self
            .archived_turn_events(id)?
            .iter()
            .any(|e| e["data"]["instructionId"] == instruction)
        {
            return Ok(true);
        }
        let mut found = false;
        visit_events(
            self,
            id,
            "STRIGOI_TURN_EVIDENCE_REQUIRES_PAGED_READER",
            |row| {
                found |= row["data"]["instructionId"] == instruction;
                Ok(())
            },
        )?;
        Ok(found)
    }
    /// Return unknown for a queued or ambiguous intent. Only a matching
    /// provider-native semantic receipt can establish completion.
    pub fn observe_turn(&self, instruction: &str, who: &Value) -> Result<Value> {
        let id = string(who, "sessionId")?;
        let mut by_id = IndexMap::new();
        for row in self.archived_turn_events(id)? {
            by_id.insert(string(&row, "id")?.to_owned(), jsjson::Document(row));
        }
        visit_events(
            self,
            id,
            "STRIGOI_TURN_EVIDENCE_REQUIRES_PAGED_READER",
            |row| {
                by_id.entry(string(&row, "id")?.to_owned()).or_insert(row);
                Ok(())
            },
        )?;
        let mut events: Vec<_> = by_id.into_values().collect();
        events.sort_by_key(|r| number(r, "cursor"));
        let mut attempts = events.iter().filter(|e| {
            e["data"]["instructionId"] == instruction
                && e["data"]["generation"] == who["generation"]
        });
        let unknown = json!({"outcome":"unknown"});
        let Some(intent) = attempts.clone().next() else {
            return Ok(unknown);
        };
        if attempts
            .clone()
            .any(|e| e["data"]["successionOutcome"] == "terminated")
        {
            return Ok(json!({"outcome":"terminated"}));
        }
        let Some(rendered) = attempts.find(|e| e["data"]["instructionState"] == "rendered") else {
            return Ok(unknown);
        };
        let Some(turn) = events.iter().find(|e| {
            e["kind"] == "turn"
                && same_ordinal(
                    e["data"].get("turnNumber"),
                    rendered["data"].get("expectedTurn"),
                )
                && e["data"]["transport"] == "provider-native"
        }) else {
            if rendered["data"]["expectedTurn"].is_number()
                && self.env.native_turn_observed(who, rendered)
            {
                return Ok(json!({"outcome":"unknown","nativeTurnObserved":true}));
            }
            return Ok(unknown);
        };
        if turn["data"]["outcome"] == "cancelled" {
            return Ok(json!({"outcome":"terminated"}));
        }
        let mut result = json!({"outcome":"completed"});
        if let Some(reply) = turn["text"].as_str().and_then(parse_reply) {
            if intent["data"]["successionKind"] == "checkpoint" {
                if let Some(prose) = reply["checkpoint"].as_str() {
                    result["checkpoint"] = prose.into();
                }
            } else if let Some(a) =
                self.parse_adoption(reply, intent["text"].as_str().unwrap_or_default())?
            {
                result["adoption"] = a;
            }
        }
        Ok(result)
    }

    /// The caller supplies current worker subjects and the same completion
    /// counts used for attention. Historical packets do not create demand.
    pub fn demand_evidence(
        &self,
        who: &Value,
        controller: &str,
        subjects: &[Value],
        mut completions: impl FnMut(&str) -> Result<u64>,
    ) -> Result<Vec<String>> {
        let state = self.read()?;
        if state["activeBinding"]["sessionId"] != who["sessionId"]
            || state["activeGeneration"] != who["generation"]
        {
            return Err(plain("STRIGOI_STALE_INCARNATION"));
        }
        let pins = self.pins()?;
        let waits: Vec<_> = sources::attention(&self.root)?
            .into_iter()
            .filter(|w| w["controllerId"] == controller)
            .collect();
        let mut evidence = Vec::new();
        for wait in &waits {
            if wait["status"] == "armed" {
                evidence.push(format!("attention:{}", string(wait, "epoch")?));
            }
        }
        for worker in subjects {
            let lease = &worker["lease"];
            if lease["controller"]["controllerId"] != controller || lease["state"] == "released" {
                continue;
            }
            let key = string(worker, "subjectId")?;
            if worker["lifecycle"] != "done" {
                evidence.push(format!("worker:{key}:{}", number(lease, "version")));
                continue;
            }
            let target = &worker["resources"]["sessionId"];
            let consumed = waits
                .iter()
                .flat_map(|w| list(&w["coverage"], "consumed"))
                .filter(|p| p["sessionId"] == *target)
                .map(|r| number(r, "completionTurn"))
                .max()
                .unwrap_or(0);
            let completed = completions(target.as_str().unwrap_or(key))?;
            if completed > consumed {
                evidence.push(format!("result:{key}:{completed}"));
            }
        }
        for id in pins {
            let mut pending = None;
            visit_events(self, &id, "STRIGOI_DEMAND_EVIDENCE_INCOMPLETE", |event| {
                if event["kind"] == "prompt" && event["source"] == "human" {
                    pending = Some(string(&event, "id")?.to_owned());
                }
                if event["kind"] == "turn" && event["data"]["transport"] == "provider-native" {
                    pending = None;
                }
                Ok(())
            })?;
            if let Some(event) = pending {
                evidence.push(format!("conversation:{id}:{event}"));
            }
        }
        Ok(evidence)
    }
}
