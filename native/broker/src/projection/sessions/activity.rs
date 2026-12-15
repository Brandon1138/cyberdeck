//! Coordination is authoritative. Capture the post-commit gap only in a
//! private, disposable projection, keeping source keys and attribution proofs.
use super::{
    Result, StoreError, View as Sessions,
    backfill::Backfill,
    history::{History, Scratch},
    number, optional_json, rows, text, timestamp,
};
use crate::{
    jsjson::{node_utf8, stringify},
    store::AgentActivityStore,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

enum Reader {
    Stored(Box<AgentActivityStore>),
    Rebuilt(Box<Backfill>),
    Missing,
}

pub(super) struct Activity {
    reader: Reader,
    health: Value,
    overlay: Option<Overlay>,
}

// A stored journal may still lack some committed coordination sources.
// Only replay the synthetic suffix, never a copy of the durable prefix.
struct Overlay {
    scratch: Scratch,
    name: String,
    offset: u64,
}

impl Overlay {
    fn visit(&self, mut capture: impl FnMut(Value) -> Result<bool>) -> Result<()> {
        let file = File::open(self.scratch.0.join(&self.name))?;
        crate::store::lines::committed_file_lines(
            &file,
            self.offset,
            None,
            |_| {},
            |line, _, _| capture(crate::jsjson::parse(line)?).map(|_| ()),
            |_| Ok(()),
        )?;
        Ok(())
    }

    // A copy is only needed if at least one source is missing. Never link to
    // input files. Only copy journal components, no provider or telemetry data.
    fn stage(source: &Path) -> Result<(Self, BufWriter<File>)> {
        let scratch = Scratch::new(source.parent().unwrap_or(source))?;
        let manifest = optional_json(&source.join("activity-health.json"))?;
        let active = number(&manifest["active"]);
        let name = if active == 0 {
            "activity.jsonl".into()
        } else {
            format!("activity-segment-{active}.jsonl")
        };
        if source.try_exists()? {
            for entry in fs::read_dir(source)? {
                let entry = entry?;
                let filename = entry.file_name();
                let file = filename.to_string_lossy();
                if file == name
                    || !(matches!(
                        file.as_ref(),
                        "activity-pins.json"
                            | "activity-health.json"
                            | "activity-retired.bin"
                            | "activity.jsonl"
                    ) || file.starts_with("activity-segment-"))
                {
                    continue;
                }
                if !entry.file_type()?.is_file() {
                    return Err(StoreError::Invalid("Invalid activity source"));
                }
                fs::copy(entry.path(), scratch.0.join(&filename))?;
            }
        }
        let mut output = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(scratch.0.join(&name))?;
        let input = source.join(&name);
        let mut offset = 0;
        if input.try_exists()? {
            let file = File::open(input)?;
            let end = crate::store::lines::committed_file_lines(
                &file,
                0,
                None,
                |_| {},
                |_, _, _| Ok(()),
                |_| Ok(()),
            )?;
            offset = std::io::copy(&mut file.take(end.committed_bytes), &mut output)?;
        }
        Ok((
            Self {
                scratch,
                name,
                offset,
            },
            BufWriter::new(output),
        ))
    }
}

impl Activity {
    pub fn open(sessions: &Sessions, history: &History, prior: Option<&Self>) -> Result<Self> {
        let root = &sessions.ctx.state_dir;
        let dir = root.join("activity");
        if matches!(fs::symlink_metadata(&dir),Err(ref e) if e.kind()==std::io::ErrorKind::NotFound)
        {
            let previous = match prior.map(|a| &a.reader) {
                Some(Reader::Rebuilt(index)) => Some(index.as_ref()),
                _ => None,
            };
            let (store, health) = Backfill::build(root, history, previous)?;
            return Ok(Self {
                reader: Reader::Rebuilt(Box::new(store)),
                health,
                overlay: None,
            });
        }
        let Ok(mut reader) = AgentActivityStore::open(&dir) else {
            let mut lost = 1;
            project(history, |_| {
                lost += 1;
                Ok(false)
            })?;
            return Ok(Self {
                reader: Reader::Missing,
                health: json!({"degraded":true,"dropped":lost,"retained":0,"uncertain":true}),
                overlay: None,
            });
        };
        let base = reader.health()?;
        let mut sequence = reader.sequence;
        let mut staged = None;
        let mut seen = HashSet::new();
        let mut dropped = number(&base["dropped"]);
        let mut capture = |mut event: Value| {
            if event["sessionId"].is_null() {
                // The durable dropped count already includes each retired
                // gap key. Only simulate missing, not-yet-committed losses.
                let key = AgentActivityStore::missing_session_key(text(&event["sourceKey"]));
                if !reader.has_gap(&key)? && seen.insert(key) {
                    dropped += 1;
                }
                return Ok(true);
            }
            match reader.source_status(&event) {
                Ok(Some(_)) => return Ok(true),
                Err(StoreError::Invalid("ACTIVITY_ATTRIBUTION_CONFLICT")) => {
                    dropped += 1;
                    return Ok(false);
                }
                Err(e) => return Err(e),
                Ok(None) => {}
            }
            if !seen.insert(Sha256::digest(node_utf8(text(&event["sourceKey"])).as_bytes()).into())
            {
                return Ok(true);
            }
            let (_, output) = match staged.as_mut() {
                Some(s) => s,
                None => staged.insert(Overlay::stage(&dir)?),
            };
            sequence += 1;
            event["sequence"] = sequence.into();
            writeln!(output, "{}", stringify(&event)?)?;
            Ok(true)
        };
        // Refresh pins and the authoritative prefix from disk. Fill remaining
        // gaps in their previously published order before admitting new keys.
        if let Some(prior) = prior {
            if let Some(overlay) = &prior.overlay {
                overlay.visit(&mut capture)?;
            } else if let Reader::Rebuilt(index) = &prior.reader {
                index.visit(&mut capture)?;
            }
        }
        project(history, capture)?;
        let overlay = if let Some((overlay, mut file)) = staged {
            file.flush()?;
            drop(file);
            reader = AgentActivityStore::open(&overlay.scratch.0)?;
            Some(overlay)
        } else {
            None
        };
        let mut health = reader.health()?;
        health["dropped"] = dropped.into();
        if dropped == number(&base["dropped"]) {
            health["pendingGap"] = false.into()
        }
        health["degraded"] =
            (dropped > 0 || health["pendingGap"] == true || health["uncertain"] == true).into();
        Ok(Self {
            reader: Reader::Stored(Box::new(reader)),
            health,
            overlay,
        })
    }

    pub fn read(&mut self, query: Option<(&str, bool, u64, usize)>) -> Result<Value> {
        let Some((id, session, after, limit)) = query else {
            return Ok(self.health.clone());
        };
        let events = match &mut self.reader {
            Reader::Rebuilt(store) => store.read(id, session, after, limit)?,
            Reader::Stored(store) if session => store.read_session(id, after, limit)?,
            Reader::Stored(store) => store.read(id, after, limit)?,
            Reader::Missing if session => {
                return Err(StoreError::Invalid("ACTIVITY_SESSION_CAPTURE_UNAVAILABLE"));
            }
            Reader::Missing => vec![],
        };
        let mut page = json!({});
        page["events"] = Value::Array(events);
        page["health"] = self.health.clone();
        Ok(page)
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

pub(super) fn project(
    history: &History,
    mut capture: impl FnMut(Value) -> Result<bool>,
) -> Result<()> {
    let subjects: HashMap<_, _> = history
        .state
        .subjects
        .iter()
        .map(|s| (text(&s["subjectId"]), s))
        .collect();
    let mut emit = |id: &str, key: &str, fields: Value, coord: Value| -> Result<bool> {
        let subject = subjects.get(id).copied().unwrap_or(&Value::Null);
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
        capture(event)
    };
    history.audits(|a| {
        let id = text(&a["subjectId"]);
        let subject = subjects.get(id).copied().unwrap_or(&Value::Null);
        if a["operation"] == "budget-observe"
            && subject["budget"]["declaration"]["allocation"]["unit"] == "wall-clock-ms"
        {
            return Ok(());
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
        Ok(())
    })?;
    let reports = history.events(|e| {
        let worker = text(&e["workerId"]);
        let report = text(&e["eventId"]);
        let key = format!("coordination:report:{worker}:{}:received", digest(report));
        let id = event_id(&key);
        let received = emit(
            worker,
            &key,
            json!({"kind":"worker.report","provenance":"worker-report",
            "causationId":id,"occurredAt":e["timestamp"],"sourceHash":e["submissionHash"],
            "payloadRef":AgentActivityStore::report_payload_ref(report)?}),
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
        Ok(())
    });
    // The writable reconciler already recorded this load's unkeyed gap.
    // Do not synthesize the failed report or later activity in the reader.
    if matches!(reports, Err(StoreError::Invalid("URI malformed"))) {
        return Ok(());
    }
    reports?;
    for h in &history.state.handoffs {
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
    Ok(())
}
