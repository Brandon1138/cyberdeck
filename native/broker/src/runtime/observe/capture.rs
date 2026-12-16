use super::*;
use crate::{
    jsjson,
    store::{InstructionStore, ThreadTranscriptStore, jobs::Sources},
};
use serde_json::json;
use std::{collections::HashMap, path::PathBuf};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub trait NativeHistory {
    fn instructions(&mut self, session: &str) -> Result<Vec<Value>>;
    fn thread(&mut self, session: &str, after: u64, limit: usize) -> Result<Value>;
}
impl NativeHistory for (&mut InstructionStore, &mut ThreadTranscriptStore) {
    fn instructions(&mut self, session: &str) -> Result<Vec<Value>> {
        self.0.list(Some(session))
    }
    fn thread(&mut self, session: &str, after: u64, limit: usize) -> Result<Value> {
        self.1.read(session, after, limit)
    }
}

fn datetime(v: &Value) -> bool {
    let s = text(v);
    s.ends_with('Z')
        && s.as_bytes().get(10) == Some(&b'T')
        && s.as_bytes().get(17).is_some_and(|b| *b < b'6')
        && OffsetDateTime::parse(s, &Rfc3339).is_ok()
}
fn validate(v: &Value) -> Result<()> {
    check(
        strict(
            v,
            &[
                "sourceRoot",
                "path",
                "fromOffset",
                "throughOffset",
                "generation",
                "executionId",
                "startedAt",
                "providerTurnId",
            ],
        ) && v["sourceRoot"].is_string()
            && v["path"].is_string()
            && jsjson::js_number_to_index(&v["fromOffset"]).is_some()
            && index(&v["throughOffset"]) > 0
            && index(&v["generation"]) > 0
            && uuid(&v["executionId"])
            && v.get("startedAt").is_none_or(datetime)
            && v.get("providerTurnId").is_none_or(Value::is_string),
        "ACTIVITY_INTERVAL_INVALID",
    )
}

fn thread(
    history: &mut dyn NativeHistory,
    id: &str,
    mut visit: impl FnMut(&Value) -> Result<()>,
) -> Result<()> {
    let mut after = 0;
    loop {
        let page = jsjson::Document(history.thread(id, after, 1000)?);
        let events = list(&page["events"]);
        for event in events {
            visit(event)?;
        }
        if events.len() < 1000 {
            return Ok(());
        }
        let next = index(&page["nextCursor"]);
        check(next > after, "NATIVE_RECEIPT_AMBIGUOUS")?;
        after = next;
    }
}

/// Single owner, serialized on a blocking worker, sharing the broker's
/// durable recorder. Never bind an instruction solely by its render.
pub struct TurnNativeCapture<'a> {
    cursor: NativeActivityCursor,
    recorder: &'a mut dyn AgentActivityPort,
    history: &'a mut dyn NativeHistory,
    clock: Sources,
}

impl<'a> TurnNativeCapture<'a> {
    pub fn new(
        directory: impl Into<PathBuf>,
        recorder: &'a mut dyn AgentActivityPort,
        history: &'a mut dyn NativeHistory,
    ) -> Self {
        Self::with_cursor(NativeActivityCursor::new(directory), recorder, history)
    }
    pub fn into_cursor(self) -> NativeActivityCursor {
        self.cursor
    }
    pub fn with_cursor(
        cursor: NativeActivityCursor,
        recorder: &'a mut dyn AgentActivityPort,
        history: &'a mut dyn NativeHistory,
    ) -> Self {
        Self {
            cursor,
            recorder,
            history,
            clock: Sources::default(),
        }
    }

    pub fn capture_instruction(&mut self, r: &Value, session: Option<&Value>) {
        if !matches!(
            text(&r["status"]),
            "completed" | "undelivered" | "cancelled"
        ) {
            return;
        }
        if self.settle(r, session.unwrap_or(&Value::Null)).is_err() {
            let _=self.recorder.append(json!({"schemaVersion":1,"eventId":self.clock.id(),
                "sourceKey":format!("native-capture-failed:{}",text(&r["id"])),"runId":run_id(r),"instructionId":r["id"],
                "sessionId":r["targetSessionId"],"workerId":r["targetSessionId"],"observedAt":self.clock.now(),
                "kind":"capture.gap","operation":"capture","provenance":"broker","coverage":"unavailable","outcome":"unknown","gap":"unsupported-source"}));
        }
    }

    fn settle(&mut self, r: &Value, s: &Value) -> Result<()> {
        check(
            s["executor"] == "orbstack-container"
                && index(&r["expectedTurn"]) > 0
                && index(&s["generation"]) > 0,
            "NATIVE_CAPTURE_UNAVAILABLE",
        )?;
        let mut receipt = None;
        thread(self.history, text(&s["id"]), |e| {
            if e["kind"] == "turn" && e["data"]["turnNumber"] == r["expectedTurn"] {
                check(receipt.is_none(), "NATIVE_RECEIPT_AMBIGUOUS")?;
                receipt = Some(jsjson::Document(jsjson::clone_value(e)));
            }
            Ok(())
        })?;
        let Some(receipt) = receipt else {
            return check(r["status"] != "completed", "NATIVE_RECEIPT_AMBIGUOUS");
        };
        let data = &receipt["data"];
        if data["transport"] == "broker-lifecycle" && data["outcome"] == "cancelled" {
            return Ok(());
        }
        check(
            data["transport"] == "provider-native",
            "NATIVE_RECEIPT_AMBIGUOUS",
        )?;
        let owns = r["status"] == "completed"
            || r["status"] == "cancelled" && data["outcome"] == "cancelled";
        self.capture_completed(s, &receipt, owns.then_some(r))
    }

    pub fn capture_running(&mut self, s: &Value, interval: &Value, number: u64) {
        // Running reads are advisory. Only the authoritative pass reports loss.
        let _ = self.capture(s, interval, number, None, None);
    }

    pub fn capture_completed(
        &mut self,
        s: &Value,
        receipt: &Value,
        settled: Option<&Value>,
    ) -> Result<()> {
        let d = &receipt["data"];
        self.capture(
            s,
            &d["nativeActivity"],
            index(&d["turnNumber"]),
            Some(receipt),
            settled,
        )
    }

    fn capture(
        &mut self,
        s: &Value,
        v: &Value,
        n: u64,
        receipt: Option<&Value>,
        settled: Option<&Value>,
    ) -> Result<()> {
        validate(v)?;
        check(n > 0, "NATIVE_RECEIPT_CONFLICT")?;
        let provider = text(&s["provider"]);
        let turn = if let Some(r) = receipt {
            Some(
                text(&r["data"]["semanticTurnId"])
                    .strip_prefix(&format!("{provider}:"))
                    .ok_or(StoreError::Invalid("NATIVE_RECEIPT_CONFLICT"))?,
            )
        } else {
            v["providerTurnId"].as_str().filter(|s| !s.is_empty())
        };
        let source = format!("{}:turn:{n}", text(&v["executionId"]));
        let key = format!("{source}:turn");
        let parent = activity_identity(&key);
        let mut attr = json!({"workerId":s["id"],"sessionId":s["id"],"generation":v["generation"],"executionId":v["executionId"],"parentEventId":parent});
        let id = text(&s["id"]);
        let records = if settled.is_some() {
            vec![]
        } else {
            self.history.instructions(id)?
        };
        let mut claims = records.iter().filter(|r| {
            index(&r["expectedTurn"]) == n
                && matches!(
                    text(&r["status"]),
                    "rendered" | "submitted" | "acknowledged" | "completed"
                )
        });
        let claim = settled.or_else(|| claims.next());
        if claims.next().is_some() {
            let _=self.recorder.append(json!({"schemaVersion":1,"eventId":self.clock.id(),"sourceKey":format!("{source}:attribution-conflict"),
                "runId":id,"workerId":id,"sessionId":id,"generation":v["generation"],"executionId":v["executionId"],"provider":provider,
                "observedAt":self.clock.now(),"kind":"capture.gap","operation":"capture","provenance":"broker","coverage":"partial",
                "outcome":"unknown","gap":"attribution-conflict"}));
            return Ok(());
        }
        if let Some(r) = claim {
            if !(matches!(
                text(&r["status"]),
                "submitted" | "acknowledged" | "completed"
            ) || settled.is_some() && r["status"] == "cancelled")
            {
                return Ok(());
            }
            merge(
                &mut attr,
                &json!({"runId":run_id(r),"instructionId":r["id"],"origin":"instruction"}),
            );
            if !text(&r["causationId"]).is_empty() {
                attr["causationId"] = r["causationId"].clone();
            }
        } else {
            human_origin(
                self.history,
                &mut attr,
                id,
                n,
                receipt.map(|r| index(&r["cursor"])),
            )?;
        }
        if let Some(turn) = turn {
            attr["providerTurnId"] = turn.into();
        }
        if receipt.is_none() && self.cursor.unchanged(v, &source, &attr)? {
            return Ok(());
        }
        let mut marker = json!({"schemaVersion":1,"eventId":parent,"sourceKey":key});
        if let Some(fields) = attr.as_object() {
            for (k, v) in fields {
                if k != "parentEventId" {
                    marker[k] = v.clone();
                }
            }
        }
        if let Some(r) = claim {
            marker["parentEventId"] = r["id"].clone();
        }
        marker["provider"] = provider.into();
        marker["observedAt"] = self.clock.now().into();
        if let Some(at) = v.get("startedAt") {
            marker["occurredAt"] = at.clone();
            marker["startedAt"] = at.clone();
        }
        merge(
            &mut marker,
            &json!({"kind":"provider.turn","operation":"agent","outcome":"observed","coverage":"partial","provenance":"provider-native"}),
        );
        self.recorder.append(marker)?;
        let mut pairing = Pairing::restore(self.recorder, &attr)?;
        let mut collector = Collector {
            provider,
            source_id: &source,
            attribution: &attr,
            recorder: self.recorder,
            clock: &self.clock,
        };
        self.cursor.collect(v, &mut collector, |raw| {
            let frames = if provider == "claude" {
                claude_activity(raw)
            } else {
                codex_activity(raw)
            };
            frames.into_iter().map(|f| pairing.observe(f)).collect()
        })?;
        let Some(r) = receipt else { return Ok(()) };
        let cancelled = r["data"]["outcome"] == "cancelled";
        let end_key = format!(
            "{source}:turn:{}",
            if cancelled { "cancelled" } else { "completed" }
        );
        let mut end =
            json!({"schemaVersion":1,"eventId":activity_identity(&end_key),"sourceKey":end_key});
        merge(&mut end, &attr);
        end["provider"] = provider.into();
        end["observedAt"] = self.clock.now().into();
        let at = &r["data"]["providerOccurredAt"];
        check(datetime(at), "NATIVE_RECEIPT_CONFLICT")?;
        end["occurredAt"] = at.clone();
        if let Some(start) = v.get("startedAt") {
            end["startedAt"] = start.clone();
        }
        merge(
            &mut end,
            &json!({"kind":"provider.turn","operation":"agent","outcome":if cancelled {"cancelled"}else{"succeeded"},
            "coverage":"complete-for-source","provenance":"provider-native"}),
        );
        self.recorder.append(end)?;
        if pairing.0.values().any(|(_, open)| *open) {
            let mut gap = json!({"schemaVersion":1,"eventId":self.clock.id(),"sourceKey":format!("{source}:missing-result")});
            merge(&mut gap, &attr);
            merge(
                &mut gap,
                &json!({"provider":provider,"observedAt":self.clock.now(),"kind":"capture.gap","operation":"capture",
                "provenance":"provider-native","coverage":"partial","outcome":"unknown","gap":"missing-result"}),
            );
            self.recorder.append(gap)?;
        }
        Ok(())
    }
}

fn run_id(record: &Value) -> &Value {
    if record["workflowRunId"].is_null() {
        &record["id"]
    } else {
        &record["workflowRunId"]
    }
}

fn human_origin(
    history: &mut dyn NativeHistory,
    attr: &mut Value,
    id: &str,
    n: u64,
    before: Option<u64>,
) -> Result<()> {
    let mut previous = 0;
    let mut first = None;
    let mut initial = None;
    thread(history, id, |e| {
        let at = index(&e["cursor"]);
        if e["kind"] == "turn"
            && e["data"]["turnNumber"].is_number()
            && index(&e["data"]["turnNumber"]) < n
            && at > previous
        {
            previous = at;
            first = None;
            initial = None;
        }
        if e["kind"] == "prompt"
            && e["source"] == "human"
            && at > previous
            && before.is_none_or(|b| at < b)
        {
            first.get_or_insert_with(|| e["id"].clone());
            if e["data"]["initial"] == true {
                initial.get_or_insert_with(|| e["id"].clone());
            }
        }
        Ok(())
    })?;
    attr["runId"] = id.into();
    attr["origin"] = if initial.is_some() {
        "initial-prompt"
    } else if first.is_some() {
        "direct-input"
    } else {
        "unattributed"
    }
    .into();
    if let Some(id) = initial.or(first).filter(uuid) {
        attr["causationId"] = id;
    }
    Ok(())
}

#[derive(Default)]
struct Pairing(HashMap<String, (Option<String>, bool)>);
impl Pairing {
    fn restore(recorder: &mut dyn AgentActivityPort, attr: &Value) -> Result<Self> {
        let mut pairs = Self::default();
        let mut after = 0;
        loop {
            let page = recorder.read(text(&attr["runId"]), after, 1000)?;
            for e in &page {
                let call = text(&e["toolCallId"]);
                if call.is_empty() {
                    continue;
                }
                if e["kind"] == "tool.invocation" && e["parentEventId"] == attr["parentEventId"] {
                    pairs.0.insert(
                        call.into(),
                        (e["occurredAt"].as_str().map(str::to_owned), true),
                    );
                }
                if e["kind"] == "tool.result"
                    && let Some((_, open)) = pairs.0.get_mut(call)
                {
                    *open = false;
                }
            }
            if page.len() < 1000 {
                return Ok(pairs);
            }
            let next = index(&page[999]["sequence"]);
            check(next > after, "ACTIVITY_READ_CURSOR")?;
            after = next;
        }
    }
    fn observe(&mut self, mut f: Value) -> Value {
        let call = text(&f["toolCallId"]);
        if call.is_empty() {
            return f;
        }
        if f["kind"] == "tool.invocation" {
            if self.0.contains_key(call) {
                return json!({"kind":"capture.gap","gap":"attribution-conflict"});
            }
            self.0.insert(
                call.into(),
                (f["occurredAt"].as_str().map(str::to_owned), true),
            );
        } else if f["kind"] == "tool.result" {
            let Some((at, open)) = self.0.get_mut(call).filter(|(_, open)| *open) else {
                return json!({"kind":"capture.gap","gap":"missing-result"});
            };
            *open = false;
            if let Some(start) = at
                && let (Some(a), Some(b)) = (
                    jsjson::date_parse_ms(start),
                    jsjson::date_parse_ms(text(&f["occurredAt"])),
                )
                && b >= a
            {
                f["startedAt"] = start.clone().into();
            }
        }
        f
    }
}
