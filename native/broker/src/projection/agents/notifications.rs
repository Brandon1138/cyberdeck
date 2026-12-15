use super::actors::{allows, controller};
use super::*;
use std::collections::BTreeSet;

pub(super) struct Inbox(HashMap<String, Mailbox>);

struct Mailbox {
    pending: Vec<Value>,
    head: u64,
    dropped: u64,
    policy: Value,
}
impl Default for Mailbox {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            head: 0,
            dropped: 0,
            policy: json!({"wake":"steering-only","quietMinutes":10,"maxWakesPerHour":12,"coalesceMs":3000}),
        }
    }
}
const DROP_ORDER: [&str; 8] = [
    "progress",
    "budget",
    "risk",
    "attention",
    "handoff",
    "settled",
    "delivery",
    "intervention",
];

impl Mailbox {
    fn load(store: &OrchestratorNotificationStore, cid: &str) -> Self {
        let mut pending = Vec::new();
        let mut after = 0;
        while pending.len() < store.pending_count(cid) {
            let rows = store.list_pending(cid, after, 50, None, None);
            let Some(last) = rows.last() else { break };
            after = num(&last["cursor"]);
            pending.extend(rows);
        }
        Self {
            pending,
            head: store.head_cursor(cid),
            dropped: num(&store.dropped(cid)["sinceAcknowledged"]),
            policy: store.policy(cid),
        }
    }

    fn settle(&mut self, mut row: Value) {
        if self.pending.len() >= 200
            && let Some((i, _)) = self
                .pending
                .iter()
                .enumerate()
                .min_by_key(|(_, r)| DROP_ORDER.iter().position(|k| r["kind"] == *k))
        {
            self.pending.remove(i);
            self.dropped += 1;
        }
        self.head += 1;
        row["cursor"] = json!(self.head);
        row["wakeEligible"] = json!(self.policy["wake"] != "off");
        self.pending.push(row);
    }
}

impl Agents {
    fn inbox(&self) -> Result<&Inbox> {
        cached(&self.inbox, || {
            let store = OrchestratorNotificationStore::load(self.root()).map_err(store_error)?;
            let mut boxes: HashMap<_, _> = store
                .controllers()
                .into_iter()
                .map(|cid| (cid.to_owned(), Mailbox::load(&store, cid)))
                .collect();
            drop(store);
            // R2 exposes retained records only. Intersect all historical keys
            // with just the possible new settlements, including dropped and
            // acknowledged ones, so startup never resurrects an old delivery.
            let mut candidates = self.settlements()?;
            if !candidates.is_empty() {
                let mut seen = HashSet::new();
                store::notifications::read_notification_log(
                    &self
                        .root()
                        .join("orchestration/orchestrator-notifications-v1.jsonl"),
                    |row| {
                        let n = &row["notification"];
                        if let Some(key) = n["dedupeKey"].as_str()
                            && candidates.get(key).is_some_and(|candidate| {
                                candidate["controllerId"] == n["controllerId"]
                            })
                        {
                            seen.insert(key.to_owned());
                        }
                        Ok(())
                    },
                )
                .map_err(store_error)?;
                candidates.retain(|key, _| !seen.contains(key));
            }
            for row in candidates.into_values() {
                boxes
                    .entry(text(&row["controllerId"]).to_owned())
                    .or_default()
                    .settle(row);
            }
            Ok(Inbox(boxes))
        })
    }

    // Mirror producer.start's terminal catch-up, without appending to the
    // inbox or creating a notice file, receipt, wake, or delivery instruction.
    fn settlements(&self) -> Result<Rows> {
        let catalog = self.catalog()?;
        let coordination = self.coordination()?;
        let mut targets = HashMap::<String, BTreeSet<u64>>::new();
        for r in self.instructions.lock().list(None).map_err(store_error)? {
            if let Some(turn) = r["expectedTurn"].as_u64()
                && matches!(
                    text(&r["status"]),
                    "rendered" | "submitted" | "acknowledged" | "completed"
                )
            {
                targets
                    .entry(text(&r["targetSessionId"]).to_owned())
                    .or_default()
                    .insert(turn);
            }
        }
        let mut out = Rows::new();
        for (id, record) in catalog {
            if record["kind"] == "orchestrator" {
                continue;
            }
            let Some(subject) = coordination.subjects.get(id) else {
                continue;
            };
            let origin = &subject["origin"];
            let cid = subject["lease"]["controller"]["controllerId"]
                .as_str()
                .unwrap_or_else(|| text(&origin["creatorControllerId"]));
            if cid == "legacy-unresolved" || cid.is_empty() {
                continue;
            }
            let truth = self.truth(record)?;
            let done = num(&truth["completedTurns"]);
            let mut turns = targets.remove(id).unwrap_or_default();
            turns.insert(1);
            let mut detail = format!("{}: {}", text(&truth["state"]), text(&truth["detail"]));
            if let Some(reason) = truth["providerLimit"]["reason"].as_str() {
                detail.push_str(&format!("; {reason}"))
            }
            let mut refs = Vec::new();
            if record["profile"] == "scout" {
                detail.push_str("; scout");
                if let Some(report) = record["scout"]["reportState"].as_str() {
                    detail.push_str(&format!(" {report}"))
                }
                refs.push("profile:scout");
            }
            let name = record["name"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or(id);
            let mut add = |terminal: bool, target: Option<u64>| {
                let (suffix, summary, severity) = match target {
                    Some(t) if !terminal => {
                        (t.to_string(), format!("turn {t} settled; {detail}"), "info")
                    }
                    _ => (
                        "terminal".to_owned(),
                        detail.clone(),
                        if matches!(
                            text(&truth["state"]),
                            "failed" | "errored" | "provider-limit"
                        ) {
                            "warning"
                        } else {
                            "info"
                        },
                    ),
                };
                let key = format!("settled:{id}:{suffix}");
                let mut row = json!({"id":uuid::Uuid::new_v4(),"cursor":0,"controllerId":cid,"kind":"settled","severity":severity,"sessionId":id,"workerId":id});
                extend(&mut row, origin, &["taskId", "waveId"]);
                if let Some(t) = target {
                    row["completionTarget"] = json!(t)
                }
                row["summary"] = json!(prefix(&one_line(&format!("{name}: {summary}")), 512));
                row["refs"] = json!(refs);
                row["wakeEligible"] = json!(false);
                row["createdAt"] = json!(iso(self.started));
                row["deliveredVia"] = json!([]);
                row["schemaVersion"] = json!(1);
                row["dedupeKey"] = json!(key);
                out.insert(key, row);
            };
            for &t in turns.range(..=done) {
                add(false, Some(t))
            }
            if truth["terminal"] == true {
                add(true, turns.into_iter().find(|&t| t > done))
            }
        }
        Ok(out)
    }

    pub(crate) fn notifications(&self, p: &Value) -> MethodResult {
        let actor = text(&p["actorSessionId"]);
        let b = self.admitted(actor, true)?.ok_or_else(|| {
            RpcError::new(
                "ACTOR_NOT_AUTHORIZED",
                format!("{actor} is not a bound Cyberdeck orchestrator"),
            )
        })?;
        let cid = controller(&b);
        let empty = Mailbox::default();
        let mailbox = self.inbox()?.0.get(&cid).unwrap_or(&empty);
        let cursor = num(&p["cursor"]);
        let page = mailbox
            .pending
            .iter()
            .filter(|r| {
                num(&r["cursor"]) > cursor
                    && p.get("kinds").is_none_or(|k| array(k).contains(&r["kind"]))
                    && p.get("severities")
                        .is_none_or(|k| array(k).contains(&r["severity"]))
            })
            .take(num(&p["limit"]) as usize);
        // Advance over grant-filtered rows as well. A vanished worker was
        // addressed to this controller when it still existed.
        let mut next = cursor;
        let catalog = self.catalog()?;
        let mut rows = Vec::new();
        for row in page {
            next = num(&row["cursor"]);
            if let Some(target) = catalog.get(text(&row["sessionId"])) {
                if !allows(&b, "thread.read", None, target["cwd"].as_str()) {
                    continue;
                }
                if row["kind"] == "settled"
                    && let Some(turn) = row["completionTarget"].as_u64()
                    && self.would_deliver(target, turn)?
                {
                    return Err(RpcError::new(
                        "METHOD_NOT_FOUND",
                        "agent.notifications.read settlement delivery is not implemented in rust broker",
                    ));
                }
            }
            rows.push(row);
        }
        Ok(
            json!({"notifications":rows,"nextCursor":next,"pending":mailbox.pending.len(),"dropped":mailbox.dropped,"policy":mailbox.policy}),
        )
    }

    pub(crate) fn peek(&self, p: &Value) -> MethodResult {
        let Some(b) = self.admitted(text(&p["actorSessionId"]), false)? else {
            return Ok(json!({}));
        };
        let Some(mailbox) = self.inbox()?.0.get(&controller(&b)) else {
            return Ok(json!({}));
        };
        if mailbox.pending.is_empty() && mailbox.dropped == 0 {
            return Ok(json!({}));
        }
        let n = mailbox.pending.len();
        let notice = notice(&mailbox.pending[..n.min(50)], n, mailbox.dropped, now());
        Ok(json!({"notice":notice,"cursor":mailbox.head}))
    }
}
const ORDER: [&str; 8] = [
    "intervention",
    "delivery",
    "attention",
    "settled",
    "handoff",
    "risk",
    "budget",
    "progress",
];
const DRAIN: &str = "cyberdeck_notifications_read";
const LABEL: &str = " · critical: ";

fn render(pending: usize, counts: &Value, age: i64, dropped: u64) -> String {
    let start = format!("cyberdeck: {pending} notifications pending (");
    let kinds = ORDER
        .iter()
        .filter(|&&k| num(&counts[k]) > 0)
        .map(|&k| format!("{} {k}", num(&counts[k])))
        .collect::<Vec<_>>()
        .join(", ");
    let mut end = format!(
        "{}oldest {age}s) → {DRAIN}",
        if kinds.is_empty() { "" } else { "; " }
    );
    if dropped > 0 {
        end.push_str(&format!(" · {dropped} dropped"))
    }
    let space = 200usize.saturating_sub(jsjson::utf16_len(&start) + jsjson::utf16_len(&end));
    format!("{start}{}{end}", truncate(&kinds, space))
}
fn one_line(s: &str) -> String {
    let mut newline = false;
    let mut out = String::new();
    for c in s.chars() {
        if matches!(c, '\n' | '\r' | '\u{2028}' | '\u{2029}') {
            if !newline {
                out.push(' ')
            }
            newline = true;
        } else {
            newline = false;
            out.push(c)
        }
    }
    out
}
// Deliberately count kinds and find the oldest on page one. The total
// pending number comes from the entire inbox, as in delivery.snapshot().
fn notice(page: &[Value], pending: usize, dropped: u64, at: i64) -> Value {
    let mut counts = json!({});
    for row in page {
        let kind = text(&row["kind"]);
        counts[kind] = json!(num(&counts[kind]) + 1);
    }
    let age = page
        .iter()
        .map(|r| millis(&r["createdAt"]))
        .min()
        .map_or(0, |t| (at - t).max(0) / 1000);
    let mut out = json!({"pending":pending,"byKind":counts,"dropped":dropped,"drain":DRAIN,"oldestAgeSeconds":age});
    let mut body = render(pending, &counts, age, dropped);
    if let Some(row) = page
        .iter()
        .filter(|r| r["kind"] == "intervention" || r["severity"] == "critical")
        .min_by_key(|r| (millis(&r["createdAt"]), num(&r["cursor"])))
    {
        let first = render(page.len(), &counts, age, dropped);
        let space = 400usize.saturating_sub(jsjson::utf16_len(&first) + jsjson::utf16_len(LABEL));
        let summary = truncate(&one_line(text(&row["summary"])), space);
        out["inline"] = json!({"kind":row["kind"],"severity":row["severity"],"summary":summary});
        body.push_str(LABEL);
        body.push_str(&truncate(
            &summary,
            400usize.saturating_sub(jsjson::utf16_len(&body)),
        ));
    }
    out["text"] = json!(body);
    out
}

// Writable feed adapters keep controller identity, grant evaluation, session
// recovery and turn projection shared with the existing read-only registry.
impl Agents {
    pub(crate) fn feed_binding(&self, actor: &str, write: bool) -> Result<Option<Value>> {
        self.admitted(actor, write)
    }
    pub(crate) fn feed_wait_binding(&self, actor: &str) -> MethodResult {
        self.require_binding(actor)
    }
    pub(crate) fn feed_allows(binding: &Value, cap: &str, id: Option<&str>, cwd: &Value) -> bool {
        allows(binding, cap, id, cwd.as_str())
    }
    pub(crate) fn feed_controller(binding: &Value) -> String {
        controller(binding)
    }
    pub(crate) fn feed_owner(&self, cid: &str) -> Result<Option<Value>> {
        Ok(self
            .shared
            .bindings
            .lock()
            .list()
            .map_err(store_error)?
            .into_iter()
            .find(|b| controller(b) == cid))
    }
    pub(crate) fn feed_session(&self, id: &str) -> Result<&Value> {
        self.session(id)
    }
    pub(crate) fn feed_truth(&self, row: &Value) -> MethodResult {
        self.truth(row)
    }
    pub(crate) fn feed_time(ms: i64) -> String {
        iso(ms)
    }
    pub(crate) fn feed_notice(page: &[Value], total: usize, dropped: u64, at: i64) -> Value {
        notice(page, total, dropped, at)
    }
    pub(crate) fn feed_summary(s: &str) -> String {
        prefix(&one_line(s), 512)
    }
    pub(crate) fn feed_workers(&self) -> Result<Vec<&Value>> {
        Ok(self
            .catalog()?
            .values()
            .filter(|r| r["kind"] != "orchestrator")
            .map(Arc::as_ref)
            .collect())
    }
    pub(crate) fn feed_subjects(&self) -> Result<&Rows> {
        Ok(&self.coordination()?.subjects)
    }
    pub(crate) fn feed_held(&self, binding: &Value, id: &str) -> Result<Option<u64>> {
        let Some(s) = self.feed_subjects()?.get(id) else {
            return Ok(None);
        };
        let lease = &s["lease"];
        if lease["state"] != "active" || lease["controller"]["controllerId"] != controller(binding)
        {
            return Ok(None);
        }
        // Use the ordinary live lease projection, including the startup
        // disconnect horizon and elapsed orphan grace.
        let page =
            self.events(&json!({"actorSessionId":binding["sessionId"],"workerId":id,"limit":0}))?;
        Ok((page["state"][0]["leaseState"] == "active")
            .then(|| lease["version"].as_u64().unwrap_or(1)))
    }
    pub(crate) fn feed_events(&self) -> Result<Vec<Value>> {
        // Compact worker.events clips summaries, omits sequence and task.
        // Capture the necessary fields before that presentation transform.
        self.shared
            .events(|history| {
                let mut records = Vec::new();
                history.feed_events(|e| {
                    records.push(select(
                        e,
                        &[
                            "eventId",
                            "ordinal",
                            "workerId",
                            "taskId",
                            "waveId",
                            "sequence",
                            "kind",
                            "severity",
                            "interventionRequired",
                            "summary",
                            "continuation",
                            "recommendedAction",
                            "timestamp",
                            "state",
                        ],
                    ));
                    Ok(())
                })?;
                Ok(records)
            })
            .map_err(store_error)
    }
    pub(crate) fn feed_scout(&self, id: &str) -> Result<Option<String>> {
        use std::io::Read;
        let s = &self.session(id)?["scout"];
        let Some(name) = pages::scout_file(s, id, "card")? else {
            return Ok(None);
        };
        let Some(file) = pages::open_copy(self.root(), &["scouts", id, name]).map_err(internal)?
        else {
            return Ok(None);
        };
        let mut bytes = Vec::new();
        file.take(96 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(internal)?;
        Ok((bytes.len() <= 96 * 1024)
            .then(|| jsjson::from_utf16(String::from_utf8_lossy(&bytes).encode_utf16())))
    }
}

impl Agents {
    pub(crate) fn feed_card(v: &Value) -> MethodResult {
        records::parse("card", v)
    }
}
