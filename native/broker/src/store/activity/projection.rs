//! Durable post-commit backfill, following activity-coordination-store.ts.
//! Skip an authority prefix only after both the capture chain and the
//! independent audit/report/handoff fingerprints have been verified.
use super::*;
use crate::{jsjson::node_utf8, store::WorkerCoordinationState};
use time::{OffsetDateTime, macros::format_description};

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn rows(v: &Value) -> &[Value] {
    v.as_array().map_or(&[], Vec::as_slice)
}
fn timestamp() -> String {
    OffsetDateTime::now_utc()
        .format(format_description!(
            "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]Z"
        ))
        .unwrap_or_default()
}
fn boundary(
    rows: &[Value],
    prior: &Value,
    fields: impl Fn(&Value) -> Value,
) -> Result<(usize, Value)> {
    let mut hash = Sha256::new();
    let mut skip = 0;
    for (i, row) in rows.iter().enumerate() {
        hash.update(wire::line(&fields(row))?);
        if prior["count"] == i + 1 && prior["hash"] == checksum(&hash) {
            skip = i + 1;
        }
    }
    Ok((skip, json!({"count":rows.len(),"hash":checksum(&hash)})))
}
fn valid_prefix(p: &Value) -> bool {
    p["version"] == 2
        && ["audits", "events", "handoffs"].iter().all(|key| {
            crate::jsjson::js_number_to_index(&p[key]["count"]).is_some()
                && p[key]["hash"].is_string()
        })
}

impl AgentActivityStore {
    pub fn reconcile(&mut self, state: &WorkerCoordinationState) {
        self.reconcile_startup(state, &mut false);
    }

    // Migration 0001 adds registration audits, never reports. Its second
    // snapshot must still capture those audits without counting the same
    // malformed report a second time during one TS service initialization.
    pub(crate) fn reconcile_startup(
        &mut self,
        state: &WorkerCoordinationState,
        uri_gap: &mut bool,
    ) {
        if !self.writable {
            return;
        }
        for _ in 0..3 {
            match self.project(state) {
                Ok(true) => return,
                Ok(false) => continue,
                Err(StoreError::Invalid("URI malformed")) => {
                    if !*uri_gap {
                        *uri_gap = self.note_gap(None).is_ok();
                    }
                    return;
                }
                Err(_) => break,
            }
        }
        let _ = self.note_gap(None);
    }
    fn save_projection(&mut self, prefix: String, generation: u64) -> Result<bool> {
        self.recover()?;
        if self.generation != generation {
            return Ok(false);
        }
        if self.verify_projection().is_err() {
            self.uncertain = true;
            return Ok(false);
        }
        if self.chain.prefix.as_ref() == Some(&prefix) && self.manifest["pendingGap"] != true {
            return Ok(true);
        }
        let body =
            json!({"prefix":prefix,"count":self.chain.count,"hash":checksum(&self.chain.hash)});
        files::write_atomic_private_file(
            &self.directory.join("activity-projection.json"),
            wire::stringify(&body)?,
        )?;
        self.chain.prefix = Some(prefix);
        self.set_gap(false)?;
        Ok(true)
    }
    fn project(&mut self, state: &WorkerCoordinationState) -> Result<bool> {
        let restored = self.restore_projection()?;
        let generation = self.generation;
        let prior = crate::jsjson::document(text(&restored["prefix"]))
            .ok()
            .filter(|p| valid_prefix(p))
            .unwrap_or_default();
        let subjects: HashMap<_, _> = state
            .subjects
            .iter()
            .map(|s| (text(&s["subjectId"]), s))
            .collect();
        let subject = |v: &Value| subjects.get(text(v)).copied().unwrap_or(&Value::Null);
        let mapping = |v: &Value| {
            let s = subject(v);
            json!([s["subjectKind"], s["resources"]["sessionId"]])
        };
        let (audit_start, audits) = boundary(&state.audits, &prior["audits"], |a| {
            json!([
                a["auditId"],
                a["subjectId"],
                a["operation"],
                a["actor"],
                a["occurredAt"],
                mapping(&a["subjectId"]),
                subject(&a["subjectId"])["budget"]["declaration"]["allocation"]["unit"]
            ])
        })?;
        let (event_start, events) = boundary(&state.events, &prior["events"], |e| {
            json!([
                e["eventId"],
                e["workerId"],
                e["submissionHash"],
                e["timestamp"],
                e["controllerLeaseVersion"],
                e["state"],
                e["resolvedAt"],
                e["resolvedBy"],
                mapping(&e["workerId"])
            ])
        })?;
        let (handoff_start, handoffs) = boundary(&state.handoffs, &prior["handoffs"], |h| {
            json!([
                h["handoffId"],
                h["issuedBy"],
                h["recipient"],
                h["issuedAt"],
                h["state"],
                h["acknowledgedAt"],
                h["consumedAt"],
                rows(&h["manifest"])
                    .iter()
                    .map(|w| json!([w["workerId"], mapping(&w["workerId"])]))
                    .collect::<Vec<_>>()
            ])
        })?;
        let prefix = wire::stringify(
            &json!({"version":2,"audits":audits,"events":events,"handoffs":handoffs}),
        )?;
        let complete = self.emit_rows(
            &state.audits[audit_start..],
            &state.events[event_start..],
            &state.handoffs[handoff_start..],
            |id| subjects.get(id).copied(),
        )?;
        if complete {
            self.save_projection(prefix, generation)
        } else {
            Ok(true)
        }
    }

    /// The live projection never checkpoints a prefix. Only replay has the
    /// entire ordered authority snapshot needed to prove that watermark.
    pub(crate) fn committed(&mut self, row: &Value, prior: &indexmap::IndexMap<String, Value>) {
        let changed: HashMap<_, _> = rows(&row["subjects"])
            .iter()
            .map(|s| (text(&s["subjectId"]), s))
            .collect();
        if self
            .emit_rows(
                rows(&row["audits"]),
                rows(&row["events"]),
                rows(&row["handoffs"]),
                |id| changed.get(id).copied().or_else(|| prior.get(id)),
            )
            .is_err()
        {
            let _ = self.note_gap(None);
        }
    }

    fn emit_rows<'a>(
        &mut self,
        audits: &[Value],
        events: &[Value],
        handoffs: &[Value],
        lookup: impl Fn(&str) -> Option<&'a Value>,
    ) -> Result<bool> {
        let mut complete = true;
        let mut emit = |id: &str, key: &str, fields: Value, coord: Value| -> Result<bool> {
            let subject = lookup(id).unwrap_or(&Value::Null);
            if subject["subjectKind"] == "orchestrator" {
                return Ok(true);
            }
            let mut event = json!({"schemaVersion":1,"eventId":event_id(key),"sequence":0,"sourceKey":key,
            "runId":id,"workerId":id,"sessionId":subject["resources"]["sessionId"]});
            for name in ["causationId", "parentEventId", "occurredAt"] {
                if !fields[name].is_null() {
                    event[name] = fields[name].clone()
                }
            }
            event["observedAt"] = timestamp().into();
            event["kind"] = fields["kind"].clone();
            event["provenance"] = fields
                .get("provenance")
                .cloned()
                .unwrap_or_else(|| "broker".into());
            event["coverage"] = "complete-for-source".into();
            event["operation"] = fields
                .get("operation")
                .cloned()
                .unwrap_or_else(|| "control".into());
            event["outcome"] = "observed".into();
            for name in ["payloadRef", "sourceHash"] {
                if let Some(value) = fields.get(name) {
                    event[name] = value.clone()
                }
            }
            event["coordination"] = coord;
            let result = if event["sessionId"].is_null() {
                self.note_gap(Some(key)).map(|_| true)
            } else {
                self.capture_projection(event)
            };
            if result.is_err() {
                complete = false;
                return Ok(false);
            }
            Ok(true)
        };
        for a in audits {
            let id = text(&a["subjectId"]);
            let subject = lookup(id).unwrap_or(&Value::Null);
            if a["operation"] == "budget-observe"
                && subject["budget"]["declaration"]["allocation"]["unit"] == "wall-clock-ms"
            {
                continue;
            }
            let audit = text(&a["auditId"]);
            let lifecycle = a["operation"] == "lifecycle";
            emit(
                id,
                &format!("coordination:audit:{audit}"),
                json!({
            "kind":if lifecycle{"worker.lifecycle"}else{"worker.control"},
            "operation":if lifecycle{"lifecycle"}else{"control"},"occurredAt":a["occurredAt"],
            "payloadRef":format!("orchestration/worker-coordination-v1.jsonl#audit={audit}")}),
                json!({"auditId":audit,"operation":a["operation"],"actor":a["actor"]}),
            )?;
        }
        for e in events {
            let worker = text(&e["workerId"]);
            let report = text(&e["eventId"]);
            let key = format!("coordination:report:{worker}:{}:received", digest(report));
            let id = event_id(&key);
            let received = emit(
                worker,
                &key,
                json!({"kind":"worker.report","provenance":"worker-report",
            "causationId":id,"occurredAt":e["timestamp"],"sourceHash":e["submissionHash"],
            "payloadRef":Self::report_payload_ref(report)?}),
                json!({"reportId":report,"leaseVersion":e["controllerLeaseVersion"],"state":"received"}),
            )?;
            let status = text(&e["state"]);
            if received && status != "active" {
                let mut coord = json!({"reportId":report});
                if let Some(actor) = e.get("resolvedBy") {
                    coord["actor"] = actor.clone()
                }
                coord["state"] = status.into();
                emit(
                    worker,
                    &format!("{key}:{status}"),
                    json!({"kind":"worker.control","causationId":id,
                "parentEventId":id,"occurredAt":e["resolvedAt"]}),
                    coord,
                )?;
            }
        }
        for h in handoffs {
            let handoff = text(&h["handoffId"]);
            for entry in rows(&h["manifest"]) {
                let worker = text(&entry["workerId"]);
                let key = format!("coordination:handoff:{handoff}:{worker}:pending");
                let pending = emit(
                    worker,
                    &key,
                    json!({"kind":"worker.handoff","causationId":handoff,"occurredAt":h["issuedAt"],
                "payloadRef":format!("orchestration/worker-coordination-v1.jsonl#handoff={handoff}")}),
                    json!({"handoffId":handoff,"actor":h["issuedBy"],"recipient":h["recipient"],"state":"pending"}),
                )?;
                let status = text(&h["state"]);
                if pending && status != "pending" {
                    emit(
                        worker,
                        &format!("{key}:{status}"),
                        json!({"kind":"worker.handoff","causationId":handoff,
                    "parentEventId":event_id(&key),"occurredAt":h.get("acknowledgedAt").unwrap_or(&h["consumedAt"])}),
                        json!({"handoffId":handoff,"recipient":h["recipient"],"state":status}),
                    )?;
                }
            }
        }
        Ok(complete)
    }
}

fn digest(key: &str) -> String {
    hex::encode(Sha256::digest(node_utf8(key).as_bytes()))
}
fn event_id(key: &str) -> String {
    let h = digest(key);
    format!(
        "{}-{}-8{}-a{}-{}",
        &h[..8],
        &h[8..12],
        &h[13..16],
        &h[17..20],
        &h[20..32]
    )
}

impl AgentActivityStore {
    // encodeURIComponent throws on lone units. Hash.update above still
    // uses Node's replacement semantics for exactly the same input.
    pub(crate) fn report_payload_ref(s: &str) -> Result<String> {
        let decoded = char::decode_utf16(crate::jsjson::utf16_units(s))
            .collect::<std::result::Result<String, _>>()
            .map_err(|_| StoreError::Invalid("URI malformed"))?;
        let mut out = String::from("orchestration/worker-coordination-v1.jsonl#report=");
        for b in decoded.bytes() {
            if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
                out.push(b as char)
            } else {
                out.push_str(&format!("%{b:02X}"))
            }
        }
        Ok(out)
    }
}

impl AgentActivityStore {
    /// activity-instruction-store.ts. A failed observer cannot reject a receipt.
    pub(crate) fn instruction(&mut self, record: &Value, target: &str, worker: Option<&Value>) {
        let id = text(&record["id"]);
        let status = text(&record["status"]);
        let updated = text(&record["updatedAt"]);
        let run = record.get("workflowRunId").unwrap_or(&record["id"]);
        let accepted = status == "accepted";
        let kind = if status == "completed" {
            "settled"
        } else {
            status
        };
        let mut frame = json!({
            "schemaVersion":1, "sequence":0,
            "eventId":if accepted { id.to_owned() } else { uuid::Uuid::new_v4().to_string() },
            "sourceKey":format!("instruction:{id}:{status}:{updated}"),
            "runId":run,"workerId":target,"sessionId":target,"instructionId":id,
            "kind":format!("instruction.{kind}"),"operation":"instruction","provenance":"broker",
            "coverage":if worker.is_some() {"complete-for-source"} else {"partial"},
            "occurredAt":updated, "observedAt":timestamp(), "outcome":"observed"
        });
        if !accepted {
            frame["parentEventId"] = id.into();
        }
        if let Some(cause) = record.get("causationId") {
            frame["causationId"] = cause.clone();
        }
        if let Some(session) = worker {
            if let Some(generation) = session.get("generation") {
                frame["generation"] = generation.clone();
            }
            if let Some(execution) = session["execution"].get("executionId") {
                frame["executionId"] = execution.clone();
            }
        }
        let _ = self.capture_projection(frame);
        let container = worker.is_some_and(|s| s["executor"] == "orbstack-container");
        let gap = if accepted && !container {
            "unwired"
        } else if matches!(status, "completed" | "undelivered" | "cancelled")
            && (!container
                || record.get("expectedTurn").is_none()
                || worker.is_none_or(|s| s.get("generation").is_none()))
        {
            "failed"
        } else {
            // RT-SEAM(rt-session): submit container turn receipts to TurnNativeCapture.
            return;
        };
        {
            let _ = self.capture_projection(json!({
                "schemaVersion":1,"sequence":0,"eventId":uuid::Uuid::new_v4().to_string(),
                "sourceKey":format!("native-capture-{gap}:{id}"),"runId":run,
                "workerId":target,"sessionId":target,"instructionId":id,
                "observedAt":timestamp(),"kind":"capture.gap","operation":"capture",
                "provenance":"broker","coverage":"unavailable","outcome":"unknown","gap":"unsupported-source"
            }));
        }
    }
}
