//! WorkflowService.send holds the same admission and projection lock as create/cancel.
//! The instruction queue runs only after both durable appends, outside the writer lock.
use super::*;
use crate::{methods::notify::Feed, store::jobs::schema};
use indexmap::IndexMap;
use serde_json::json;
use std::{
    fs::File,
    os::unix::fs::{FileExt, MetadataExt},
    path::Path,
};

#[derive(Default)]
struct Conversation {
    run: Value,
    messages: IndexMap<String, Value>,
    cursor: u64,
    bytes: usize,
}
impl Conversation {
    fn push(&mut self, message: Value) {
        self.cursor = count(&message["cursor"]);
        self.bytes += message["text"].as_str().map_or(0, str::len);
        let id = message["messageId"].as_str().expect("message id");
        self.messages.entry(id.into()).or_insert(message);
    }
}
fn count(v: &Value) -> u64 {
    v.as_u64().unwrap_or_default()
}

// Keep hot runs under the workflow writer lock. Cold reads use WorkflowStore's
// validation and error mapping. Discard the cache on replacement, torn tails,
// failed appends (including an error after fsync), or a different writer.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp(u64, u64, u64, i64, i64, i64, i64);
impl Stamp {
    fn read(path: &Path) -> Option<Self> {
        let file = match File::open(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Some(Self(0, 0, 0, 0, 0, 0, 0));
            }
            result => result.ok()?,
        };
        let m = file.metadata().ok()?;
        if !m.is_file() {
            return None;
        }
        let mut last = [0];
        if m.size() > 0 {
            file.read_exact_at(&mut last, m.size() - 1).ok()?;
            if last[0] != b'\n' {
                return None;
            }
        }
        Some(Self(
            m.dev(),
            m.ino(),
            m.size(),
            m.mtime(),
            m.mtime_nsec(),
            m.ctime(),
            m.ctime_nsec(),
        ))
    }
    fn appended(&self, after: Self, v: &Value) -> bool {
        (self.1 == 0 || (self.0, self.1) == (after.0, after.1))
            && jsjson::stringify(v).is_ok_and(|s| self.2 + s.len() as u64 + 1 == after.2)
    }
}
fn stamps(root: &Path) -> Option<[Stamp; 2]> {
    let dir = root.join("orchestration");
    Some([
        Stamp::read(&dir.join("workflow-runs.jsonl"))?,
        Stamp::read(&dir.join("workflow-messages.jsonl"))?,
    ])
}

#[derive(Default)]
pub(super) struct Index {
    version: Option<[Stamp; 2]>,
    runs: IndexMap<String, Conversation>,
}
impl Index {
    pub(super) fn clear(&mut self) {
        self.version = None;
        self.runs.clear();
    }
    fn load(
        &mut self,
        root: &Path,
        store: &WorkflowStore,
        p: &Value,
    ) -> Result<&mut Conversation, RpcError> {
        let id = p["runId"].as_str().expect("validated run");
        let before = stamps(root);
        if before.is_none() || self.version != before {
            self.clear()
        }
        if !self.runs.contains_key(id) {
            let run = store.runs().map_err(rpc)?.shift_remove(id).ok_or_else(|| {
                RpcError::new("WORKFLOW_NOT_FOUND", format!("Workflow {id} was not found"))
            })?;
            validate(&run, p)?;
            let mut rows = Conversation {
                run,
                ..Default::default()
            };
            store
                .visit_messages(|row| {
                    if row["runId"] == id {
                        rows.push(row)
                    }
                    Ok(())
                })
                .map_err(rpc)?;
            if before.is_some() && before == stamps(root) {
                self.version = before
            } else {
                self.clear()
            }
            self.runs.insert(id.into(), rows);
        }
        let rows = self.runs.get_mut(id).expect("loaded");
        validate(&rows.run, p)?;
        Ok(rows)
    }
    fn trim(&mut self) {
        while self.runs.len() > 16
            || self.runs.values().map(|r| r.messages.len()).sum::<usize>() > 4096
            || self.runs.values().map(|r| r.bytes).sum::<usize>() > 4 * 1024 * 1024
        {
            self.runs.shift_remove_index(0);
        }
    }
}
fn validate(run: &Value, p: &Value) -> Result<(), RpcError> {
    let members = run["participantSessionIds"]
        .as_array()
        .expect("validated participants");
    if !members.contains(&p["actorSessionId"]) {
        return Err(RpcError::new(
            "WORKFLOW_PARTICIPANT_REQUIRED",
            "Actor is not a workflow participant",
        ));
    }
    if run["status"] != "active" {
        return Err(RpcError::new(
            "WORKFLOW_NOT_ACTIVE",
            format!("Workflow is {}", run["status"].as_str().unwrap_or_default()),
        ));
    }
    if !members.contains(&p["targetSessionId"]) {
        return Err(RpcError::new(
            "WORKFLOW_TARGET_DENIED",
            "Target is not a workflow participant",
        ));
    }
    Ok(())
}
impl ControlMethods {
    pub(super) fn send(&self, p: &Value, feed: &Feed) -> MethodResult {
        let actor = p["actorSessionId"].as_str().expect("validated actor");
        feed.admitted(actor, || {
            let (message, wake) = self.persist(p, actor)?;
            if let Some(request) = wake {
                feed.enqueue_instruction(&request)?;
            }
            Ok(message)
        })
    }
    fn persist(&self, p: &Value, actor: &str) -> Result<(Value, Option<Value>), RpcError> {
        let root = &self.shared.ctx.state_dir;
        let gate = crate::store::attention::authority(root).map_err(rpc)?;
        let _guard = gate.lock();
        Agents::new(self.shared.clone()).workflow_admission(actor)?;
        let mut workflows = self.workflows.lock();
        let mut index = self.sends.lock();
        let result = self.send_locked(p, &mut workflows, &mut index);
        if result.is_err() && index.version != stamps(root) {
            index.clear()
        }
        index.trim();
        result
    }
    fn send_locked(
        &self,
        p: &Value,
        workflows: &mut reads::Workflows,
        index: &mut Index,
    ) -> Result<(Value, Option<Value>), RpcError> {
        let root = &self.shared.ctx.state_dir;
        let id = &p["runId"];
        let rows = index.load(root, &workflows.store, p)?;
        let run = &rows.run;
        let msg = p["messageId"]
            .as_str()
            .map(str::to_owned)
            .unwrap_or_else(|| self.sources.id());
        if let Some(prior) = rows.messages.get(&msg) {
            return Ok((prior.clone(), None));
        }
        let sent = count(&run["messageCount"]);
        let turns = count(&run["turnCount"]);
        let limits = &run["limits"];
        if sent >= count(&limits["maxMessages"]) {
            return Err(RpcError::new(
                "WORKFLOW_MESSAGE_LIMIT",
                "Workflow message limit reached",
            ));
        }
        if p["wake"] == true && turns >= count(&limits["maxTurns"]) {
            return Err(RpcError::new(
                "WORKFLOW_TURN_LIMIT",
                "Workflow wake-turn limit reached",
            ));
        }
        let hop = if let Some(cause) = p["causationId"].as_str() {
            let row = rows.messages.get(cause).ok_or_else(|| {
                RpcError::new(
                    "WORKFLOW_CAUSATION_UNKNOWN",
                    "Causation message does not exist in this workflow",
                )
            })?;
            count(&row["hop"]) + 1
        } else {
            0
        };
        if hop > count(&limits["maxHops"]) {
            return Err(RpcError::new(
                "WORKFLOW_HOP_LIMIT",
                "Workflow hop limit reached",
            ));
        }
        let mut message = json!({"id":self.sources.id(),"cursor":rows.cursor+1,"runId":id,"messageId":msg,
            "fromSessionId":p["actorSessionId"],"toSessionId":p["targetSessionId"],"text":p["text"],"wake":p["wake"],"hop":hop,"createdAt":self.sources.now()});
        if let Some(cause) = p.get("causationId") {
            message["causationId"] = cause.clone()
        }
        let message = schema::parse("message", &message).map_err(rpc)?;
        let mut run = run.clone();
        let before = index.version.take();
        workflows.store.put_message(&message).map_err(rpc)?;
        run["messageCount"] = (sent + 1).into();
        run["turnCount"] = (turns + u64::from(p["wake"] == true)).into();
        run["updatedAt"] = self.sources.now().into();
        let result = workflows.store.put_run(&run);
        workflows.invalidate();
        result.map_err(rpc)?;
        if let Some(old) = before
            && let Some(after) = stamps(root)
            && old[0].appended(after[0], &run)
            && old[1].appended(after[1], &message)
        {
            let rows = index
                .runs
                .get_mut(id.as_str().expect("validated run"))
                .expect("loaded");
            rows.run = run.clone();
            rows.push(message.clone());
            index.version = Some(after);
        } else {
            index.clear()
        }
        let wake = (p["wake"] == true).then(|| {
            let mut row = json!({"actorSessionId":run["ownerSessionId"],"senderSessionId":p["actorSessionId"],"targetSessionId":p["targetSessionId"],
                "message":p["text"],"workflowRunId":id,"messageId":msg,"hop":hop});
            if let Some(cause) = p.get("causationId") {
                row["causationId"] = cause.clone()
            }
            row
        });
        Ok((message, wake))
    }
}
