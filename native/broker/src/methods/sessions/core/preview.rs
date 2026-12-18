//! Match the catalog sequence: preview, changed model, then attention.
//! Recheck the process and output revision after every asynchronous effect.
use super::*;
use crate::runtime::observe::WorkerTurnObservationAdapter;

type Adapter = WorkerTurnObservationAdapter<ReplayDigest>;

pub(super) fn valid(r: &RuntimeSession, epoch: u64, revision: u64) -> bool {
    r.is_current(epoch)
        && r.revision == revision
        && !r.stop_requested
        && !r.outgoing
        && r.record["executionState"] == "active"
}

fn apply(record: &mut Value, preview: &Value, assistant: bool) -> bool {
    if preview["kind"] == "none" {
        return false;
    }
    let same = record["latestPreview"] == preview["text"];
    let kind = if preview["kind"] == "prompt" || preview["kind"] == "assistant" && assistant {
        Some(preview["kind"].clone())
    } else if same {
        record.get("latestPreviewKind").cloned()
    } else {
        None
    };
    if same && kind.as_ref() == record.get("latestPreviewKind") {
        return false;
    }
    record["latestPreview"] = preview["text"].clone();
    if let Some(kind) = kind {
        record["latestPreviewKind"] = kind
    } else {
        remove(record, "latestPreviewKind")
    }
    true
}

impl SessionCore {
    pub(super) async fn refresh_preview(
        &self,
        session: &LiveSession,
        epoch: u64,
        revision: u64,
        rows: Vec<Value>,
        model: Option<Value>,
    ) -> Result<()> {
        let (stored, handle, input) = {
            let r = session.lock();
            if !valid(&r, epoch, revision) {
                return Ok(());
            }
            let record = &r.record;
            (
                record.get("latestPreview").cloned(),
                r.handle.clone(),
                CaptureWorkerTurns {
                    session_id: r.id().into(),
                    provider: r.provider().into(),
                    cwd: text(&record["cwd"]).into(),
                    created_at: text(&record["createdAt"]).into(),
                    turn_number: r.completed_turns,
                    initial_instruction_id: record["initialInstructionId"]
                        .as_str()
                        .map(str::to_owned),
                    codex_marker_required: Some(record["codexActorMarker"] == true),
                    allow_fallback: Some(false),
                    ..Default::default()
                },
            )
        };
        let core = self.owner();
        let (preview, assistant, model) = blocking(move || {
            let model = if input.provider == "antigravity" {
                store::native_telemetry::read_antigravity_observed_model(
                    core.root(),
                    &input.session_id,
                    &input.cwd,
                )
                .or(model)
            } else {
                model
            };
            let captured = rows
                .into_iter()
                .map(|mut row| {
                    let mut message = json!({"role":"assistant"});
                    message["text"] = row["text"].take();
                    message
                })
                .collect::<Vec<_>>();
            if !captured.is_empty() {
                let mut source = json!({});
                source["transcript"] = Value::Array(captured);
                let preview = Adapter::preview(&source);
                if preview["kind"] != "none" {
                    return Ok((preview, true, model));
                }
            }
            // Only pay for the bounded history window and replay snapshot
            // when the just-committed receipts contain no usable prose.
            let mut messages = vec![];
            let model = if matches!(input.provider.as_str(), "codex" | "claude") {
                core.sample_with_messages(&input, Some(&mut messages))
                    .ok()
                    .and_then(|s| s.model)
                    .or(model)
            } else {
                model
            };
            let mut source = json!({});
            source["transcript"] = Value::Array(messages);
            let assistant = Adapter::preview(&source)["kind"] == "assistant";
            if let Some(stored) = stored {
                source["storedPreview"] = stored
            }
            if let Some(handle) = handle {
                source["replay"] = String::from_utf8_lossy(&handle.snapshot())
                    .into_owned()
                    .into();
            }
            Ok((Adapter::preview(&source), assistant, model))
        })
        .await?;
        let changed = {
            let mut r = session.lock();
            if !valid(&r, epoch, revision) {
                return Ok(());
            }
            apply(&mut r.record, &preview, assistant)
        };
        if changed {
            self.registry().persist(session).await?
        }
        if let Some(model) = model {
            let id = {
                let mut r = session.lock();
                let old = &r.record["observedModel"];
                if !valid(&r, epoch, revision)
                    || old["model"] == model["model"] && old["effort"] == model["effort"]
                {
                    return Ok(());
                }
                r.record["observedModel"] = model;
                r.id().to_owned()
            };
            self.registry().persist(session).await?;
            if valid(&session.lock(), epoch, revision) {
                self.registry().update(&id)
            }
        }
        Ok(())
    }
}
