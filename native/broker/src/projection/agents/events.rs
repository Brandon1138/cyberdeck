use super::actors::{allows, controller};
use super::*;

#[derive(Default)]
struct Summary {
    last: u64,
    unresolved: usize,
    pending: usize,
}

// Replay is stable by ordinal. Retain the public event projection, not
// receipts, audit history, submission hashes, or credential material.
pub(super) struct Events {
    pub(super) subjects: Rows,
    events: Vec<Value>,
    summary: HashMap<String, Summary>,
    live: HashMap<String, Value>,
    handoffs: Vec<Value>,
}

impl Events {
    fn load(model: &Agents) -> Result<Self> {
        let state = store::WorkerCoordinationStore::new(model.root())
            .replay_copy()
            .map_err(store_error)?;
        drop(state.audits);
        drop(state.receipts);
        let mut summary = HashMap::<String, Summary>::new();
        let events = state
            .events
            .iter()
            .map(|e| {
                let s = summary.entry(text(&e["workerId"]).to_owned()).or_default();
                s.last = num(&e["ordinal"]);
                if e["state"] == "active" && pinned(e) {
                    s.unresolved += 1
                }
                compact(e)
            })
            .collect();
        for c in state.checkpoints {
            if c["state"] == "pending" {
                summary
                    .entry(text(&c["workerId"]).to_owned())
                    .or_default()
                    .pending += 1
            }
        }
        let mut live = state
            .liveness
            .into_iter()
            .map(|l| (text(&l["controller"]["controllerId"]).to_owned(), l))
            .collect();
        let mut handoffs: Vec<_> = state
            .handoffs
            .into_iter()
            .filter(|h| h["state"] == "pending")
            .collect();
        handoffs.sort_by(|a, b| text(&a["issuedAt"]).cmp(text(&b["issuedAt"])));
        let mut subjects = state
            .subjects
            .into_iter()
            .map(|mut s| {
                if let Some(fields) = s["lease"].as_object_mut() {
                    fields.shift_remove("tokenHash");
                }
                (text(&s["subjectId"]).to_owned(), s)
            })
            .collect();
        migration::recover(model, &mut subjects, &mut live)?;
        Ok(Self {
            subjects,
            events,
            summary,
            live,
            handoffs,
        })
    }

    fn state(&self, subject: &Value, at: i64) -> Value {
        let id = text(&subject["subjectId"]);
        let lease = &subject["lease"];
        let controller = lease["controller"]["controllerId"].as_str();
        let mut state = text(&lease["state"]);
        let mut expires = lease["expiresAt"].clone();
        if matches!(state, "active" | "contested")
            && let Some(cid) = controller
        {
            let observation = self.live.get(cid).unwrap_or(&Value::Null);
            let deadline = millis(&observation["observedAt"]) + 15_000;
            let lost = observation["state"] == "disconnected" && at >= deadline;
            let session = observation.get("session").is_some();
            if session {
                expires = json!(iso(if observation["state"] == "connected" {
                    at + 30_000
                } else {
                    deadline
                }))
            }
            if lost || !session && at >= millis(&expires) {
                state = "orphaned"
            }
        }
        let mut out = json!({"workerId":id,"lifecycle":subject["lifecycle"],"leaseState":state});
        if let Some(cid) = controller {
            out["controllerId"] = json!(cid)
        }
        out["leaseExpiresAt"] = expires;
        if subject["decisionGate"]["state"] == "decision-gate"
            && let Some(v) = subject["decisionGate"].get("correlationId")
        {
            out["decisionGate"] = v.clone()
        }
        let s = self.summary.get(id);
        out["unresolvedEvents"] = json!(s.map_or(0, |s| s.unresolved));
        out["pendingCheckpoints"] = json!(s.map_or(0, |s| s.pending));
        out["lastOrdinal"] = json!(s.map_or(0, |s| s.last));
        out
    }
}

impl Agents {
    pub(super) fn coordination(&self) -> Result<&Events> {
        cached(&self.events, || Events::load(self))
    }
    pub(crate) fn events(&self, p: &Value) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        let binding = self.admitted(actor, false)?.ok_or_else(|| {
            RpcError::new(
                "ACTOR_NOT_AUTHORIZED",
                format!("{actor} holds no Cyberdeck orchestrator binding, so it has no controller identity"),
            )
        })?;
        let data = self.coordination()?;
        let catalog = self.catalog()?;
        let mut selected = HashSet::new();
        let mut state = Vec::new();
        let at = now();
        for subject in data
            .subjects
            .values()
            .filter(|s| s["subjectKind"] == "worker")
        {
            let id = text(&subject["subjectId"]);
            let row = catalog.get(id);
            let cwd = row
                .and_then(|r| r["cwd"].as_str())
                .or_else(|| subject["resources"]["worktreePath"].as_str());
            if !allows(&binding, "thread.read", Some(id), cwd)
                || p.get("workerId").is_some_and(|v| v != id)
                || p.get("waveId")
                    .is_some_and(|v| v != &subject["origin"]["waveId"])
            {
                continue;
            }
            selected.insert(id);
            if state.len() < 25 {
                let mut s = data.state(subject, at);
                if let Some(r) = row
                    && let Ok(t) = self.truth(r)
                {
                    s["truth"] = t
                }
                state.push(s);
            }
        }
        let cursor = num(&p["cursor"]);
        let limit = num(&p["limit"]) as usize;
        let start = data
            .events
            .partition_point(|e| num(&e["ordinal"]) <= cursor);
        let mut matches = data.events[start..]
            .iter()
            .filter(|e| selected.contains(text(&e["workerId"])) && visible(e, p));
        let events: Vec<_> = matches.by_ref().take(limit).collect();
        let more = matches.next().is_some();
        let next = if more {
            events.last().map(|e| num(&e["ordinal"]))
        } else {
            data.events.last().map(|e| num(&e["ordinal"]))
        };
        let mut out = json!({"cursor":cursor,"nextCursor":cursor.max(next.unwrap_or_default()),"hasMore":more,
            "returned":events.len(),"view":p["view"],"state":state});
        if selected.len() > state.len() {
            out["stateTruncated"] = json!(true)
        }
        let cid = controller(&binding);
        let mut pending = data
            .handoffs
            .iter()
            .filter(|h| h["recipient"]["controllerId"] == cid);
        if let Some(h) = pending.next() {
            if pending.next().is_some() {
                out["handoffsHaveMore"] = json!(true)
            }
            let mut item = select(h, &["handoffId", "directive", "issuedAt", "manifest"]);
            item["briefing"] = json!(briefing(h));
            out["handoffs"] = json!([item]);
        }
        out["events"] = json!(events);
        Ok(out)
    }
}

fn pinned(e: &Value) -> bool {
    matches!(text(&e["kind"]), "EXCEPTION" | "DECISION_REQUEST")
        || e["interventionRequired"] == true
}

fn visible(e: &Value, p: &Value) -> bool {
    if p.get("waveId").is_some_and(|v| v != &e["waveId"])
        || p.get("kinds")
            .is_some_and(|v| !array(v).contains(&e["kind"]))
        || p.get("severities")
            .is_some_and(|v| !array(v).contains(&e["severity"]))
    {
        return false;
    }
    let active = e["state"] == "active";
    match text(&p["view"]) {
        "all" => true,
        "unresolved" => active && pinned(e),
        "resolved" => !active && pinned(e),
        _ => active,
    }
}

fn compact(e: &Value) -> Value {
    let mut out = select(
        e,
        &[
            "ordinal",
            "eventId",
            "workerId",
            "waveId",
            "kind",
            "severity",
            "interventionRequired",
            "continuation",
            "state",
        ],
    );
    out["summary"] = json!(truncate(text(&e["summary"]), 320));
    if let Some(facts) = e["structuredFacts"].as_object()
        && !facts.is_empty()
    {
        out["facts"] = Value::Object(
            facts
                .iter()
                .take(8)
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_str()
                            .map_or_else(|| v.clone(), |s| json!(truncate(s, 160))),
                    )
                })
                .collect(),
        );
    }
    for k in ["changedAssumptions", "evidenceRefs"] {
        if !array(&e[k]).is_empty() {
            out[k] = Value::Array(
                array(&e[k])
                    .iter()
                    .take(3)
                    .map(|v| json!(truncate(text(v), 160)))
                    .collect(),
            )
        }
    }
    if let Some(s) = e["recommendedAction"].as_str() {
        out["recommendedAction"] = json!(truncate(s, 240))
    }
    extend(&mut out, e, &["checkpointCorrelationId"]);
    out["at"] = e["timestamp"].clone();
    out
}

fn briefing(h: &Value) -> String {
    let roster = array(&h["manifest"]);
    let mut lines = vec![
        format!(
            "Cyberdeck handoff {}. You now hold the lease on {} worker{}.",
            text(&h["handoffId"]),
            roster.len(),
            if roster.len() == 1 { "" } else { "s" }
        ),
        format!("Directive: {}", text(&h["directive"])),
        "Adopted workers:".into(),
    ];
    for e in roster {
        let id = text(&e["workerId"]);
        let label = e["name"]
            .as_str()
            .map_or_else(|| id.to_owned(), |name| format!("{name} ({id})"));
        let previous = e["priorControllerId"].as_str().unwrap_or("operator-held");
        let suffix = e["worktreePath"]
            .as_str()
            .map_or_else(String::new, |path| format!(" · {path}"));
        lines.push(format!(
            "- {label} · {} · previously {previous}{suffix}",
            text(&e["lifecycle"])
        ));
    }
    lines.push("These leases are already yours; use cyberdeck_worker_ctl and cyberdeck_worker_events directly, without adopting again.".into());
    lines.join("\n")
}
