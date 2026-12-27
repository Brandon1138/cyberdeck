use super::actors::{allows, controller};
use super::*;
use crate::projection::sessions::history::{History, SUMMARIES};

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
    head: u64,
    summary: HashMap<String, Summary>,
    live: HashMap<String, Value>,
    handoffs: Vec<Value>,
}

impl Events {
    fn load(model: &Agents, history: &History) -> Result<Self> {
        let mut events = Self::project(history).map_err(store_error)?;
        // Writable startup already persisted migration and liveness. Replaying
        // shadow recovery here would disconnect a controller on every refresh.
        if model.shared.publication.get().is_none() {
            migration::recover(model, &mut events.subjects, &mut events.live)?;
        }
        Ok(events)
    }

    fn project(history: &History) -> store::Result<Self> {
        let state = &history.state;
        let mut summary = HashMap::<String, Summary>::new();
        let mut head = 0;
        let mut query = history.db.prepare(SUMMARIES)?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let item = summary.entry(row.get(0)?).or_default();
            item.last = row.get(1)?;
            item.unresolved = row.get(2)?;
            head = head.max(item.last);
        }
        let mut counts = history
            .db
            .prepare("SELECT worker,count(*) FROM pending GROUP BY worker")?;
        let mut rows = counts.query([])?;
        while let Some(row) = rows.next()? {
            summary.entry(row.get(0)?).or_default().pending = row.get(1)?;
        }
        let live = state
            .liveness
            .iter()
            .map(|l| (text(&l["controller"]["controllerId"]).to_owned(), l.clone()))
            .collect();
        let mut handoffs: Vec<_> = state
            .handoffs
            .iter()
            .filter(|h| h["state"] == "pending")
            .cloned()
            .collect();
        handoffs.sort_by(|a, b| jsjson::locale_compare(text(&a["issuedAt"]), text(&b["issuedAt"])));
        let subjects = state
            .subjects
            .iter()
            .map(|s| (text(&s["subjectId"]).to_owned(), s.clone()))
            .collect();
        Ok(Self {
            subjects,
            head,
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
        if let Some(Ok(events)) = self.events.get() {
            if let Some(p) = self.shared.publication.get() {
                p.check_cache(&self.shared).map_err(store_error)?;
            }
            return Ok(events);
        }
        // Always acquire replay before initializing this cell. A page may
        // already hold that guard while another reader requests the summary.
        self.shared
            .events(|history| Ok(cached(&self.events, || Events::load(self, history))))
            .map_err(store_error)?
    }
    pub(in crate::projection::agents) fn events_at(
        &self,
        p: &Value,
        clock: impl Fn() -> i64,
    ) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        let binding = self.admitted(actor, false)?.ok_or_else(|| {
            RpcError::new(
                "ACTOR_NOT_AUTHORIZED",
                format!("{actor} holds no Cyberdeck orchestrator binding, so it has no controller identity"),
            )
        })?;
        let catalog = self.catalog()?;
        let mut page =
            self.with_events(|data, history| self.page(p, &binding, data, history, clock()))?;
        // Take session locks only after releasing the coordination replay
        // guard. Enrich just the authorized, bounded rows in this page.
        if let Some(states) = page["state"].as_array_mut() {
            for state in states {
                if let Some(r) = catalog.get(text(&state["workerId"]))
                    && let Some(truth) = self
                        .observe_session(r)
                        .map(|(_, t)| t)
                        .or_else(|| self.truth(r).ok())
                {
                    state["truth"] = truth;
                }
            }
        }
        Ok(page)
    }

    fn with_events<T>(&self, read: impl FnOnce(&Events, &History) -> Result<T>) -> Result<T> {
        // The fold is immutable while this callback runs. A commit may
        // invalidate it immediately, but the next reader cannot advance the
        // SQLite tables underneath this summary and its page. If the view
        // predates the pinned fold, bypass its cached summary for this call.
        self.shared
            .with_replay(|history, generation| {
                let local = OnceLock::new();
                let slot = if generation == self.generation.replay {
                    &self.events
                } else {
                    &local
                };
                let data = cached(slot, || Events::load(self, history));
                Ok(data.and_then(|data| read(data, history)))
            })
            .map_err(store_error)?
    }

    // Select the lease version, liveness horizon and worker reports from
    // a single published fold. Never take a second snapshot after authority.
    fn with_lease<T>(
        &self,
        binding: &Value,
        id: &str,
        read: impl FnOnce(u64, u64, &History) -> Result<T>,
    ) -> Result<Option<T>> {
        let actor = text(&binding["sessionId"]);
        let Some(current) = self.admitted(actor, false)? else {
            return Ok(None);
        };
        let owner = controller(binding);
        if controller(&current) != owner {
            return Ok(None);
        }
        let catalog = self.catalog()?;
        self.with_events(|data, history| {
            let Some(s) = data.subjects.get(id) else {
                return Ok(None);
            };
            let lease = &s["lease"];
            let Some(version) = lease["version"].as_u64() else {
                return Ok(None);
            };
            let cwd = catalog
                .get(id)
                .and_then(|r| r["cwd"].as_str())
                .or_else(|| s["resources"]["worktreePath"].as_str());
            if s["subjectKind"] != "worker"
                || lease["controller"]["controllerId"] != owner
                || !allows(&current, "thread.read", Some(id), cwd)
                || data.state(s, now())["leaseState"] != "active"
            {
                return Ok(None);
            }
            read(version, data.summary.get(id).map_or(0, |s| s.last), history).map(Some)
        })
    }

    pub(crate) fn feed_held(&self, binding: &Value, id: &str) -> Result<Option<u64>> {
        self.with_lease(binding, id, |version, _, _| Ok(version))
    }

    pub(crate) fn feed_reports(
        &self,
        binding: &Value,
        authority: &Value,
        cursor: u64,
        prior: u64,
        visit: impl FnMut(&Value, bool),
    ) -> Result<Option<(u64, bool)>> {
        let id = text(&authority["sessionId"]);
        self.with_lease(binding, id, |version, last, history| {
            if authority["leaseVersion"] != version {
                return Ok(None);
            }
            let last = last.max(prior);
            let backlog = history
                .attention(id, cursor, last, visit)
                .map_err(store_error)?;
            Ok(Some((last, backlog)))
        })
        .map(Option::flatten)
    }

    pub(crate) fn feed_interventions(&self, targets: &[Value]) -> Result<Vec<Value>> {
        self.with_events(|data, history| {
            let mut ids: HashMap<_, _> = targets
                .iter()
                .map(|t| {
                    let id = text(&t["sessionId"]);
                    (id, id)
                })
                .collect();
            for subject in data.subjects.values() {
                if subject["subjectKind"] == "worker"
                    && let Some(worker) = ids.get_mut(text(&subject["resources"]["sessionId"]))
                {
                    *worker = text(&subject["subjectId"]);
                }
            }
            history
                .interventions(&ids.into_values().collect())
                .map_err(store_error)
        })
    }

    fn page(
        &self,
        p: &Value,
        binding: &Value,
        data: &Events,
        history: &History,
        at: i64,
    ) -> MethodResult {
        let catalog = self.catalog()?;
        let mut selected = HashSet::new();
        let mut state = Vec::new();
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
            if !allows(binding, "thread.read", Some(id), cwd)
                || p.get("workerId").is_some_and(|v| v != id)
                || p.get("waveId")
                    .is_some_and(|v| v != &subject["origin"]["waveId"])
            {
                continue;
            }
            selected.insert(id);
            if state.len() < 25 {
                state.push(data.state(subject, at));
            }
        }
        let cursor = num(&p["cursor"]);
        let limit = num(&p["limit"]) as usize;
        let scan = || -> store::Result<_> {
            // Seek in stable order. Evaluate filters against scalar columns and
            // decode only the returned page, never the skipped report bodies.
            let mut query = history.db.prepare_cached(
                "SELECT worker,kind,severity,page FROM events
                 WHERE ordinal>? AND (? IS NULL OR wave=?)
                 AND CASE ? WHEN 'all' THEN 1 WHEN 'unresolved' THEN active AND pinned
                     WHEN 'resolved' THEN NOT active AND pinned ELSE active END
                 ORDER BY ordinal,rowid",
            )?;
            let wave = p["waveId"].as_str();
            let mut rows = query.query(rusqlite::params![
                cursor.min(i64::MAX as u64),
                wave,
                wave,
                text(&p["view"])
            ])?;
            let mut events = Vec::new();
            while let Some(row) = rows.next()? {
                let field = |i: usize| {
                    row.get_ref(i)?
                        .as_str()
                        .map_err(|_| store::StoreError::Invalid("Invalid projected event"))
                };
                let matches = |k: &str, value: &str| {
                    p.get(k).is_none_or(|v| array(v).iter().any(|e| e == value))
                };
                if !selected.contains(field(0)?)
                    || !matches("kinds", field(1)?)
                    || !matches("severities", field(2)?)
                {
                    continue;
                }
                if events.len() == limit {
                    return Ok((events, true));
                }
                events.push(jsjson::parse(field(3)?)?);
            }
            Ok((events, false))
        };
        let (events, more) = scan().map_err(store_error)?;
        let next = if more {
            events.last().map(|e| num(&e["ordinal"]))
        } else {
            Some(data.head)
        };
        let mut out = json!({"cursor":cursor,"nextCursor":cursor.max(next.unwrap_or_default()),"hasMore":more,
            "returned":events.len(),"view":p["view"],"state":state});
        if selected.len() > state.len() {
            out["stateTruncated"] = json!(true)
        }
        let cid = controller(binding);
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
        out["events"] = Value::Array(events);
        Ok(out)
    }
}

pub(in crate::projection) fn pinned(e: &Value) -> bool {
    store::coordination_write::pinned(e)
}

pub(in crate::projection) fn compact(e: &Value) -> Value {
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
