//! Same immutable envelope and continuation prefix as cyberdeck-index.
//! Zod strips unknown outer keys, keeping strict nested receipt checks.
use super::{
    JournalFold, Result, StoreError, ValidatedJournal, bindings::node, list, string, wire,
};
use crate::jsjson::js_number_to_index;
use indexmap::IndexMap;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashMap};
use std::path::Path;

fn target(row: &Value) -> Result<&str> {
    if let Some(last) = list(row, "continuations").last() {
        string(last, "effectiveTargetSessionId")
    } else {
        string(row, "targetSessionId")
    }
}
fn validate(prior: Option<&Value>, row: &Value) -> Result<()> {
    let next = list(row, "continuations");
    for r in next {
        if r["instructionId"] != row["id"]
            || r["originalActorSessionId"] != row["actorSessionId"]
            || r["originalTargetSessionId"] != row["targetSessionId"]
        {
            return Err(StoreError::Invalid(
                "INSTRUCTION_CONTINUATION_IDENTITY_MISMATCH",
            ));
        }
        if row.get("logicalRecipient").is_none()
            && r["effectiveTargetSessionId"] != row["targetSessionId"]
        {
            return Err(StoreError::Invalid("INSTRUCTION_EXPLICIT_TARGET_IMMUTABLE"));
        }
    }
    let Some(prior) = prior else { return Ok(()) };
    for k in [
        "actorSessionId",
        "targetSessionId",
        "senderSessionId",
        "message",
        "messageId",
        "logicalRecipient",
        "workflowRunId",
        "createdAt",
    ] {
        if row[k] != prior[k] {
            return Err(StoreError::Invalid("INSTRUCTION_ORIGINAL_IMMUTABLE"));
        }
    }
    let old = list(prior, "continuations");
    if !next.starts_with(old) {
        return Err(StoreError::Invalid("INSTRUCTION_CONTINUATION_APPEND_ONLY"));
    }
    if next.len() > old.len()
        && (prior["launch"] == true
            || !matches!(prior["status"].as_str(), Some("accepted" | "queued")))
    {
        return Err(StoreError::Invalid("INSTRUCTION_CONTINUATION_UNSAFE"));
    }
    Ok(())
}
#[derive(Default)]
struct Mailbox {
    // Terminal instructions dominate long-lived mailboxes. Keep their validated
    // JS wire representation and decode only the rows selected by the indexes.
    latest: IndexMap<String, Box<str>>,
    targets: HashMap<String, BTreeSet<usize>>,
    unsettled: BTreeSet<usize>,
}
impl Mailbox {
    fn all(&self) -> Result<Vec<Value>> {
        self.latest
            .values()
            .map(|s| Ok(crate::jsjson::parse(s)?))
            .collect()
    }
    fn select(&self, ids: &BTreeSet<usize>) -> Result<Vec<Value>> {
        ids.iter()
            .map(|&i| Ok(crate::jsjson::parse(&self.latest[i])?))
            .collect()
    }

    fn get(&self, id: &str) -> Result<Option<Value>> {
        self.latest
            .get(id)
            .map(|row| crate::jsjson::parse(row))
            .transpose()
            .map_err(Into::into)
    }
    fn apply(&mut self, mut raw: crate::jsjson::Document) -> Result<()> {
        if raw["status"] == "delivered" {
            raw["status"] = "rendered".into();
        }
        let row = wire::parse("instruction", &raw).map_err(|_| {
            StoreError::diagnostic(
                "INVALID_REQUEST",
                wire::diagnostics("instruction", &raw, false),
                None,
            )
        })?;
        let id = string(&row, "id")?;
        let prior = self.get(id)?;
        validate(prior.as_ref(), &row)?;
        let order = self.latest.get_index_of(id).unwrap_or(self.latest.len());
        let original = string(&row, "targetSessionId")?;
        let effective = target(&row)?;
        if let Some(old) = prior {
            let previous = target(&old)?;
            if previous != original
                && previous != effective
                && let Some(ids) = self.targets.get_mut(previous)
            {
                ids.remove(&order);
                if ids.is_empty() {
                    self.targets.remove(previous);
                }
            }
        }
        for session in [original, effective] {
            self.targets
                .entry(session.into())
                .or_default()
                .insert(order);
        }
        if matches!(
            row["status"].as_str(),
            Some("completed" | "cancelled" | "undelivered")
        ) {
            self.unsettled.remove(&order);
        } else {
            self.unsettled.insert(order);
        }
        self.latest.insert(
            id.to_owned(),
            crate::jsjson::stringify(&row)?.into_boxed_str(),
        );
        Ok(())
    }
}
#[cfg(test)]
thread_local! {
    static FOLDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
struct InstructionFold;
impl JournalFold for InstructionFold {
    type State = Mailbox;
    fn fold(&self, state: &mut Mailbox, line: &str, _: usize) -> Result<()> {
        #[cfg(test)]
        FOLDS.set(FOLDS.get() + 1);
        if wire::trim(line).is_empty() {
            return Ok(());
        }
        let row = crate::jsjson::document(line).map_err(|e| {
            StoreError::diagnostic("INTERNAL_ERROR", super::replay::syntax(line, &e), None)
        })?;
        state.apply(row)
    }
}
pub struct InstructionStore(ValidatedJournal<InstructionFold>);
impl InstructionStore {
    #[cfg(test)]
    pub(crate) fn fold_count() -> usize {
        FOLDS.get()
    }
    pub fn new(state: &Path) -> Self {
        Self(ValidatedJournal::new(
            state.join("orchestration/instructions.jsonl"),
            InstructionFold,
        ))
    }
    /// Called under the canonical writer. Preserve the TS ValidatedJournal
    /// append contract (no implicit tail repair or extra SQLite lock).
    pub(crate) fn put(
        &mut self,
        input: &Value,
        evidence: &super::strigoi::StrigoiStore,
    ) -> Result<Value> {
        let row = wire::parse("instruction", input).map_err(|_| {
            StoreError::diagnostic(
                "INVALID_REQUEST",
                wire::diagnostics("instruction", input, false),
                None,
            )
        })?;
        let prior = self.get(string(&row, "id")?)?;
        validate(prior.as_ref(), &row)?;
        let ids = super::strigoi::instruction_session_ids(&row);
        evidence.publishing(&ids, |controller| {
            self.0
                .append_with(&row, None, super::notifications::writer::append_synced)
                .map_err(|e| node::open(e, self.0.path()))?;
            evidence.record("instruction", string(&row, "id")?, &row, &ids, controller)
        })?;
        Ok(row)
    }
    fn select<T>(&mut self, query: impl FnOnce(&Mailbox) -> T) -> Result<T> {
        self.0.read_selected(query).map_err(|e| self.read_error(e))
    }
    fn read_error(&self, error: StoreError) -> StoreError {
        if matches!(&error, StoreError::Io(e) if e.kind() == std::io::ErrorKind::IsADirectory) {
            node::failure(error, "read", None)
        } else {
            node::open(error, self.0.path())
        }
    }
    pub(super) fn evidence(&mut self) -> Result<Vec<Value>> {
        self.0
            .read_cut(Mailbox::all)
            .map_err(|e| self.read_error(e))?
    }
    pub fn list(&mut self, session: Option<&str>) -> Result<Vec<Value>> {
        self.select(|m| match session {
            None => m.all(),
            Some(id) => m
                .targets
                .get(id)
                .map_or_else(|| Ok(Vec::new()), |ids| m.select(ids)),
        })?
    }
    pub fn get(&mut self, id: &str) -> Result<Option<Value>> {
        self.select(|m| m.get(id))?
    }
    pub fn list_unsettled(&mut self) -> Result<Vec<Value>> {
        self.select(|m| m.select(&m.unsettled))?
    }
}

#[derive(Default)]
pub struct InstructionTargetIndex {
    sessions: IndexMap<String, IndexMap<u64, crate::jsjson::Document>>,
}
impl InstructionTargetIndex {
    pub fn observe(&mut self, event: &Value) {
        let Some(id) = event["sessionId"].as_str() else {
            return;
        };
        let data = &event["data"];
        self.restore(id, list(data, "instructionTargets"));
        // Avoid recursively copying arbitrary event.data for malformed fences.
        if event["kind"] == "instruction"
            && data["instructionState"] == "rendered"
            && let Some(instruction) = data["instructionId"].as_str()
            && let Some(turn) = js_number_to_index(&data["expectedTurn"])
            && let Some(at) = data
                .get("renderedAt")
                .filter(|v| !v.is_null())
                .unwrap_or(&event["occurredAt"])
                .as_str()
        {
            self.restore(
                id,
                &[json!({
                    "instructionId":instruction, "expectedTurn":turn, "renderedAt":at
                })],
            );
        }
    }
    pub fn restore(&mut self, id: &str, candidates: &[Value]) {
        for item in candidates {
            let Some(turn) = js_number_to_index(&item["expectedTurn"]) else {
                continue;
            };
            if turn == 0 || item["instructionId"].as_str().is_none_or(str::is_empty) {
                continue;
            }
            let Some(at) = item["renderedAt"].as_str().and_then(wire::millis) else {
                continue;
            };
            let targets = self.sessions.entry(id.into()).or_default();
            if targets
                .get(&turn)
                .and_then(|t| t["renderedAt"].as_str())
                .and_then(wire::millis)
                .is_none_or(|old| old <= at)
            {
                let mut candidate = crate::jsjson::clone_value(item);
                candidate["expectedTurn"] = turn.into();
                targets.insert(turn, crate::jsjson::Document(candidate));
            }
            if targets.len() > 64
                && let Some(smallest) = targets.keys().min().copied()
            {
                targets.shift_remove(&smallest);
            }
        }
    }
    pub fn read(&self, id: &str) -> Vec<Value> {
        self.sessions
            .get(id)
            .map(|m| m.values().map(|v| crate::jsjson::clone_value(v)).collect())
            .unwrap_or_default()
    }
    pub fn remove(&mut self, id: &str) {
        self.sessions.shift_remove(id);
    }
    pub fn session_ids(&self) -> impl Iterator<Item = &str> {
        self.sessions.keys().map(String::as_str)
    }
}

pub fn indexed_instruction_receipt(row: &Value, ledger: &Value) -> Option<Value> {
    let target = list(ledger, "instructionTargets")
        .iter()
        .find(|t| t["instructionId"] == row["id"])?;
    let expected = js_number_to_index(&target["expectedTurn"]).filter(|n| *n > 0)?;
    let turn = list(ledger, "turns")
        .iter()
        .find(|t| js_number_to_index(&t["data"]["turnNumber"]) == Some(expected));
    let mut result =
        json!({"status":"rendered","expectedTurn":expected,"renderedAt":target["renderedAt"]});
    if turn.is_some_and(|t| t["data"]["outcome"] == "cancelled") {
        result["status"] = "cancelled".into();
    } else if ledger["canonicalTurns"]
        .as_f64()
        .is_some_and(|n| n >= expected as f64)
    {
        result["status"] = "completed".into();
        result["submittedAt"] = row
            .get("submittedAt")
            .filter(|v| !v.is_null())
            .unwrap_or(&target["renderedAt"])
            .clone();
        if let Some(t) = turn
            && t["data"]["nativeTimestampKnown"] != false
            && let Some(at) = t["data"]["providerOccurredAt"].as_str()
            && let Some(completed) = wire::millis(at)
            && let Some(rendered) = target["renderedAt"].as_str().and_then(wire::millis)
            && completed >= rendered
        {
            result["completedAt"] = at.into();
        }
    }
    Some(result)
}
